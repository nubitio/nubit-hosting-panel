//! Catálogo cerrado de comandos que nubit-control puede pedir a este servidor.
//!
//! El agente nunca es una shell remota: cada tipo se implementa a mano, con su
//! payload validado. Lo que el perfil no anuncia en [`Profile::capabilities`]
//! se rechaza sin tocar el servidor.

use std::path::PathBuf;

use color_eyre::eyre::{Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ispconfig::{self, SiteDirectory},
    site_ops,
};

/// Versión del formato de comando que entiende este agente.
pub const COMMAND_VERSION: u32 = 1;

/// Tipos cuya salida no se guarda una vez reportada ni se reutiliza ante un
/// reintento: secretos que se entregan una vez y lecturas que deben ser
/// frescas (logs, consumo).
pub const NOT_KEPT: &[&str] = &[
    "site.app.admin-password",
    "database.rotate-password",
    "site.logs.read",
    "site.usage",
    "app.deploy",
    "app.status",
    "app.logs",
    "app.exec",
    "app.backup.download",
    "app.backup.restore",
    "app.admin.list",
    "app.admin.env",
];

/// Cómo aloja sitios este servidor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Hosting propio: un contenedor por sitio.
    Containers,
    /// Junto a ISPConfig, que sigue siendo el dueño de la configuración.
    IspConfig,
}

impl Profile {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "" | "containers" => Ok(Profile::Containers),
            "ispconfig" => Ok(Profile::IspConfig),
            other => bail!("NUBIT_AGENT_PROFILE `{other}` no existe (containers o ispconfig)"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Containers => "containers",
            Profile::IspConfig => "ispconfig",
        }
    }

    /// Tipos implementados. Es lo que se publica en el inventario como
    /// `capabilities`, así Control sabe qué puede encolar aquí.
    pub fn capabilities(self) -> &'static [&'static str] {
        match self {
            Profile::Containers => &[
                "system.ping",
                "app.deploy",
                "app.status",
                "app.logs",
                "app.restart",
                "app.rollback",
                "app.env.set",
                "app.exec",
                "app.backup.download",
                "app.backup.restore",
                "app.domain.set",
                "app.admin.list",
                "app.admin.env",
                "app.admin.env.set",
            ],
            Profile::IspConfig => &["system.ping", "site.logs.read", "site.usage", "app.deploy"],
        }
    }
}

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
    #[serde(default)]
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
    !NOT_KEPT.contains(&kind)
}

/// Rutas del perfil ISPConfig (fijas en producción, temporales en tests).
pub struct IspPaths {
    pub www_root: PathBuf,
    pub log_root: PathBuf,
}

impl Default for IspPaths {
    fn default() -> Self {
        Self {
            www_root: PathBuf::from(ispconfig::WWW_ROOT),
            log_root: PathBuf::from(ispconfig::HTTPD_LOG_ROOT),
        }
    }
}

pub struct Executor {
    pub profile: Profile,
    pub sites: Option<Box<dyn SiteDirectory>>,
    pub paths: IspPaths,
}

impl Executor {
    pub fn containers() -> Self {
        Self {
            profile: Profile::Containers,
            sites: None,
            paths: IspPaths::default(),
        }
    }

    pub fn ispconfig(sites: Box<dyn SiteDirectory>, paths: IspPaths) -> Self {
        Self {
            profile: Profile::IspConfig,
            sites: Some(sites),
            paths,
        }
    }

    /// Ejecuta un comando del catálogo. Nunca entra en pánico ni ejecuta algo
    /// fuera del catálogo: lo desconocido es un fallo reportado a Control.
    pub fn execute(&self, cmd: &AgentCommand) -> Outcome {
        if cmd.version != COMMAND_VERSION {
            return Outcome::failed(format!(
                "command version {} is not supported (expected {COMMAND_VERSION})",
                cmd.version
            ));
        }
        if !self.profile.capabilities().contains(&cmd.kind.as_str()) {
            return Outcome::failed(format!(
                "hostingctl agent ({}) does not support `{}`",
                self.profile.as_str(),
                cmd.kind
            ));
        }
        match self.run(cmd) {
            Ok(output) => Outcome::succeeded(output),
            Err(e) => Outcome::failed(e.to_string()),
        }
    }

    fn run(&self, cmd: &AgentCommand) -> Result<Value> {
        match cmd.kind.as_str() {
            "system.ping" => Ok(json!({
                "agent": "hostingctl",
                "profile": self.profile.as_str(),
                "version": env!("CARGO_PKG_VERSION"),
                "time": chrono::Utc::now().to_rfc3339(),
            })),
            "site.usage" => {
                let (_, root) = self.isp_site(&cmd.payload)?;
                Ok(site_ops::usage(&root))
            }
            "site.logs.read" => {
                let (site, root) = self.isp_site(&cmd.payload)?;
                let source = cmd.payload["source"].as_str().unwrap_or("php");
                let lines = cmd.payload["lines"]
                    .as_u64()
                    .map_or(site_ops::MAX_LOG_LINES, |n| n as usize);
                site_ops::read_log(&root, &site.domain, &self.paths.log_root, source, lines)
            }
            // Corre en segundo plano desde la vuelta del agente (crate::ci_deploy).
            "app.deploy" => bail!("app.deploy is run by the agent loop, not by the executor"),
            // Necesitan la base de hostingctl: los atiende el bucle del agente (super::apps).
            other if other.starts_with("app.") => bail!("`{other}` is run by the agent loop"),
            other => bail!("`{other}` is advertised but not implemented"),
        }
    }

    /// Sitio de ISPConfig del `siteId` (dominio) del payload, ya validado.
    fn isp_site(&self, payload: &Value) -> Result<(ispconfig::IspSite, PathBuf)> {
        let sites = self
            .sites
            .as_ref()
            .ok_or_else(|| eyre!("this agent has no ISPConfig site directory"))?;
        let raw = payload["siteId"]
            .as_str()
            .ok_or_else(|| eyre!("payload.siteId is required"))?;
        let domain = ispconfig::normalize_domain(raw)?;
        let site = sites
            .find(&domain)?
            .ok_or_else(|| eyre!("site {domain} does not exist on this ISPConfig server"))?;
        let root = ispconfig::validate_site(&site, &self.paths.www_root)?;
        Ok((site, root))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::agent::ispconfig::IspSite;
    use std::{collections::HashMap, fs};

    pub fn cmd(kind: &str, version: u32) -> AgentCommand {
        AgentCommand {
            id: "1".into(),
            kind: kind.into(),
            version,
            idempotency_key: "k".into(),
            lease_token: "t".into(),
            payload: Value::Null,
        }
    }

    struct FakeSites(HashMap<String, IspSite>);

    impl SiteDirectory for FakeSites {
        fn find(&self, domain: &str) -> Result<Option<IspSite>> {
            Ok(self.0.get(domain).cloned())
        }
    }

    fn isp_executor() -> (Executor, PathBuf) {
        let base = std::env::temp_dir().join(format!("hostingctl-exec-{}", uuid::Uuid::new_v4()));
        let www = base.join("www");
        let root = www.join("clients/client1/web1");
        fs::create_dir_all(root.join("web")).unwrap();
        fs::create_dir_all(root.join("log")).unwrap();
        fs::write(root.join("web/index.html"), "hola").unwrap();
        let site = IspSite {
            domain_id: 1,
            domain: "example.com".into(),
            document_root: root.clone(),
            system_user: "web1".into(),
            system_group: "client1".into(),
            active: true,
        };
        let sites = FakeSites(HashMap::from([("example.com".to_string(), site)]));
        let paths = IspPaths {
            www_root: www,
            log_root: base.join("httpd"),
        };
        (Executor::ispconfig(Box::new(sites), paths), root)
    }

    fn with_payload(kind: &str, payload: Value) -> AgentCommand {
        AgentCommand {
            payload,
            ..cmd(kind, 1)
        }
    }

    #[test]
    fn ping_succeeds_with_the_agent_version_and_profile() {
        let outcome = Executor::containers().execute(&cmd("system.ping", 1));
        assert_eq!(outcome.status, Status::Succeeded);
        let output = outcome.output.unwrap();
        assert_eq!(output["agent"], "hostingctl");
        assert_eq!(output["profile"], "containers");
        assert_eq!(output["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn unknown_types_fail_closed() {
        let outcome = Executor::containers().execute(&cmd("site.create", 1));
        assert_eq!(outcome.status, Status::Failed);
        assert!(outcome.error.unwrap().contains("site.create"));
    }

    #[test]
    fn each_profile_only_runs_its_own_catalogue() {
        let outcome = Executor::containers().execute(&with_payload(
            "site.usage",
            json!({"siteId": "example.com"}),
        ));
        assert_eq!(outcome.status, Status::Failed);
        assert!(!Profile::IspConfig.capabilities().contains(&"site.create"));
    }

    #[test]
    fn another_command_version_is_refused() {
        let outcome = Executor::containers().execute(&cmd("system.ping", 2));
        assert_eq!(outcome.status, Status::Failed);
    }

    #[test]
    fn profiles_parse() {
        assert_eq!(Profile::parse("").unwrap(), Profile::Containers);
        assert_eq!(Profile::parse("ispconfig").unwrap(), Profile::IspConfig);
        assert!(Profile::parse("plesk").is_err());
    }

    #[test]
    fn usage_of_an_ispconfig_site() {
        let (executor, _) = isp_executor();
        let outcome = executor.execute(&with_payload(
            "site.usage",
            json!({"siteId": "Example.com"}),
        ));
        assert_eq!(outcome.status, Status::Succeeded, "{:?}", outcome.error);
        assert_eq!(outcome.output.unwrap(), json!({"bytes": 4, "files": 1}));
    }

    #[test]
    fn logs_of_an_ispconfig_site() {
        let (executor, root) = isp_executor();
        fs::write(root.join("log/error.log"), "a\nb\nc\n").unwrap();
        let outcome = executor.execute(&with_payload(
            "site.logs.read",
            json!({"siteId": "example.com", "source": "php", "lines": 2}),
        ));
        assert_eq!(outcome.status, Status::Succeeded, "{:?}", outcome.error);
        assert_eq!(
            outcome.output.unwrap(),
            json!({"source": "php", "lines": ["b", "c"]})
        );
    }

    #[test]
    fn unknown_or_invalid_sites_fail() {
        let (executor, _) = isp_executor();
        for payload in [
            json!({"siteId": "other.com"}),
            json!({"siteId": "../../etc"}),
            json!({}),
        ] {
            let outcome = executor.execute(&with_payload("site.usage", payload));
            assert_eq!(outcome.status, Status::Failed);
        }
    }

    #[test]
    fn every_capability_is_implemented() {
        let (executor, _) = isp_executor();
        for profile in [Profile::Containers, Profile::IspConfig] {
            for kind in profile.capabilities() {
                let outcome =
                    executor.execute(&with_payload(kind, json!({"siteId": "example.com"})));
                assert!(
                    !outcome
                        .error
                        .unwrap_or_default()
                        .contains("not implemented"),
                    "{kind} is advertised but not implemented"
                );
            }
        }
    }

    #[test]
    fn reads_and_secrets_are_never_replayed() {
        assert!(!replayable("site.app.admin-password"));
        assert!(!replayable("site.logs.read"));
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
