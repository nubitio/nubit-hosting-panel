//! Catálogo cerrado de comandos que nubit-control puede pedir a este servidor.
//!
//! El agente nunca es una shell remota: cada tipo se implementa a mano, con su
//! payload validado. Un tipo que no está en [`CAPABILITIES`] se rechaza.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Versión del formato de comando que entiende este agente.
pub const COMMAND_VERSION: u32 = 1;

/// Tipos implementados. Es lo que se publica en el inventario como
/// `capabilities`, así Control sabe qué puede encolar aquí.
pub const CAPABILITIES: &[&str] = &["system.ping"];

/// Tipos cuyo resultado lleva un secreto que se entrega una sola vez: no se
/// reutiliza ante un reintento con la misma clave y su salida se borra del
/// diario en cuanto Control la recibe.
pub const SECRET_OUTPUT: &[&str] = &["site.app.admin-password", "database.rotate-password"];

/// Un comando tal como lo entrega `GET /api/agent/jobs`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCommand {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub version: u32,
    pub idempotency_key: String,
    pub lease_token: String,
    // Lo leerán los comandos con datos (site.create, database.create, …).
    #[serde(default)]
    #[allow(dead_code)]
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Succeeded,
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Succeeded => "succeeded",
            Status::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "succeeded" => Some(Status::Succeeded),
            "failed" => Some(Status::Failed),
            _ => None,
        }
    }
}

/// Resultado de ejecutar un comando, listo para reportar.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub status: Status,
    pub output: Option<Value>,
    pub error: Option<String>,
}

impl Outcome {
    pub fn succeeded(output: Value) -> Self {
        Self {
            status: Status::Succeeded,
            output: Some(output),
            error: None,
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            status: Status::Failed,
            output: None,
            error: Some(error.into()),
        }
    }
}

/// Si un éxito anterior con la misma clave de idempotencia puede devolverse
/// sin volver a ejecutar.
pub fn replayable(kind: &str) -> bool {
    !SECRET_OUTPUT.contains(&kind)
}

/// Ejecuta un comando del catálogo. Nunca entra en pánico ni ejecuta algo
/// fuera del catálogo: lo desconocido es un fallo reportado a Control.
pub fn execute(cmd: &AgentCommand) -> Outcome {
    if cmd.version != COMMAND_VERSION {
        return Outcome::failed(format!(
            "command version {} is not supported (expected {COMMAND_VERSION})",
            cmd.version
        ));
    }
    match cmd.kind.as_str() {
        "system.ping" => Outcome::succeeded(json!({
            "agent": "hostingctl",
            "version": env!("CARGO_PKG_VERSION"),
            "time": chrono::Utc::now().to_rfc3339(),
        })),
        other => Outcome::failed(format!("hostingctl agent does not support `{other}` yet")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(kind: &str, version: u32) -> AgentCommand {
        AgentCommand {
            id: "1".into(),
            kind: kind.into(),
            version,
            idempotency_key: "k".into(),
            lease_token: "t".into(),
            payload: Value::Null,
        }
    }

    #[test]
    fn ping_succeeds_with_the_agent_version() {
        let outcome = execute(&cmd("system.ping", 1));
        assert_eq!(outcome.status, Status::Succeeded);
        let output = outcome.output.unwrap();
        assert_eq!(output["agent"], "hostingctl");
        assert_eq!(output["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn unknown_types_fail_closed() {
        let outcome = execute(&cmd("site.create", 1));
        assert_eq!(outcome.status, Status::Failed);
        assert!(outcome.error.unwrap().contains("site.create"));
        assert!(!CAPABILITIES.contains(&"site.create"));
    }

    #[test]
    fn another_command_version_is_refused() {
        let outcome = execute(&cmd("system.ping", 2));
        assert_eq!(outcome.status, Status::Failed);
    }

    #[test]
    fn every_capability_is_executable() {
        for kind in CAPABILITIES {
            assert_eq!(
                execute(&cmd(kind, 1)).status,
                Status::Succeeded,
                "{kind} is advertised but not executable"
            );
        }
    }

    #[test]
    fn secret_outputs_are_never_replayed() {
        assert!(!replayable("site.app.admin-password"));
        assert!(replayable("system.ping"));
    }

    #[test]
    fn decodes_the_control_payload() {
        let raw = r#"{"id":"42","type":"system.ping","version":1,"idempotencyKey":"k1","leaseToken":"abc","payload":{}}"#;
        let cmd: AgentCommand = serde_json::from_str(raw).unwrap();
        assert_eq!(cmd.id, "42");
        assert_eq!(cmd.kind, "system.ping");
        assert_eq!(cmd.lease_token, "abc");
    }
}
