//! Servicios de datos de una app (por ahora Postgres): crearlos o registrar
//! los que ya existen, respaldarlos todos sin escribir un script por cliente y
//! entregar un respaldo al dueño desde el portal.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Duration as Age, Utc};
use color_eyre::eyre::{Context, Result, bail, eyre};
use flate2::{Compression, write::GzEncoder};
use rand::distr::{Alphanumeric, SampleString};
use serde::{Deserialize, Serialize};

use crate::{
    config::Config,
    envfile, presign, schedule,
    store::{App, AppService, Store},
    tenant,
};

pub const POSTGRES: &str = "postgres";
/// Donde escribe el respaldo programado, una carpeta por día.
pub const BACKUP_ROOT: &str = "/var/backups/hostingctl";
/// Antes de que corran las copias fuera del servidor, que suelen ir a las 03:00.
pub const BACKUP_SCHEDULE: &str = "*-*-* 02:30:00";
pub const KEEP_DAYS: u32 = 14;
const IMAGE: &str = "postgres:17-alpine";
const MEMORY: &str = "512m";
const TRAILER: &str = "PostgreSQL database dump complete";
/// Lo que dura el enlace de descarga.
const LINK_SECONDS: u32 = 900;

/// Crea un Postgres propio para la app y le pasa la conexión en `env_key`.
pub fn create_postgres(cfg: &Config, store: &Store, app: &App, env_key: &str) -> Result<String> {
    envfile::validate_key(env_key)?;
    if !tenant::is_tenant(store, app)? {
        bail!("solo para clientes externos (hostingctl client tenant)");
    }
    if store.app_service(&app.id, POSTGRES)?.is_some() {
        bail!("la app ya tiene un postgres");
    }
    let app_env = crate::deploy::app_env_file(cfg, app);
    let mut vars = envfile::load(&app_env)?;
    if vars.get(env_key).is_some() {
        bail!("la app ya define {env_key}; usa --env con otro nombre");
    }
    let name = format!("{}_{}_postgres", app.client_slug, app.slug);
    let volume = format!("{name}_data");
    // Un volumen que ya existe tiene datos y otra contraseña.
    if docker(&["volume", "inspect", &volume]).is_ok() {
        bail!("el volumen {volume} ya existe; revísalo antes de crear el servicio");
    }
    tenant::ensure_network(cfg, app)?;
    let password = Alphanumeric.sample_string(&mut rand::rng(), 32);
    let own_env = app_env.with_file_name(format!("{}.{POSTGRES}.env", app.slug));
    let mut service_env = envfile::EnvFile::default();
    service_env.set("POSTGRES_USER", "app")?;
    service_env.set("POSTGRES_PASSWORD", &password)?;
    service_env.set("POSTGRES_DB", "app")?;
    envfile::save(&own_env, &service_env)?;

    docker(&[
        "run",
        "-d",
        "--name",
        &name,
        "--restart",
        "unless-stopped",
        "--network",
        &tenant::network(app),
        "--memory",
        MEMORY,
        "--security-opt",
        "no-new-privileges",
        "--cap-drop",
        "NET_RAW",
        "--log-opt",
        "max-size=10m",
        "--log-opt",
        "max-file=3",
        "--env-file",
        &own_env.display().to_string(),
        "-v",
        &format!("{volume}:/var/lib/postgresql/data"),
        IMAGE,
    ])
    .wrap_err("no se pudo crear el contenedor de postgres")?;
    wait_ready(&name)?;

    vars.set(
        env_key,
        &format!("postgresql://app:{password}@{name}:5432/app"),
    )?;
    envfile::save(&app_env, &vars)?;
    store.put_app_service(&app.id, POSTGRES, &name, Some(env_key))?;
    Ok(name)
}

/// Registra un Postgres que ya corre (p. ej. del stack de la app): no se toca.
pub fn adopt_postgres(store: &Store, app: &App, container: &str) -> Result<()> {
    docker(&[
        "exec",
        container,
        "sh",
        "-c",
        "command -v pg_dump && test -n \"$POSTGRES_USER\"",
    ])
    .wrap_err_with(|| format!("{container} no es un postgres en marcha"))?;
    store.put_app_service(&app.id, POSTGRES, container, None)
}

fn wait_ready(name: &str) -> Result<()> {
    let started = Instant::now();
    // Por TCP: el servidor temporal de la inicialización solo oye en el socket.
    while docker(&[
        "exec",
        name,
        "pg_isready",
        "-q",
        "-h",
        "127.0.0.1",
        "-U",
        "app",
    ])
    .is_err()
    {
        if started.elapsed() > Duration::from_secs(90) {
            bail!("postgres no respondió a tiempo (docker logs {name})");
        }
        thread::sleep(Duration::from_secs(2));
    }
    Ok(())
}

fn docker(args: &[&str]) -> Result<String> {
    let out = Command::new("docker").args(args).output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Volcado comprimido y completo en `path`, o nada. Devuelve su tamaño.
pub fn dump(service: &AppService, path: &Path) -> Result<u64> {
    if service.kind != POSTGRES {
        bail!("no sé respaldar `{}`", service.kind);
    }
    let tmp = path.with_extension("tmp");
    let result = write_dump(&service.container, &tmp);
    if result.is_ok() {
        fs::rename(&tmp, path)?;
    } else {
        let _ = fs::remove_file(&tmp);
    }
    result
        .map(|()| fs::metadata(path).map(|m| m.len()))?
        .map_err(Into::into)
}

fn write_dump(container: &str, path: &Path) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = GzEncoder::new(options.open(path)?, Compression::default());
    let mut child = Command::new("docker")
        .args([
            "exec",
            container,
            "sh",
            "-c",
            "exec pg_dump -U \"$POSTGRES_USER\" -d \"${POSTGRES_DB:-$POSTGRES_USER}\" --no-owner --clean --if-exists",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .wrap_err("docker exec")?;
    let mut stdout = child.stdout.take().ok_or_else(|| eyre!("sin salida"))?;
    let mut buffer = [0u8; 64 * 1024];
    let mut tail = Vec::new();
    loop {
        let read = stdout.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        out.write_all(&buffer[..read])?;
        tail.extend_from_slice(&buffer[..read]);
        tail.drain(..tail.len().saturating_sub(256));
    }
    out.finish()?.sync_all()?;
    if !child.wait()?.success() || !String::from_utf8_lossy(&tail).contains(TRAILER) {
        bail!("pg_dump de {container} quedó incompleto");
    }
    Ok(())
}

/// Respalda todos los servicios registrados en `dir`; falla si alguno falla,
/// después de intentar los demás.
pub fn backup_all(store: &Store, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut failed = Vec::new();
    for app in store.list_apps()? {
        for service in store.app_services(&app.id)? {
            let name = format!("{}_{}.{}.sql.gz", app.client_slug, app.slug, service.kind);
            let path = dir.join(&name);
            match dump(&service, &path) {
                Ok(bytes) => {
                    store.put_app_backup(&app.id, &service.kind, &path.canonicalize()?, bytes)?;
                    store.set_app_service_backup(&app.id, &service.kind, bytes)?;
                    println!("ok {name} {bytes} bytes");
                }
                Err(err) => {
                    eprintln!("ERROR {name}: {err:#}");
                    failed.push(name);
                }
            }
        }
    }
    if !failed.is_empty() {
        bail!("respaldo incompleto: {}", failed.join(", "));
    }
    Ok(())
}

/// Deja programado el respaldo de cada noche. `binary` es la ruta de hostingctl.
pub fn schedule_backups(binary: &str, root: &Path, schedule: &str, keep_days: u32) -> Result<()> {
    let root = root
        .to_str()
        .filter(|r| r.starts_with('/') && !r.chars().any(|c| c.is_whitespace() || c == '%'))
        .ok_or_else(|| eyre!("la carpeta debe ser una ruta absoluta sin espacios ni %"))?;
    if binary.chars().any(char::is_whitespace) {
        bail!("la ruta del binario no puede tener espacios: {binary}");
    }
    schedule::install_job(
        &schedule::SERVICE_BACKUP,
        schedule,
        &format!("{binary} app service backup --root {root} --keep-days {keep_days}"),
    )
}

/// Respalda en la carpeta de hoy bajo `root` y borra los respaldos propios que
/// pasaron de `keep_days`. La carpeta puede ser compartida: solo borra archivos
/// que hostingctl anotó.
pub fn backup_daily(store: &Store, root: &Path, keep_days: u32) -> Result<()> {
    let dir = root.join(Utc::now().format("%Y%m%d").to_string());
    if !dir.exists() {
        envfile::create_private_dir(&dir)?;
    }
    let result = backup_all(store, &dir);
    // Sin un respaldo nuevo no se borra ninguno viejo.
    if result.is_ok() {
        prune_backups(store, root, keep_days, Utc::now())?;
    }
    result
}

fn prune_backups(store: &Store, root: &Path, keep_days: u32, now: DateTime<Utc>) -> Result<()> {
    let root = root.canonicalize()?;
    let oldest = now - Age::days(i64::from(keep_days.max(1)));
    for app in store.list_apps()? {
        for service in store.app_services(&app.id)? {
            for (at, path, _) in store.app_backups(&app.id, &service.kind)? {
                let expired = DateTime::parse_from_rfc3339(&at).is_ok_and(|at| at < oldest);
                if !expired || !path.starts_with(&root) {
                    continue;
                }
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).wrap_err_with(|| format!("borrando {path:?}")),
                }
                store.delete_app_backup(&app.id, &service.kind, &path)?;
                // Falla si quedan otros archivos: la carpeta se conserva.
                if let Some(dir) = path.parent().filter(|d| *d != root) {
                    let _ = fs::remove_dir(dir);
                }
            }
        }
    }
    Ok(())
}

/// Bucket de descargas. Sus claves solo alcanzan ese bucket, donde los objetos
/// vencen solos.
#[derive(Serialize, Deserialize)]
pub struct Downloads {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
}

fn downloads_path() -> Result<PathBuf> {
    Ok(Config::default_path()?.with_file_name("downloads.toml"))
}

pub fn save_downloads(downloads: &Downloads) -> Result<()> {
    // Sin TLS solo en la propia máquina (pruebas).
    if !downloads.endpoint.starts_with("https://")
        && !downloads.endpoint.starts_with("http://127.0.0.1:")
    {
        bail!("el endpoint debe empezar con https://");
    }
    envfile::replace_file(&downloads_path()?, &toml::to_string(downloads)?, 0o600)
}

pub fn downloads() -> Result<Option<Downloads>> {
    let path = downloads_path()?;
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(toml::from_str(&fs::read_to_string(path)?)?))
}

/// Respalda ahora, sube el archivo y devuelve un enlace de 15 minutos.
pub fn download_link(cfg: &Config, store: &Store, app: &App, kind: &str) -> Result<String> {
    let downloads = downloads()?.ok_or_else(|| eyre!("las descargas no están configuradas"))?;
    let service = store
        .app_service(&app.id, kind)?
        .ok_or_else(|| eyre!("la app no tiene ese servicio"))?;
    let now = Utc::now();
    let file = format!("{}-{kind}-{}.sql.gz", app.slug, now.format("%Y%m%d-%H%M%S"));
    let dir = cfg.data_dir.join("downloads");
    crate::envfile::create_private_dir(&dir)?;
    let path = dir.join(format!("{}-{file}", app.id));
    let result = (|| {
        let bytes = dump(&service, &path)?;
        let key = format!(
            "{}/{}/{}/{file}",
            app.client_slug,
            app.slug,
            Alphanumeric.sample_string(&mut rand::rng(), 24)
        );
        let bucket = presign::Bucket {
            endpoint: &downloads.endpoint,
            region: &downloads.region,
            bucket: &downloads.bucket,
            access_key: &downloads.access_key,
            secret_key: &downloads.secret_key,
        };
        ureq::put(&presign::url(
            &bucket,
            "PUT",
            &key,
            LINK_SECONDS,
            Utc::now(),
        ))
        .header("Content-Length", &bytes.to_string())
        .send(File::open(&path)?)
        // El error de ureq puede incluir la URL firmada: no se repite.
        .map_err(|_| eyre!("no se pudo subir el respaldo"))?;
        Ok(presign::url(&bucket, "GET", &key, LINK_SECONDS, Utc::now()))
    })();
    let _ = fs::remove_file(&path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruning_removes_only_expired_files_it_wrote_under_the_root() {
        let base = std::env::temp_dir().join(format!("hostingctl-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (root, elsewhere) = (base.join("daily"), base.join("manual"));
        fs::create_dir_all(root.join("20260101")).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let root = root.canonicalize().unwrap();
        let mine = root.join("20260101/a_b.postgres.sql.gz");
        let foreign = root.join("20260101/other.sql.gz");
        let outside = elsewhere.canonicalize().unwrap().join("a_b.sql.gz");
        for file in [&mine, &foreign, &outside] {
            fs::write(file, "x").unwrap();
        }

        let store = Store::open(&base.join("db.sqlite3")).unwrap();
        store.add_client("a", "A", None).unwrap();
        let app = store.add_app("a", "b", "b.example.com", "b:80").unwrap();
        store
            .put_app_service(&app.id, POSTGRES, "b-postgres", None)
            .unwrap();
        store.put_app_backup(&app.id, POSTGRES, &mine, 1).unwrap();
        store
            .put_app_backup(&app.id, POSTGRES, &outside, 1)
            .unwrap();

        prune_backups(&store, &root, 14, Utc::now()).unwrap();
        assert!(mine.exists(), "todavía no vence");

        prune_backups(&store, &root, 14, Utc::now() + Age::days(15)).unwrap();
        assert!(!mine.exists());
        assert!(foreign.exists() && outside.exists());
        let left = store.app_backups(&app.id, POSTGRES).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].1, outside);
        fs::remove_dir_all(&base).unwrap();
    }
}
