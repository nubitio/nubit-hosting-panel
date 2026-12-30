use std::{
    collections::BTreeSet,
    io::{Read, Write},
    net::{IpAddr, ToSocketAddrs},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use chrono::{NaiveDateTime, Utc};
use color_eyre::eyre::{Result, eyre};

use crate::{config::Config, db, store::Store};

pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

impl Check {
    fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: true,
            detail: detail.into(),
        }
    }

    fn fail(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: false,
            detail: detail.into(),
        }
    }
}

pub fn run(cfg: &Config, store: &Store) -> Result<Vec<Check>> {
    let mut checks = Vec::new();

    let docker = command_exists("docker");
    let host = ContainerHost {
        docker: docker.ok,
        caddyfile: cfg.caddyfile_path.exists(),
        apps: store.list_apps()?.len(),
        db_servers: store.list_db_servers()?.len(),
        stacks: store.list_stacks()?.len(),
    };
    if host.is_container_host() {
        checks.push(docker);
        checks.push(path_exists("Caddyfile", &cfg.caddyfile_path));
        checks.push(caddy_import_check(cfg));

        if let Some(parent) = cfg.caddy_managed_path.parent() {
            checks.push(path_exists("Caddy managed dir", parent));
        }

        checks.push(container_exists("caddy"));
    } else {
        checks.push(Check::ok(
            "Contenedores",
            "servidor sin Docker ni apps (p. ej. ISPConfig): se omiten Docker y Caddy",
        ));
    }

    for server in store.list_db_servers()? {
        checks.push(container_exists(&server.name));

        if cfg.db_url(&server.name).is_some() {
            checks.push(Check::ok(
                format!("DB credential {}", server.name),
                "env/config presente",
            ));
        } else {
            checks.push(Check::fail(
                format!("DB credential {}", server.name),
                format!(
                    "falta HOSTINGCTL_DB_{}_URL o [db_servers.{}].url",
                    server.name.to_ascii_uppercase().replace('-', "_"),
                    server.name
                ),
            ));
        }

        match db::check_connection(cfg, &server) {
            Ok(()) => checks.push(Check::ok(
                format!("DB connect {}", server.name),
                "SELECT 1 OK",
            )),
            Err(err) => checks.push(Check::fail(
                format!("DB connect {}", server.name),
                err.to_string(),
            )),
        }

        if server.kind == "mssql" {
            checks.push(mssql_sqlcmd_check(cfg, &server.name));
        }
    }

    if let Some(check) = service_backup_check(store)? {
        checks.push(check);
    }
    checks.extend(disk_checks(&[Path::new("/"), &cfg.data_dir]));
    checks.extend(memory_check());
    if host.docker {
        checks.push(containers_check());
    }
    if let Some(check) = openbao_check(cfg) {
        checks.push(check);
    }
    if let Some(check) = offsite_check(cfg) {
        checks.push(check);
    }

    // ── SSH checks ──────────────────────────────────────────────────────
    for user in store.list_ssh_users()? {
        // ¿Shell existe en el sistema?
        checks.push(path_exists(
            &format!("SSH shell {}", user.username),
            std::path::Path::new(&user.shell),
        ));
        // ¿Usuario existe en el sistema?
        checks.push(system_user_exists(&user.username));
        // ¿authorized_keys existe?
        let ak = std::path::Path::new(&user.home_dir)
            .join(".ssh")
            .join("authorized_keys");
        checks.push(path_exists(
            &format!("SSH authorized_keys {}", user.username),
            &ak,
        ));
    }

    Ok(checks)
}

/// Lo que dice si este servidor aloja contenedores. Un servidor ISPConfig con solo
/// el agente de nubit-control o el respaldo offsite no tiene Docker ni Caddy, y
/// revisarlos haría fallar el doctor todos los días. Si falta Docker pero hay
/// apps, bases, stacks o Caddyfile, sí es una falla.
struct ContainerHost {
    docker: bool,
    caddyfile: bool,
    apps: usize,
    db_servers: usize,
    stacks: usize,
}

impl ContainerHost {
    fn is_container_host(&self) -> bool {
        self.docker || self.caddyfile || self.apps + self.db_servers + self.stacks > 0
    }
}

/// OpenBao: solo si el servidor está conectado o la configuración lo usa. Falla
/// si algún secreto no se lee de OpenBao, aunque haya copia local: el doctor
/// diario lo manda a SigNoz antes de que la copia envejezca.
fn openbao_check(cfg: &Config) -> Option<Check> {
    let refs: Vec<String> = cfg
        .offsite
        .iter()
        .flat_map(|o| o.secret_fields())
        .map(|(_, v)| v.clone())
        .filter(|v| crate::secrets::is_ref(v))
        .collect();
    if cfg.openbao.is_none() && refs.is_empty() {
        return None;
    }
    let name = "OpenBao";
    let mut resolver = match crate::secrets::Resolver::for_config(cfg) {
        Ok(r) => r,
        Err(e) => return Some(Check::fail(name, format!("{e:#}"))),
    };
    for value in &refs {
        if let Err(e) = resolver.resolve(value) {
            return Some(Check::fail(name, format!("{e:#}")));
        }
    }
    if let Some(warning) = resolver.warnings.first() {
        return Some(Check::fail(name, warning.clone()));
    }
    let addr = cfg.openbao.as_ref().map(|b| b.addr.as_str()).unwrap_or("-");
    Some(Check::ok(
        name,
        format!("{} secretos leídos de {addr}", refs.len()),
    ))
}

/// Respaldo fuera del servidor: solo si hay un repositorio inicializado. Falla
/// si el timer está apagado o si pasó más de una noche sin un respaldo correcto;
/// el doctor diario lo manda a SigNoz.
fn offsite_check(cfg: &Config) -> Option<Check> {
    let off = cfg.offsite.as_ref().filter(|o| !o.password.is_empty())?;
    let name = "Respaldo offsite";
    let timer = crate::schedule::job_status(&crate::schedule::OFFSITE_BACKUP)
        .map(|s| s.enabled)
        .unwrap_or(false);
    let health = crate::offsite::LastRun::load(&cfg.data_dir).health(Utc::now());
    let detail = format!("{} ({})", health.describe(), off.location());
    Some(if !timer {
        Check::fail(
            name,
            format!("respaldo automático inactivo: hostingctl backup auto enable; {detail}"),
        )
    } else if matches!(health, crate::offsite::Health::Stale { .. }) {
        Check::fail(name, detail)
    } else {
        Check::ok(name, detail)
    })
}

// ── El servidor: respaldos, disco, memoria y contenedores ──────────────────

/// Horas sin respaldo de una base a partir de las cuales cuenta como falla.
const BACKUP_MAX_HOURS: i64 = 26;
const DISK_MAX_PERCENT: u64 = 85;
const MEMORY_MIN_AVAILABLE_PERCENT: u64 = 10;

/// Bases registradas como servicio: el respaldo programado está activo y cada
/// una tiene un respaldo de la última noche.
fn service_backup_check(store: &Store) -> Result<Option<Check>> {
    let mut total = 0;
    let mut stale = Vec::new();
    for app in store.list_apps()? {
        for service in store.app_services(&app.id)? {
            total += 1;
            if is_stale(service.last_backup_at.as_deref(), Utc::now()) {
                stale.push(format!(
                    "{}/{} ({})",
                    app.client_slug,
                    app.slug,
                    service.last_backup_at.as_deref().unwrap_or("nunca")
                ));
            }
        }
    }
    if total == 0 {
        return Ok(None);
    }
    let name = "Respaldo de bases";
    let scheduled =
        crate::schedule::job_status(&crate::schedule::SERVICE_BACKUP).is_ok_and(|s| s.enabled);
    Ok(Some(if !scheduled {
        Check::fail(
            name,
            "sin programar: hostingctl app service auto-backup enable",
        )
    } else if !stale.is_empty() {
        Check::fail(
            name,
            format!("sin respaldo en {BACKUP_MAX_HOURS} h: {}", stale.join(", ")),
        )
    } else {
        Check::ok(name, format!("{total} al día"))
    }))
}

fn is_stale(last: Option<&str>, now: chrono::DateTime<Utc>) -> bool {
    last.and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_none_or(|at| now.signed_duration_since(at).num_hours() >= BACKUP_MAX_HOURS)
}

fn disk_checks(paths: &[&Path]) -> Vec<Check> {
    let mut seen = BTreeSet::new();
    paths
        .iter()
        .filter(|p| p.exists())
        .filter_map(|p| {
            let out = Command::new("df").arg("-Pk").arg(p).output().ok()?;
            let (percent, mount) = parse_df(&String::from_utf8_lossy(&out.stdout))?;
            seen.insert(mount.clone()).then(|| {
                let name = format!("Disco {mount}");
                let detail = format!("{percent}% usado");
                if percent >= DISK_MAX_PERCENT {
                    Check::fail(name, detail)
                } else {
                    Check::ok(name, detail)
                }
            })
        })
        .collect()
}

/// `df -Pk ruta` → (porcentaje usado, punto de montaje).
fn parse_df(output: &str) -> Option<(u64, String)> {
    let mut fields = output.lines().nth(1)?.split_whitespace();
    let percent = fields.nth(4)?.strip_suffix('%')?.parse().ok()?;
    Some((percent, fields.collect::<Vec<_>>().join(" ")))
}

/// Solo en Linux: en otros sistemas no hay `/proc/meminfo`.
fn memory_check() -> Option<Check> {
    let (available, total) = parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
    let percent = available * 100 / total;
    let name = "Memoria del servidor";
    let detail = format!(
        "{percent}% disponible ({} de {} MB)",
        available / 1024,
        total / 1024
    );
    Some(if percent < MEMORY_MIN_AVAILABLE_PERCENT {
        Check::fail(name, detail)
    } else {
        Check::ok(name, detail)
    })
}

/// (`MemAvailable`, `MemTotal`) en kB.
fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
    };
    Some((value("MemAvailable:")?, value("MemTotal:")?)).filter(|(_, total)| *total > 0)
}

/// Contenedores que no paran de reiniciarse o que su healthcheck da por malos.
/// El contador de reinicios no sirve: los workers salen y vuelven a propósito.
fn containers_check() -> Check {
    let name = "Contenedores sanos";
    let mut bad = BTreeSet::new();
    // El color que un deploy azul/verde dejó detenido conserva su "unhealthy":
    // solo cuenta el de un contenedor que corre.
    let queries: [&[&str]; 2] = [
        &["status=restarting"],
        &["health=unhealthy", "status=running"],
    ];
    for filters in queries {
        let mut command = Command::new("docker");
        command.args(["ps", "-a", "--format", "{{.Names}}"]);
        for filter in filters {
            command.args(["--filter", filter]);
        }
        let out = command.output();
        match out {
            Ok(o) if o.status.success() => bad.extend(
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(str::to_string),
            ),
            _ => return Check::fail(name, "no se pudo preguntar a Docker"),
        }
    }
    if bad.is_empty() {
        Check::ok(name, "ninguno reiniciándose ni con healthcheck fallido")
    } else {
        Check::fail(name, bad.into_iter().collect::<Vec<_>>().join(", "))
    }
}

// ── Sitios: DNS y certificados ─────────────────────────────────────────────

/// Días de validez por debajo de los cuales un certificado cuenta como falla.
/// Caddy renueva a los 30 días del vencimiento: con menos de 14 la renovación
/// lleva semanas fallando.
const CERT_MIN_DAYS: i64 = 14;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Etiqueta con la que se prueba un dominio comodín (`*.efact.app`).
const WILDCARD_PROBE_LABEL: &str = "hostingctl-check";

/// Comprueba cada dominio de las apps y sus alias: que su DNS apunte a este
/// servidor y que el certificado que sirve Caddy aquí (127.0.0.1:443, con el
/// dominio como SNI) sea válido y no esté por vencer. Usa la red y `openssl`,
/// por eso la TUI no lo corre al abrir.
pub fn sites(store: &Store) -> Result<Vec<Check>> {
    let mut addresses: Vec<String> = store.list_apps()?.into_iter().map(|a| a.domain).collect();
    addresses.extend(store.list_domain_aliases()?.into_iter().map(|a| a.domain));
    let sites: BTreeSet<Site> = addresses.iter().filter_map(|a| Site::parse(a)).collect();
    let local = local_ips();
    let mut checks = Vec::new();
    for site in &sites {
        checks.push(dns_check(site, local.as_ref()));
        if site.tls {
            checks.push(cert_check(site));
        }
    }
    Ok(checks)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Site {
    /// Lo que se muestra: el host tal como está en la app (`*.efact.app`).
    label: String,
    /// Nombre que se resuelve y se manda como SNI.
    probe: String,
    port: u16,
    tls: bool,
}

impl Site {
    /// `[http(s)://]host[:puerto][/ruta]` → host y puerto. `http://` no lleva TLS.
    fn parse(address: &str) -> Option<Self> {
        let address = address.trim();
        let (tls, rest) = if let Some(rest) = address.strip_prefix("http://") {
            (false, rest)
        } else {
            (true, address.strip_prefix("https://").unwrap_or(address))
        };
        let authority = rest.split('/').next()?;
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (authority, if tls { 443 } else { 80 }),
        };
        if host.is_empty() {
            return None;
        }
        let host = host.to_ascii_lowercase();
        let probe = match host.strip_prefix("*.") {
            Some(base) => format!("{WILDCARD_PROBE_LABEL}.{base}"),
            None => host.clone(),
        };
        Some(Self {
            label: host,
            probe,
            port,
            tls,
        })
    }
}

fn dns_check(site: &Site, local: Option<&BTreeSet<IpAddr>>) -> Check {
    let name = format!("DNS {}", site.label);
    let resolved: BTreeSet<IpAddr> = match (site.probe.as_str(), site.port).to_socket_addrs() {
        Ok(addrs) => addrs.map(|a| a.ip()).collect(),
        Err(err) => return Check::fail(name, format!("no resuelve: {err}")),
    };
    let list = |ips: &BTreeSet<IpAddr>| {
        ips.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    match local {
        Some(local) => {
            let foreign: BTreeSet<IpAddr> = resolved.difference(local).copied().collect();
            if foreign.is_empty() {
                Check::ok(name, list(&resolved))
            } else {
                Check::fail(
                    name,
                    format!(
                        "apunta a {} que no es de este servidor (¿DNS viejo o un proxy/CDN delante?)",
                        list(&foreign)
                    ),
                )
            }
        }
        None => Check::ok(
            name,
            format!("{} (sin IPs locales para comparar)", list(&resolved)),
        ),
    }
}

/// IPs de este servidor (`hostname -I`, Linux). `None` si no se pueden saber.
fn local_ips() -> Option<BTreeSet<IpAddr>> {
    let output = Command::new("hostname").arg("-I").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let ips: BTreeSet<IpAddr> = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|ip| ip.parse().ok())
        .collect();
    (!ips.is_empty()).then_some(ips)
}

fn cert_check(site: &Site) -> Check {
    let name = format!("TLS {}", site.label);
    match probe_cert(site) {
        Ok(cert) => cert_verdict(name, &cert, Utc::now().naive_utc()),
        Err(err) => Check::fail(name, format!("{err:#}")),
    }
}

struct CertInfo {
    not_after: NaiveDateTime,
    /// `Verify return code` de openssl: 0 es una cadena válida para el host.
    verify_code: i64,
    verify_message: String,
}

fn cert_verdict(name: String, cert: &CertInfo, now: NaiveDateTime) -> Check {
    let days = (cert.not_after - now).num_days();
    let expiry = format!("vence {} ({days} días)", cert.not_after.format("%Y-%m-%d"));
    if cert.verify_code != 0 {
        Check::fail(
            name,
            format!("certificado inválido: {}; {expiry}", cert.verify_message),
        )
    } else if days < CERT_MIN_DAYS {
        Check::fail(
            name,
            format!("{expiry}; Caddy no lo está renovando, revisa sus logs"),
        )
    } else {
        Check::ok(name, expiry)
    }
}

fn probe_cert(site: &Site) -> Result<CertInfo> {
    let connect = format!("127.0.0.1:{}", site.port);
    let handshake = run_with_timeout(
        Command::new("openssl").args([
            "s_client",
            "-connect",
            &connect,
            "-servername",
            &site.probe,
            "-verify_hostname",
            &site.probe,
        ]),
        b"",
    )?;
    let (verify_code, verify_message) = parse_verify(&handshake)
        .ok_or_else(|| eyre!("sin respuesta TLS en {connect} para {}", site.probe))?;
    let pem_start = handshake
        .find("-----BEGIN CERTIFICATE-----")
        .ok_or_else(|| eyre!("{connect} no devolvió certificado para {}", site.probe))?;
    let dates = run_with_timeout(
        Command::new("openssl").args(["x509", "-noout", "-enddate"]),
        &handshake.as_bytes()[pem_start..],
    )?;
    let not_after = parse_not_after(&dates)
        .ok_or_else(|| eyre!("fecha de vencimiento ilegible: {}", dates.trim()))?;
    Ok(CertInfo {
        not_after,
        verify_code,
        verify_message,
    })
}

/// `Verify return code: 10 (certificate has expired)` → (10, "certificate has expired").
fn parse_verify(output: &str) -> Option<(i64, String)> {
    let line = output
        .lines()
        .find_map(|l| l.trim().strip_prefix("Verify return code:"))?;
    let (code, message) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
    let message = message.trim().trim_start_matches('(').trim_end_matches(')');
    Some((code.parse().ok()?, message.to_string()))
}

/// `notAfter=Mar  5 03:38:12 2027 GMT`
fn parse_not_after(output: &str) -> Option<NaiveDateTime> {
    let raw = output
        .lines()
        .find_map(|l| l.trim().strip_prefix("notAfter="))?;
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    NaiveDateTime::parse_from_str(&compact, "%b %d %H:%M:%S %Y GMT").ok()
}

/// stdout de un comando, con `input` por stdin y un tope de tiempo (un
/// `s_client` contra un puerto que no contesta se quedaría colgado).
fn run_with_timeout(cmd: &mut Command, input: &[u8]) -> Result<String> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| eyre!("no se pudo ejecutar openssl: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    let mut stdout = child.stdout.take().expect("stdout piped");
    let reader = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout.read_to_string(&mut buf);
        buf
    });
    let started = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if started.elapsed() > PROBE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(eyre!(
                "openssl no respondió en {}s",
                PROBE_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    reader
        .join()
        .map_err(|_| eyre!("no se pudo leer la salida de openssl"))
}

/// Cuánto se espera antes de repetir un doctor con fallas, y cuántas veces.
const RETRY_EVERY: Duration = Duration::from_secs(60);
const RETRIES: u32 = 3;

/// Repite `run` mientras algo falle: recién arrancado el servidor, o en medio de
/// un deploy, las bases tardan en contestar y no es una falla que avisar.
pub fn until_settled(mut run: impl FnMut() -> Result<Vec<Check>>) -> Result<Vec<Check>> {
    settle(&mut run, || std::thread::sleep(RETRY_EVERY))
}

fn settle(run: &mut dyn FnMut() -> Result<Vec<Check>>, wait: impl Fn()) -> Result<Vec<Check>> {
    let mut checks = run()?;
    for _ in 0..RETRIES {
        if checks.iter().all(|c| c.ok) {
            break;
        }
        wait();
        checks = run()?;
    }
    Ok(checks)
}

/// Resumen del doctor para SigNoz. Con fallas es un error y nombra cada una,
/// para que la alerta diga qué revisar sin entrar al servidor.
pub fn report_event(checks: &[Check]) -> crate::events::Event {
    use crate::events::{Event, Priority, short};
    let failed: Vec<&Check> = checks.iter().filter(|c| !c.ok).collect();
    let (priority, message) = if failed.is_empty() {
        (
            Priority::Info,
            format!("hostingctl doctor ok: {} checks", checks.len()),
        )
    } else {
        let list = failed
            .iter()
            .map(|c| format!("{} ({})", c.name, short(&c.detail)))
            .collect::<Vec<_>>()
            .join("; ");
        (
            Priority::Error,
            format!(
                "hostingctl doctor FAILED {} of {}: {list}",
                failed.len(),
                checks.len()
            ),
        )
    };
    Event::new("doctor", priority, message)
        .field("CHECKS", checks.len().to_string())
        .field("FAILED", failed.len().to_string())
}

pub fn print(checks: &[Check]) {
    for check in checks {
        let marker = if check.ok { "✓" } else { "✗" };
        println!("{} {} — {}", marker, check.name, check.detail);
    }

    let failed = checks.iter().filter(|check| !check.ok).count();
    println!("\n{} checks, {} failed", checks.len(), failed);
}

fn command_exists(command: &str) -> Check {
    match Command::new("sh")
        .arg("-lc")
        .arg(format!("command -v {command}"))
        .output()
    {
        Ok(output) if output.status.success() => Check::ok(command, "disponible"),
        _ => Check::fail(command, "no encontrado en PATH"),
    }
}

fn container_exists(container: &str) -> Check {
    match Command::new("docker")
        .arg("inspect")
        .arg(container)
        .output()
    {
        Ok(output) if output.status.success() => {
            Check::ok(format!("container {container}"), "existe")
        }
        Ok(output) => Check::fail(
            format!("container {container}"),
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ),
        Err(err) => Check::fail(format!("container {container}"), err.to_string()),
    }
}

fn path_exists(name: &str, path: &Path) -> Check {
    if path.exists() {
        Check::ok(name, path.display().to_string())
    } else {
        Check::fail(name, format!("no existe: {}", path.display()))
    }
}

fn mssql_sqlcmd_check(cfg: &Config, container: &str) -> Check {
    let path = &cfg.mssql_sqlcmd_path;
    match Command::new("docker")
        .args(["exec", container, "test", "-x", path])
        .output()
    {
        Ok(output) if output.status.success() => {
            Check::ok(format!("sqlcmd {container}"), path.clone())
        }
        _ => {
            // Try go-sqlcmd fallback
            match Command::new("docker")
                .args(["exec", container, "which", "sqlcmd"])
                .output()
            {
                Ok(output) if output.status.success() => {
                    let found = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    Check::ok(
                        format!("sqlcmd {container}"),
                        format!("{found} (go-sqlcmd; actualiza mssql_sqlcmd_path en config.toml)"),
                    )
                }
                _ => Check::fail(
                    format!("sqlcmd {container}"),
                    format!("no encontrado en {path}; verifica mssql_sqlcmd_path en config.toml"),
                ),
            }
        }
    }
}

fn system_user_exists(username: &str) -> Check {
    let ok = Command::new("id")
        .arg(username)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if ok {
        Check::ok(format!("SSH system user {username}"), "existe")
    } else {
        Check::fail(
            format!("SSH system user {username}"),
            "no encontrado en el sistema (useradd no se ejecutó o fue eliminado manualmente)",
        )
    }
}

fn caddy_import_check(cfg: &Config) -> Check {
    let import_name = cfg
        .caddy_managed_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("hostingctl.caddy");
    let import_line = format!("import {import_name}");

    match std::fs::read_to_string(&cfg.caddyfile_path) {
        Ok(raw) if raw.lines().any(|line| line.trim() == import_line) => {
            Check::ok("Caddy import", import_line)
        }
        Ok(_) => Check::fail("Caddy import", format!("falta `{import_line}`")),
        Err(err) => Check::fail("Caddy import", err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_and_memory_are_read() {
        let df =
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/sda1 100 91 9 91% /\n";
        assert_eq!(parse_df(df), Some((91, "/".to_string())));
        let mem = "MemTotal:  8000 kB\nMemFree: 10 kB\nMemAvailable:    2000 kB\n";
        assert_eq!(parse_meminfo(mem), Some((2000, 8000)));
    }

    #[test]
    fn a_backup_is_stale_after_a_missed_night() {
        let now = Utc::now();
        let at = |hours| (now - chrono::Duration::hours(hours)).to_rfc3339();
        assert!(!is_stale(Some(&at(25)), now));
        assert!(is_stale(Some(&at(27)), now));
        assert!(is_stale(None, now));
    }

    #[test]
    fn a_failure_is_reported_only_if_it_stays() {
        let mut runs = 0;
        let checks = settle(
            &mut || {
                runs += 1;
                Ok(vec![if runs < 2 {
                    Check::fail("db", "arrancando")
                } else {
                    Check::ok("db", "ok")
                }])
            },
            || {},
        )
        .unwrap();
        assert!(checks[0].ok);
        assert_eq!(runs, 2);

        let mut runs = 0;
        let checks = settle(
            &mut || {
                runs += 1;
                Ok(vec![Check::fail("db", "caída")])
            },
            || {},
        )
        .unwrap();
        assert!(!checks[0].ok);
        assert_eq!(runs, 1 + RETRIES);
    }

    #[test]
    fn docker_and_caddy_are_only_checked_on_container_hosts() {
        let bare = ContainerHost {
            docker: false,
            caddyfile: false,
            apps: 0,
            db_servers: 0,
            stacks: 0,
        };
        assert!(!bare.is_container_host());
        assert!(
            ContainerHost {
                docker: true,
                ..bare
            }
            .is_container_host()
        );
        assert!(
            ContainerHost {
                caddyfile: true,
                ..bare
            }
            .is_container_host()
        );
        assert!(ContainerHost { apps: 1, ..bare }.is_container_host());
        assert!(ContainerHost { stacks: 2, ..bare }.is_container_host());
    }

    #[test]
    fn the_report_names_every_failed_check() {
        let checks = vec![
            Check::ok("docker", "disponible"),
            Check::fail("TLS a.com", "vence 2027-01-01 (5 días)\nmás"),
            Check::fail("DNS b.com", "no resuelve"),
        ];
        let event = report_event(&checks);
        assert_eq!(event.priority, crate::events::Priority::Error);
        assert_eq!(
            event.message,
            "hostingctl doctor FAILED 2 of 3: TLS a.com (vence 2027-01-01 (5 días)); DNS b.com (no resuelve)"
        );
        assert!(event.journal_entry().contains("HOSTINGCTL_FAILED=2\n"));
        let ok = report_event(&checks[..1]);
        assert_eq!(ok.priority, crate::events::Priority::Info);
        assert_eq!(ok.message, "hostingctl doctor ok: 1 checks");
    }

    #[test]
    fn sites_come_from_app_addresses() {
        let site = Site::parse("nubit.io/vinka").unwrap();
        assert_eq!(
            (site.probe.as_str(), site.port, site.tls),
            ("nubit.io", 443, true)
        );
        let site = Site::parse("*.efact.app/").unwrap();
        assert_eq!(site.label, "*.efact.app");
        assert_eq!(site.probe, "hostingctl-check.efact.app");
        let site = Site::parse("http://intra.example.com:8080/x").unwrap();
        assert_eq!(
            (site.probe.as_str(), site.port, site.tls),
            ("intra.example.com", 8080, false)
        );
        let site = Site::parse("https://Api.Example.com").unwrap();
        assert_eq!(site.probe, "api.example.com");
        assert!(Site::parse("").is_none());
    }

    #[test]
    fn openssl_output_is_parsed() {
        assert_eq!(
            parse_not_after("notAfter=Mar  5 03:38:12 2027 GMT\n"),
            NaiveDateTime::parse_from_str("2027-03-05 03:38:12", "%Y-%m-%d %H:%M:%S").ok()
        );
        assert_eq!(
            parse_not_after("notAfter=Dec 14 23:00:00 2026 GMT"),
            NaiveDateTime::parse_from_str("2026-12-14 23:00:00", "%Y-%m-%d %H:%M:%S").ok()
        );
        let out = "CONNECTED\n---\nVerify return code: 10 (certificate has expired)\n";
        assert_eq!(
            parse_verify(out),
            Some((10, "certificate has expired".into()))
        );
        assert_eq!(
            parse_verify("    Verify return code: 0 (ok)"),
            Some((0, "ok".into()))
        );
        assert_eq!(parse_verify("no tls"), None);
    }

    #[test]
    fn certificates_close_to_expiry_or_invalid_fail() {
        let now =
            NaiveDateTime::parse_from_str("2026-12-14 00:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        let cert = |days: i64, code: i64| CertInfo {
            not_after: now + chrono::Duration::days(days),
            verify_code: code,
            verify_message: "hostname mismatch".into(),
        };
        assert!(cert_verdict("x".into(), &cert(60, 0), now).ok);
        let soon = cert_verdict("x".into(), &cert(5, 0), now);
        assert!(!soon.ok);
        assert!(soon.detail.contains("5 días"));
        let bad = cert_verdict("x".into(), &cert(60, 62), now);
        assert!(!bad.ok);
        assert!(bad.detail.contains("hostname mismatch"));
    }
}
