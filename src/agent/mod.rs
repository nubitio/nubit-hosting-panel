//! `hostingctl agent`: servicio que recibe comandos de nubit-control y los
//! aplica en este servidor. Reemplaza a nubit-agent (Go) con el mismo contrato.
//!
//! Vuelta del servicio:
//! 1. reporta los resultados pendientes del diario (nada nuevo si falla);
//! 2. publica el inventario al arrancar y cada cinco minutos;
//! 3. consulta trabajos (Control espera hasta 20 s si no hay);
//! 4. ejecuta cada comando bajo el lock del agente, lo registra y lo reporta.
//!
//! Los deploys pedidos desde GitHub Actions (`app.deploy`) se verifican al
//! recibirlos y corren en un proceso aparte: el agente sigue atendiendo y
//! reporta cada uno cuando termina.
//!
//! Si el binario fue reemplazado (auto-update), sale entre vueltas, nunca con
//! un comando ni un deploy a medias; systemd lo vuelve a levantar con la
//! versión nueva.

pub mod apps;
pub mod client;
pub mod command;
pub mod inventory;
pub mod ispconfig;
pub mod journal;
pub mod site_ops;

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use color_eyre::eyre::{Context, Result, bail, eyre};

use self::command::Outcome;
use self::{
    client::{ControlClient, ReportOutcome},
    command::{AgentCommand, Executor, IspPaths, Profile},
    ispconfig::{DbDirectory, IspConfigConf},
};
use crate::{ci_deploy, config::Config, deploy::DeployLock, oidc, store::Store, tenant, usage};

pub const UNIT_NAME: &str = "hostingctl-agent";
pub const ENV_FILE: &str = "/etc/hostingctl/agent.env";
const INVENTORY_EVERY: Duration = Duration::from_secs(300);
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);
const JOURNAL_KEEP_DAYS: i64 = 30;
/// Nombre del lock que toma el agente mientras ejecuta: el auto-update no
/// instala una versión nueva mientras exista.
const LOCK_NAME: &str = "agent";

pub struct Settings {
    pub control_url: String,
    pub token: String,
    pub poll_interval: Duration,
    pub allow_http: bool,
    pub profile: Profile,
    pub ispconfig_config: PathBuf,
}

impl Settings {
    pub fn from_env() -> Result<Self> {
        let control_url = std::env::var("NUBIT_CONTROL_URL")
            .map_err(|_| eyre!("falta NUBIT_CONTROL_URL (ver {ENV_FILE})"))?;
        let token = std::env::var("NUBIT_AGENT_TOKEN")
            .map_err(|_| eyre!("falta NUBIT_AGENT_TOKEN (ver {ENV_FILE})"))?;
        let poll_interval = match std::env::var("NUBIT_AGENT_POLL_INTERVAL") {
            Ok(raw) => parse_duration(&raw)?,
            Err(_) => Duration::from_secs(15),
        };
        let allow_http = matches!(
            std::env::var("NUBIT_CONTROL_ALLOW_HTTP").as_deref(),
            Ok("1" | "true")
        );
        let profile = Profile::parse(&std::env::var("NUBIT_AGENT_PROFILE").unwrap_or_default())?;
        let ispconfig_config = std::env::var("NUBIT_ISPCONFIG_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(ispconfig::DEFAULT_CONFIG_PATH));
        Ok(Self {
            control_url,
            token,
            poll_interval,
            allow_http,
            profile,
            ispconfig_config,
        })
    }
}

/// `15`, `15s`, `2m`.
pub fn parse_duration(raw: &str) -> Result<Duration> {
    let raw = raw.trim();
    let (number, unit) = match raw.strip_suffix('s') {
        Some(n) => (n, 1),
        None => match raw.strip_suffix('m') {
            Some(n) => (n, 60),
            None => (raw, 1),
        },
    };
    let value: u64 = number
        .parse()
        .map_err(|_| eyre!("duración inválida `{raw}` (usa p. ej. 15s o 2m)"))?;
    if value == 0 {
        bail!("la duración no puede ser 0");
    }
    Ok(Duration::from_secs(value * unit))
}

pub fn run(cfg: &Config, store: &Store) -> Result<()> {
    let settings = Settings::from_env()?;
    let client = ControlClient::new(&settings.control_url, &settings.token, settings.allow_http)?;
    let locks_dir = cfg.data_dir.join("locks");
    let binary = BinaryWatch::start();
    let (executor, isp_conf) = build_executor(&settings)?;

    log(&format!(
        "hostingctl agent v{} ({}) → {} (capacidades: {})",
        env!("CARGO_PKG_VERSION"),
        settings.profile.as_str(),
        settings.control_url,
        settings.profile.capabilities().join(", ")
    ));

    let mut last_inventory: Option<Instant> = None;
    let mut last_prune: Option<Instant> = None;
    let mut last_usage: Option<Instant> = None;
    let verifier = oidc::Verifier::new(oidc::OidcConfig::audience(cfg.deploy_oidc.as_ref()));
    let exe = std::env::current_exe()?;
    let mut deploys: Vec<(AgentCommand, ci_deploy::Started)> = Vec::new();

    loop {
        finish_deploys(store, &mut deploys);
        // Con un deploy en curso no se sale: systemd mataría al proceso hijo.
        if binary.replaced() && deploys.is_empty() {
            log(
                "el binario cambió (auto-update): saliendo para que systemd arranque la versión nueva",
            );
            return Ok(());
        }
        let started = Instant::now();

        if last_prune.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
            match journal::prune(store, JOURNAL_KEEP_DAYS) {
                Ok(n) if n > 0 => log(&format!("diario: {n} resultado(s) antiguos borrados")),
                Ok(_) => {}
                Err(e) => log(&format!("diario: no se pudo podar: {e}")),
            }
            last_prune = Some(Instant::now());
        }

        if let Err(e) = tenant::repair(cfg, store) {
            log(&format!("redes de clientes: {e}"));
        }

        if last_usage.is_none_or(|t| t.elapsed() >= usage::EVERY) {
            if let Err(e) = usage::sample(store) {
                log(&format!("consumo: {e}"));
            }
            last_usage = Some(Instant::now());
        }

        if let Err(e) = flush(store, &client) {
            log(&format!("{e}; se reintenta en la próxima vuelta"));
            std::thread::sleep(settings.poll_interval);
            continue;
        }

        if last_inventory.is_none_or(|t| t.elapsed() >= INVENTORY_EVERY) {
            let mut report = inventory::collect(settings.profile, isp_conf.as_ref());
            match usage::health(store) {
                Ok(apps) => report["apps"] = serde_json::Value::Array(apps),
                Err(e) => log(&format!("estado de las apps: {e}")),
            }
            match client.publish_inventory(&report) {
                Ok(()) => last_inventory = Some(Instant::now()),
                Err(e) => log(&format!("{e}")),
            }
        }

        let commands = match client.fetch_jobs() {
            Ok(commands) => commands,
            Err(e) => {
                log(&format!("{e}"));
                std::thread::sleep(settings.poll_interval);
                continue;
            }
        };

        // Estos comandos ya están concedidos a este agente: se ejecutan todos
        // aunque Control no acepte resultados ahora; quedan en el diario.
        let mut reporting = true;
        for cmd in &commands {
            if cmd.kind == ci_deploy::KIND {
                start_deploy(store, &verifier, &exe, &mut deploys, cmd);
                continue;
            }
            if apps::handles(&executor, &cmd.kind) {
                apps::run(cfg, store, &exe, &mut deploys, cmd);
            } else if let Err(e) = process(store, &locks_dir, &executor, cmd) {
                // Sin registro no se reporta nada: Control lo reenviará cuando
                // venza la concesión, y el comando es idempotente.
                log(&format!("comando {} ({}): {e}", cmd.id, cmd.kind));
            }
            if reporting && let Err(e) = flush(store, &client) {
                log(&format!("{e}; se reintenta en la próxima vuelta"));
                reporting = false;
            }
        }

        // Si Control respondió al instante sin trabajo (no espera), no
        // martillarlo.
        if commands.is_empty() && started.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(settings.poll_interval);
        }
    }
}

/// Arma el ejecutor del perfil. En `ispconfig` lee `config.inc.php` y prueba
/// la conexión a `dbispconfig` antes de aceptar trabajo.
fn build_executor(settings: &Settings) -> Result<(Executor, Option<IspConfigConf>)> {
    match settings.profile {
        Profile::Containers => Ok((Executor::containers(), None)),
        Profile::IspConfig => {
            let conf = ispconfig::read_conf(&settings.ispconfig_config)?;
            let directory = DbDirectory::new(conf.clone());
            directory.check()?;
            log(&format!(
                "ISPConfig {} · server_id {}",
                conf.version.as_deref().unwrap_or("?"),
                conf.server_id
            ));
            Ok((
                Executor::ispconfig(Box::new(directory), IspPaths::default()),
                Some(conf),
            ))
        }
    }
}

/// Ejecuta (o reutiliza) un comando y deja su resultado en el diario.
pub fn process(
    store: &Store,
    locks_dir: &Path,
    executor: &Executor,
    cmd: &AgentCommand,
) -> Result<()> {
    if journal::is_recorded(store, &cmd.id)? {
        // Control lo reenvió porque no recibió el resultado: se reporta el
        // registrado, no se vuelve a ejecutar.
        return Ok(());
    }
    if let Some(previous) = journal::previous_success(store, cmd)? {
        log(&format!(
            "{} id={}: ya aplicado con la misma clave, se reutiliza el resultado",
            cmd.kind, cmd.id
        ));
        return journal::record(store, cmd, &previous);
    }

    log(&format!("ejecutando {} id={}", cmd.kind, cmd.id));
    let outcome = {
        let _lock =
            DeployLock::acquire(locks_dir, LOCK_NAME).wrap_err("tomando el lock del agente")?;
        executor.execute(cmd)
    };
    log(&format!(
        "{} id={}: {}{}",
        cmd.kind,
        cmd.id,
        outcome.status.as_str(),
        outcome
            .error
            .as_deref()
            .map(|e| format!(" ({e})"))
            .unwrap_or_default()
    ));
    journal::record(store, cmd, &outcome)
}

/// Verifica un `app.deploy` y lo arranca en segundo plano; si se rechaza, el
/// rechazo queda en el diario para reportarlo.
fn start_deploy(
    store: &Store,
    verifier: &oidc::Verifier,
    exe: &Path,
    deploys: &mut Vec<(AgentCommand, ci_deploy::Started)>,
    cmd: &AgentCommand,
) {
    let known = journal::is_recorded(store, &cmd.id).unwrap_or(true)
        || deploys.iter().any(|(running, _)| running.id == cmd.id);
    if known {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    match ci_deploy::start(store, verifier, exe, &cmd.payload, now) {
        Ok(started) => {
            log(&format!(
                "app.deploy id={}: {} por {}",
                cmd.id, started.what, started.actor
            ));
            deploys.push((cmd.clone(), started));
        }
        Err(e) => {
            log(&format!("app.deploy id={}: rechazado: {e}", cmd.id));
            if let Err(e) = journal::record(store, cmd, &Outcome::failed(e.to_string())) {
                log(&format!(
                    "app.deploy id={}: no se pudo registrar: {e}",
                    cmd.id
                ));
            }
        }
    }
}

/// Registra los deploys que terminaron; se reportan en el próximo `flush`.
fn finish_deploys(store: &Store, deploys: &mut Vec<(AgentCommand, ci_deploy::Started)>) {
    let mut i = 0;
    while i < deploys.len() {
        let Some(finished) = deploys[i].1.poll() else {
            i += 1;
            continue;
        };
        let (cmd, started) = deploys.remove(i);
        // En la consola el código de salida es del comando del cliente: se informa,
        // no es un fallo de la plataforma.
        let outcome = if cmd.kind == "app.backup.download" && finished.exit_code == 0 {
            // La última línea es el enlace; va aparte del registro.
            Outcome::succeeded(serde_json::json!({
                "url": finished.log.trim().lines().last().unwrap_or_default(),
            }))
        } else if finished.exit_code == 0 || cmd.kind == "app.exec" {
            Outcome::succeeded(finished.output())
        } else {
            Outcome {
                status: command::Status::Failed,
                output: Some(finished.output()),
                error: Some(format!("terminó con código {}", finished.exit_code)),
            }
        };
        log(&format!(
            "{} id={}: {} terminó con código {}",
            cmd.kind, cmd.id, started.what, finished.exit_code
        ));
        if let Err(e) = journal::record(store, &cmd, &outcome) {
            log(&format!(
                "app.deploy id={}: no se pudo registrar: {e}",
                cmd.id
            ));
        }
    }
}

/// Reporta todo lo pendiente; se detiene en el primer error de red.
fn flush(store: &Store, client: &ControlClient) -> Result<()> {
    for result in journal::pending(store)? {
        match client.report(&result)? {
            ReportOutcome::Accepted => journal::mark_reported(store, &result.command_id, None)?,
            ReportOutcome::LeaseRejected(code) => {
                log(&format!(
                    "Control rechazó el resultado {} ({code}): concesión vencida o trabajo cancelado; se descarta",
                    result.command_id
                ));
                journal::mark_reported(
                    store,
                    &result.command_id,
                    Some(&format!("rechazado por Control ({code})")),
                )?;
            }
        }
    }
    Ok(())
}

fn log(message: &str) {
    // journald agrega la fecha; stdout del servicio va al journal.
    println!("{message}");
}

/// Detecta que el binario en disco ya no es el que está corriendo.
struct BinaryWatch {
    path: Option<PathBuf>,
    initial: Option<(u64, SystemTime)>,
}

impl BinaryWatch {
    fn start() -> Self {
        let path = std::env::current_exe()
            .ok()
            .and_then(|p| p.canonicalize().ok());
        let initial = path.as_deref().and_then(fingerprint);
        Self { path, initial }
    }

    fn replaced(&self) -> bool {
        match (&self.path, &self.initial) {
            (Some(path), Some(initial)) => fingerprint(path).is_some_and(|now| now != *initial),
            _ => false,
        }
    }
}

fn fingerprint(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((inode, meta.modified().ok()?))
}

// ---------------------------------------------------------------------------
// Instalación como servicio de systemd
// ---------------------------------------------------------------------------

pub fn unit_file(binary: &str) -> String {
    format!(
        r#"[Unit]
Description=Nubit Hosting Panel — agente de nubit-control
Documentation=https://github.com/nubitio/nubit-hosting-panel
After=docker.service network-online.target
Wants=docker.service network-online.target

[Service]
Type=simple
EnvironmentFile={ENV_FILE}
ExecStart={binary} agent run
Restart=always
RestartSec=5
StandardOutput=journal
StandardError=journal
SyslogIdentifier={UNIT_NAME}

[Install]
WantedBy=multi-user.target
"#
    )
}

pub fn env_file(control_url: &str, token: &str, profile: Profile) -> String {
    format!(
        "NUBIT_CONTROL_URL={control_url}\nNUBIT_AGENT_TOKEN={token}\nNUBIT_AGENT_PROFILE={}\n",
        profile.as_str()
    )
}

/// Escribe el env (0600) y la unidad, y arranca el servicio.
pub fn install(binary: &str, control_url: &str, token: &str, profile: Profile) -> Result<()> {
    if binary.chars().any(char::is_whitespace) {
        bail!("la ruta del binario no puede tener espacios: {binary}");
    }
    let control_url = client::validate_base_url(control_url, false)?;
    let token = token.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        bail!("el token está vacío o tiene espacios");
    }

    let env_path = Path::new(ENV_FILE);
    if let Some(dir) = env_path.parent() {
        fs::create_dir_all(dir).wrap_err_with(|| format!("creando {}", dir.display()))?;
    }
    write_private(env_path, &env_file(&control_url, token, profile))?;

    let unit_path = format!("/etc/systemd/system/{UNIT_NAME}.service");
    fs::write(&unit_path, unit_file(binary))
        .wrap_err_with(|| format!("escribiendo {unit_path} (¿permisos de root?)"))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT_NAME])?;
    systemctl(&["restart", UNIT_NAME])?;
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let _ = systemctl(&["disable", "--now", UNIT_NAME]);
    let unit_path = format!("/etc/systemd/system/{UNIT_NAME}.service");
    if Path::new(&unit_path).exists() {
        fs::remove_file(&unit_path).wrap_err_with(|| format!("eliminando {unit_path}"))?;
    }
    systemctl(&["daemon-reload"])?;
    // El env (con el token) se deja: borrarlo es decisión del operador.
    Ok(())
}

pub fn service_state() -> String {
    std::process::Command::new("systemctl")
        .args(["is-active", UNIT_NAME])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "desconocido".to_string())
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .wrap_err_with(|| format!("escribiendo {}", path.display()))?;
        // `mode` solo aplica al crear: forzarlo si ya existía.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        file.write_all(contents.as_bytes())?;
    }
    #[cfg(not(unix))]
    fs::write(path, contents)?;
    Ok(())
}

fn systemctl(args: &[&str]) -> Result<()> {
    let status = std::process::Command::new("systemctl")
        .args(args)
        .status()
        .wrap_err("ejecutando systemctl")?;
    if !status.success() {
        bail!("systemctl {} falló", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn store() -> Store {
        let path = std::env::temp_dir().join(format!(
            "hostingctl-agent-run-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        Store::open(&path).unwrap()
    }

    fn locks() -> PathBuf {
        std::env::temp_dir().join(format!("hostingctl-agent-locks-{}", uuid::Uuid::new_v4()))
    }

    fn cmd(id: &str, kind: &str, key: &str) -> AgentCommand {
        AgentCommand {
            id: id.into(),
            kind: kind.into(),
            version: 1,
            idempotency_key: key.into(),
            lease_token: "t".into(),
            payload: Value::Null,
        }
    }

    #[test]
    fn parses_intervals() {
        assert_eq!(parse_duration("15").unwrap(), Duration::from_secs(15));
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert!(parse_duration("0").is_err());
        assert!(parse_duration("soon").is_err());
    }

    #[test]
    fn a_resent_command_is_not_executed_twice() {
        let store = store();
        let locks = locks();
        let c = cmd("1", "system.ping", "k");
        process(&store, &locks, &Executor::containers(), &c).unwrap();
        process(&store, &locks, &Executor::containers(), &c).unwrap();
        assert_eq!(journal::pending(&store).unwrap().len(), 1);
    }

    #[test]
    fn a_new_job_with_the_same_key_reuses_the_success() {
        let store = store();
        let locks = locks();
        process(
            &store,
            &locks,
            &Executor::containers(),
            &cmd("1", "system.ping", "k"),
        )
        .unwrap();
        process(
            &store,
            &locks,
            &Executor::containers(),
            &cmd("2", "system.ping", "k"),
        )
        .unwrap();
        let pending = journal::pending(&store).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].outcome.output, pending[1].outcome.output);
    }

    #[test]
    fn unsupported_commands_are_recorded_as_failures() {
        let store = store();
        process(
            &store,
            &locks(),
            &Executor::containers(),
            &cmd("1", "site.create", "k"),
        )
        .unwrap();
        let pending = journal::pending(&store).unwrap();
        assert_eq!(pending[0].outcome.status, command::Status::Failed);
    }

    #[test]
    fn the_lock_is_released_after_each_command() {
        let store = store();
        let locks = locks();
        process(
            &store,
            &locks,
            &Executor::containers(),
            &cmd("1", "system.ping", "a"),
        )
        .unwrap();
        assert_eq!(crate::deploy::active_deploy_pid(&locks), None);
    }

    #[test]
    fn unit_runs_the_agent_with_its_env_file() {
        let unit = unit_file("/usr/local/bin/hostingctl");
        assert!(unit.contains("ExecStart=/usr/local/bin/hostingctl agent run"));
        assert!(unit.contains(&format!("EnvironmentFile={ENV_FILE}")));
        assert!(unit.contains("Restart=always"));
    }
}
