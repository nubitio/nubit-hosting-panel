//! Diario del agente en la SQLite de hostingctl.
//!
//! Cada comando ejecutado queda registrado antes de reportarse. Si Control no
//! responde, el resultado se reintenta en la próxima vuelta (nunca se vuelve a
//! ejecutar), y un comando repetido con la misma clave de idempotencia
//! devuelve el éxito ya registrado.

use chrono::{Duration, Utc};
use color_eyre::eyre::Result;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

use super::command::{AgentCommand, Outcome, SECRET_OUTPUT, Status, replayable};
use crate::store::Store;

/// Un resultado que Control aún no aceptó.
#[derive(Debug, Clone)]
pub struct PendingResult {
    pub command_id: String,
    pub lease_token: String,
    pub outcome: Outcome,
}

#[derive(Debug, Clone)]
pub struct JournalEntry {
    pub command_id: String,
    pub command_type: String,
    pub status: String,
    pub error: Option<String>,
    pub finished_at: String,
    pub reported_at: Option<String>,
    pub report_note: Option<String>,
}

/// Éxito anterior con la misma clave, si el tipo permite reutilizarlo.
pub fn previous_success(store: &Store, cmd: &AgentCommand) -> Result<Option<Outcome>> {
    if !replayable(&cmd.kind) {
        return Ok(None);
    }
    let row: Option<Option<String>> = store
        .conn()
        .query_row(
            "SELECT output FROM agent_commands
             WHERE idempotency_key = ?1 AND command_type = ?2 AND status = 'succeeded'
             ORDER BY finished_at DESC LIMIT 1",
            params![cmd.idempotency_key, cmd.kind],
            |r| r.get(0),
        )
        .optional()?;
    Ok(row.map(|output| Outcome {
        status: Status::Succeeded,
        output: output.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()),
        error: None,
    }))
}

/// Registra el resultado de un comando. Un id ya registrado no se pisa: el
/// primer resultado es el que se reporta.
pub fn record(store: &Store, cmd: &AgentCommand, outcome: &Outcome) -> Result<()> {
    store.conn().execute(
        "INSERT OR IGNORE INTO agent_commands
         (command_id, idempotency_key, command_type, lease_token, status, output, error, finished_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            cmd.id,
            cmd.idempotency_key,
            cmd.kind,
            cmd.lease_token,
            outcome.status.as_str(),
            outcome.output.as_ref().map(Value::to_string),
            outcome.error,
            Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

/// Si el comando ya tiene resultado (Control lo reenvió tras perder el nuestro).
pub fn is_recorded(store: &Store, command_id: &str) -> Result<bool> {
    Ok(store
        .conn()
        .query_row(
            "SELECT 1 FROM agent_commands WHERE command_id = ?1",
            [command_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Resultados sin reportar, del más antiguo al más nuevo.
pub fn pending(store: &Store) -> Result<Vec<PendingResult>> {
    let mut stmt = store.conn().prepare(
        "SELECT command_id, lease_token, status, output, error FROM agent_commands
         WHERE reported_at IS NULL ORDER BY finished_at, command_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (command_id, lease_token, status, output, error) = row?;
        out.push(PendingResult {
            command_id,
            lease_token,
            outcome: Outcome {
                status: Status::parse(&status).unwrap_or(Status::Failed),
                output: output.and_then(|raw| serde_json::from_str(&raw).ok()),
                error,
            },
        });
    }
    Ok(out)
}

/// Marca un resultado como entregado (o descartado, con `note`). La salida de
/// los tipos con secretos se borra en ese momento.
pub fn mark_reported(store: &Store, command_id: &str, note: Option<&str>) -> Result<()> {
    store.conn().execute(
        "UPDATE agent_commands SET reported_at = ?2, report_note = ?3 WHERE command_id = ?1",
        params![command_id, Utc::now().to_rfc3339(), note],
    )?;
    let placeholders = SECRET_OUTPUT
        .iter()
        .map(|kind| format!("'{kind}'"))
        .collect::<Vec<_>>()
        .join(",");
    store.conn().execute(
        &format!(
            "UPDATE agent_commands SET output = NULL
             WHERE command_id = ?1 AND command_type IN ({placeholders})"
        ),
        [command_id],
    )?;
    Ok(())
}

/// Borra los resultados ya reportados con más de `days` días.
pub fn prune(store: &Store, days: i64) -> Result<usize> {
    let cutoff = (Utc::now() - Duration::days(days)).to_rfc3339();
    Ok(store.conn().execute(
        "DELETE FROM agent_commands WHERE reported_at IS NOT NULL AND finished_at < ?1",
        [cutoff],
    )?)
}

pub fn recent(store: &Store, limit: usize) -> Result<Vec<JournalEntry>> {
    let mut stmt = store.conn().prepare(
        "SELECT command_id, command_type, status, error, finished_at, reported_at, report_note
         FROM agent_commands ORDER BY finished_at DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit as i64], |r| {
        Ok(JournalEntry {
            command_id: r.get(0)?,
            command_type: r.get(1)?,
            status: r.get(2)?,
            error: r.get(3)?,
            finished_at: r.get(4)?,
            reported_at: r.get(5)?,
            report_note: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn pending_count(store: &Store) -> Result<i64> {
    Ok(store.conn().query_row(
        "SELECT COUNT(*) FROM agent_commands WHERE reported_at IS NULL",
        [],
        |r| r.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> Store {
        let path =
            std::env::temp_dir().join(format!("hostingctl-agent-{}.sqlite3", uuid::Uuid::new_v4()));
        Store::open(&path).unwrap()
    }

    fn cmd(id: &str, kind: &str, key: &str) -> AgentCommand {
        AgentCommand {
            id: id.into(),
            kind: kind.into(),
            version: 1,
            idempotency_key: key.into(),
            lease_token: format!("lease-{id}"),
            payload: Value::Null,
        }
    }

    #[test]
    fn a_success_is_replayed_for_the_same_key() {
        let store = store();
        let first = cmd("1", "system.ping", "k");
        record(&store, &first, &Outcome::succeeded(json!({"n": 1}))).unwrap();

        let replay = previous_success(&store, &cmd("2", "system.ping", "k"))
            .unwrap()
            .unwrap();
        assert_eq!(replay.output, Some(json!({"n": 1})));
        assert!(
            previous_success(&store, &cmd("3", "system.ping", "other"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_failure_is_not_replayed() {
        let store = store();
        record(&store, &cmd("1", "system.ping", "k"), &Outcome::failed("x")).unwrap();
        assert!(
            previous_success(&store, &cmd("2", "system.ping", "k"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn pending_until_reported_and_the_first_result_wins() {
        let store = store();
        let c = cmd("1", "system.ping", "k");
        record(&store, &c, &Outcome::succeeded(json!({}))).unwrap();
        record(&store, &c, &Outcome::failed("later")).unwrap();

        let pending_results = pending(&store).unwrap();
        assert_eq!(pending_results.len(), 1);
        assert_eq!(pending_results[0].outcome.status, Status::Succeeded);
        assert_eq!(pending_results[0].lease_token, "lease-1");
        assert!(is_recorded(&store, "1").unwrap());

        mark_reported(&store, "1", None).unwrap();
        assert!(pending(&store).unwrap().is_empty());
        assert_eq!(pending_count(&store).unwrap(), 0);
    }

    #[test]
    fn secret_output_is_dropped_once_reported_and_never_replayed() {
        let store = store();
        let c = cmd("1", "site.app.admin-password", "k");
        record(
            &store,
            &c,
            &Outcome::succeeded(json!({"password": "s3cret"})),
        )
        .unwrap();
        assert!(previous_success(&store, &c).unwrap().is_none());

        mark_reported(&store, "1", None).unwrap();
        let output: Option<String> = store
            .conn()
            .query_row(
                "SELECT output FROM agent_commands WHERE command_id = '1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(output.is_none());
    }

    #[test]
    fn prune_keeps_unreported_results() {
        let store = store();
        record(
            &store,
            &cmd("1", "system.ping", "a"),
            &Outcome::succeeded(json!({})),
        )
        .unwrap();
        record(
            &store,
            &cmd("2", "system.ping", "b"),
            &Outcome::succeeded(json!({})),
        )
        .unwrap();
        mark_reported(&store, "1", None).unwrap();
        assert_eq!(prune(&store, -1).unwrap(), 1);
        assert_eq!(pending_count(&store).unwrap(), 1);
    }
}
