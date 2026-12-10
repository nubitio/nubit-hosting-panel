//! Cliente del contrato agente ↔ nubit-control (el mismo que usaba nubit-agent):
//!
//! - `GET  /api/agent/jobs?wait=N` — espera hasta N s y entrega los comandos.
//! - `POST /api/agent/jobs/{id}/result` — con `X-Agent-Lease-Token`.
//! - `POST /api/agent/inventory` — qué es este servidor y qué sabe hacer.
//!
//! Todas las llamadas llevan `X-Agent-Token` (no `Authorization`, para no
//! cruzarse con el autenticador de usuarios de Control).

use std::time::Duration;

use color_eyre::eyre::{Result, bail, eyre};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::command::AgentCommand;
use super::journal::PendingResult;

/// Segundos que Control mantiene abierta la consulta si no hay trabajo.
pub const LONG_POLL_SECS: u64 = 20;

pub struct ControlClient {
    base: String,
    token: String,
    http: ureq::Agent,
}

/// Cómo terminó el envío de un resultado.
#[derive(Debug, PartialEq, Eq)]
pub enum ReportOutcome {
    Accepted,
    /// Control ya no reconoce la concesión (venció o el trabajo se canceló):
    /// reintentar no sirve.
    LeaseRejected(u16),
}

#[derive(Deserialize)]
struct JobsResponse {
    #[serde(default)]
    commands: Vec<AgentCommand>,
}

impl ControlClient {
    pub fn new(base_url: &str, token: &str, allow_http: bool) -> Result<Self> {
        let base = validate_base_url(base_url, allow_http)?;
        if token.trim().is_empty() {
            bail!("NUBIT_AGENT_TOKEN está vacío");
        }
        let http: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(LONG_POLL_SECS + 40)))
            .http_status_as_error(false)
            .user_agent(concat!("hostingctl-agent/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Ok(Self {
            base,
            token: token.trim().to_string(),
            http,
        })
    }

    pub fn fetch_jobs(&self) -> Result<Vec<AgentCommand>> {
        let url = format!("{}/api/agent/jobs?wait={LONG_POLL_SECS}", self.base);
        let mut response = self
            .http
            .get(&url)
            .header("X-Agent-Token", &self.token)
            .call()
            .map_err(|e| eyre!("consultando trabajos: {e}"))?;
        let status = response.status().as_u16();
        if status != 200 {
            bail!("consultando trabajos: Control respondió {status}");
        }
        let body: JobsResponse = response
            .body_mut()
            .read_json()
            .map_err(|e| eyre!("respuesta de trabajos inválida: {e}"))?;
        Ok(body.commands)
    }

    pub fn report(&self, result: &PendingResult) -> Result<ReportOutcome> {
        let url = format!(
            "{}/api/agent/jobs/{}/result",
            self.base,
            urlencode_segment(&result.command_id)
        );
        let response = self
            .http
            .post(&url)
            .header("X-Agent-Token", &self.token)
            .header("X-Agent-Lease-Token", &result.lease_token)
            .send_json(result_body(result))
            .map_err(|e| eyre!("reportando el resultado {}: {e}", result.command_id))?;
        match response.status().as_u16() {
            200 | 204 => Ok(ReportOutcome::Accepted),
            // 404: el trabajo ya no existe; 409: la concesión venció o la
            // tomó otro intento. Ninguno se arregla reintentando.
            code @ (404 | 409) => Ok(ReportOutcome::LeaseRejected(code)),
            code => bail!(
                "reportando el resultado {}: Control respondió {code}",
                result.command_id
            ),
        }
    }

    pub fn publish_inventory(&self, inventory: &Value) -> Result<()> {
        let url = format!("{}/api/agent/inventory", self.base);
        let response = self
            .http
            .post(&url)
            .header("X-Agent-Token", &self.token)
            .send_json(inventory)
            .map_err(|e| eyre!("publicando inventario: {e}"))?;
        match response.status().as_u16() {
            200 | 204 => Ok(()),
            code => bail!("publicando inventario: Control respondió {code}"),
        }
    }
}

/// Cuerpo de `POST /api/agent/jobs/{id}/result`.
pub fn result_body(result: &PendingResult) -> Value {
    let mut body = json!({ "status": result.outcome.status.as_str() });
    if let Some(output) = &result.outcome.output {
        body["output"] = output.clone();
    }
    if let Some(error) = &result.outcome.error {
        body["error"] = Value::String(error.clone());
    }
    body
}

/// HTTPS obligatorio salvo en loopback (o con `NUBIT_CONTROL_ALLOW_HTTP` para
/// pruebas), sin credenciales en la URL. Devuelve la base sin `/` final.
pub fn validate_base_url(raw: &str, allow_http: bool) -> Result<String> {
    let url = Url::parse(raw.trim()).map_err(|_| eyre!("NUBIT_CONTROL_URL inválida: {raw}"))?;
    let host = url
        .host_str()
        .ok_or_else(|| eyre!("NUBIT_CONTROL_URL no tiene host"))?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("NUBIT_CONTROL_URL no debe llevar credenciales");
    }
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1");
    match url.scheme() {
        "https" => {}
        "http" if loopback || allow_http => {}
        _ => bail!("NUBIT_CONTROL_URL debe usar HTTPS (salvo en loopback)"),
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn urlencode_segment(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::command::Outcome;

    #[test]
    fn requires_https_except_on_loopback() {
        assert_eq!(
            validate_base_url("https://hosting.nubit.pe/", false).unwrap(),
            "https://hosting.nubit.pe"
        );
        assert!(validate_base_url("http://hosting.nubit.pe", false).is_err());
        assert!(validate_base_url("http://hosting.nubit.pe", true).is_ok());
        assert!(validate_base_url("http://127.0.0.1:8080", false).is_ok());
        assert!(validate_base_url("http://localhost", false).is_ok());
        assert!(validate_base_url("https://u:p@hosting.nubit.pe", false).is_err());
        assert!(validate_base_url("ftp://hosting.nubit.pe", true).is_err());
    }

    #[test]
    fn result_body_matches_the_control_contract() {
        let ok = PendingResult {
            command_id: "1".into(),
            lease_token: "t".into(),
            outcome: Outcome::succeeded(json!({"a": 1})),
        };
        assert_eq!(
            result_body(&ok),
            json!({"status": "succeeded", "output": {"a": 1}})
        );
        let failed = PendingResult {
            outcome: Outcome::failed("boom"),
            ..ok
        };
        assert_eq!(
            result_body(&failed),
            json!({"status": "failed", "error": "boom"})
        );
    }

    #[test]
    fn job_ids_cannot_escape_the_path() {
        assert_eq!(urlencode_segment("12/../x"), "12x");
    }
}
