//! Comandos `app.*` del portal y `app.admin.*` del admin de Control. Las
//! lecturas responden en la vuelta; reiniciar, volver atrás y cambiar variables
//! corren en un proceso aparte, como un deploy, para que el agente siga
//! atendiendo.

use std::path::Path;

use color_eyre::eyre::{Result, bail, eyre};
use serde_json::Value;

use super::{
    command::{AgentCommand, COMMAND_VERSION, Executor, Outcome},
    journal, log,
};
use crate::{admin, ci_deploy, config::Config, domains, portal, services, store::Store};

const DEFAULT_LOG_LINES: u64 = 200;

pub fn handles(executor: &Executor, kind: &str) -> bool {
    kind != ci_deploy::KIND
        && kind.starts_with("app.")
        && executor.profile.capabilities().contains(&kind)
}

pub fn run(
    cfg: &Config,
    store: &Store,
    exe: &Path,
    running: &mut Vec<(AgentCommand, ci_deploy::Started)>,
    cmd: &AgentCommand,
) {
    let known = journal::is_recorded(store, &cmd.id).unwrap_or(true)
        || running.iter().any(|(other, _)| other.id == cmd.id);
    if known {
        return;
    }
    log(&format!("ejecutando {} id={}", cmd.kind, cmd.id));
    let outcome = match dispatch(cfg, store, exe, cmd) {
        Ok(Done::Now(output)) => Outcome::succeeded(output),
        Ok(Done::Later(started)) => {
            running.push((cmd.clone(), started));
            return;
        }
        Err(e) => {
            log(&format!("{} id={}: {e}", cmd.kind, cmd.id));
            Outcome::failed(e.to_string())
        }
    };
    if let Err(e) = journal::record(store, cmd, &outcome) {
        log(&format!(
            "{} id={}: no se pudo registrar: {e}",
            cmd.kind, cmd.id
        ));
    }
}

enum Done {
    Now(Value),
    Later(ci_deploy::Started),
}

fn dispatch(cfg: &Config, store: &Store, exe: &Path, cmd: &AgentCommand) -> Result<Done> {
    if cmd.version != COMMAND_VERSION {
        bail!("command version {} is not supported", cmd.version);
    }
    if cmd.kind == "app.admin.list" {
        return Ok(Done::Now(admin::list(store)?));
    }
    let reference = cmd.payload["app"]
        .as_str()
        .ok_or_else(|| eyre!("payload has no app"))?;
    match cmd.kind.as_str() {
        "app.admin.env" => Ok(Done::Now(admin::env(cfg, store, reference)?)),
        "app.admin.env.set" => {
            // El permiso y los cambios se comprueban aquí y otra vez en el proceso que actúa.
            let changes: portal::EnvChanges =
                serde_json::from_value(cmd.payload["secretChanges"].clone())
                    .map_err(|_| eyre!("payload has no valid changes"))?;
            let app = admin::check(cfg, store, reference, &changes)?;
            let args = [
                "app",
                "portal-run",
                &app.client_slug,
                &app.slug,
                "admin-env",
            ]
            .map(String::from)
            .to_vec();
            Ok(Done::Later(ci_deploy::start_local(
                exe,
                args,
                Some(serde_json::to_string(&changes)?),
                actor(&cmd.payload, "admin"),
                format!("variables de {reference} desde el admin"),
            )?))
        }
        "app.status" => Ok(Done::Now(portal::status(cfg, store, reference)?)),
        "app.logs" => Ok(Done::Now(portal::logs(
            cfg,
            store,
            reference,
            cmd.payload["role"].as_str(),
            cmd.payload["lines"].as_u64().unwrap_or(DEFAULT_LOG_LINES),
        )?)),
        kind => {
            // El permiso se comprueba aquí y otra vez en el proceso que actúa.
            let access = portal::allowed(cfg, store, reference)?;
            let (action, stdin) = match kind {
                "app.restart" => ("restart", None),
                "app.rollback" => ("rollback", None),
                "app.env.set" => {
                    let changes: portal::EnvChanges =
                        serde_json::from_value(cmd.payload["secretChanges"].clone())
                            .map_err(|_| eyre!("payload has no valid changes"))?;
                    portal::check_changes(&changes, &access)?;
                    ("env", Some(serde_json::to_string(&changes)?))
                }
                "app.exec" => {
                    let request = portal::Exec {
                        role: cmd.payload["role"].as_str().map(String::from),
                        command: cmd.payload["command"].as_str().unwrap_or_default().into(),
                    };
                    portal::check_command(&access, &request)?;
                    ("exec", Some(serde_json::to_string(&request)?))
                }
                "app.backup.download" => {
                    let kind = cmd.payload["service"]
                        .as_str()
                        .unwrap_or(services::POSTGRES);
                    portal::check_download(&access, store, kind)?;
                    ("download", Some(kind.to_string()))
                }
                "app.backup.restore" => {
                    let request = portal::Restore {
                        service: cmd.payload["service"]
                            .as_str()
                            .unwrap_or(services::POSTGRES)
                            .into(),
                        at: cmd.payload["at"].as_str().unwrap_or_default().into(),
                    };
                    portal::check_restore(&access, store, &request)?;
                    ("restore", Some(serde_json::to_string(&request)?))
                }
                "app.domain.set" => {
                    let change: domains::Change = serde_json::from_value(cmd.payload.clone())
                        .map_err(|_| eyre!("payload has no domain"))?;
                    portal::check_domain(&access, store, &change)?;
                    ("domain", Some(serde_json::to_string(&change)?))
                }
                other => bail!("`{other}` is advertised but not implemented"),
            };
            let args = [
                "app",
                "portal-run",
                &access.app.client_slug,
                &access.app.slug,
                action,
            ]
            .map(String::from)
            .to_vec();
            Ok(Done::Later(ci_deploy::start_local(
                exe,
                args,
                stdin,
                actor(&cmd.payload, "portal"),
                format!("{action} de {reference}"),
            )?))
        }
    }
}

/// Quién lo pidió (`portal:<id de cliente>` o `admin:<id de usuario>`), para el
/// historial. Cada familia de comandos solo admite su propio prefijo.
fn actor(payload: &Value, origin: &str) -> String {
    payload["actor"]
        .as_str()
        .filter(|a| {
            a.split_once(':').is_some_and(|(prefix, id)| {
                prefix == origin
                    && !id.is_empty()
                    && id.len() <= 20
                    && id.chars().all(|c| c.is_ascii_digit())
            })
        })
        .map_or_else(|| format!("{origin}:0"), String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_portal_commands_of_the_profile_are_taken() {
        let containers = Executor::containers();
        assert!(handles(&containers, "app.status"));
        assert!(handles(&containers, "app.admin.list"));
        assert!(handles(&containers, "app.admin.env.set"));
        assert!(!handles(&containers, "app.deploy"));
        assert!(!handles(&containers, "app.delete"));
        assert!(!handles(&containers, "system.ping"));
    }

    #[test]
    fn the_actor_is_only_a_portal_customer() {
        assert_eq!(
            actor(&json!({ "actor": "portal:12" }), "portal"),
            "portal:12"
        );
        assert_eq!(actor(&json!({ "actor": "oidc:x" }), "portal"), "portal:0");
        assert_eq!(actor(&json!({}), "portal"), "portal:0");
        assert_eq!(actor(&json!({ "actor": "admin:3" }), "admin"), "admin:3");
        assert_eq!(actor(&json!({ "actor": "portal:12" }), "admin"), "admin:0");
        assert_eq!(actor(&json!({ "actor": "admin:3" }), "portal"), "portal:0");
    }
}
