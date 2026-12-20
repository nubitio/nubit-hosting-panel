//! Respaldo de carpetas del servidor fuera de él, con rustic (repositorio en
//! formato restic: cifrado, deduplicado y comprimido). El almacenamiento es un
//! bucket S3 (Wasabi, SeaweedFS, MinIO, AWS...) o una carpeta local (un disco
//! montado o pruebas).
//!
//! La configuración vive en `config.toml` bajo `[offsite]`. La contraseña del
//! repositorio se genera al inicializarlo y se muestra una vez: sin ella no se
//! puede restaurar nada, así que tiene que guardarse también fuera del servidor.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};

use color_eyre::eyre::{Context, Result, bail, eyre};
use rustic_backend::BackendOptions;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, Excludes, KeepOptions, KeyOptions,
    LocalDestination, LsOptions, PathList, PruneOptions, Repository, RepositoryBackends,
    RepositoryOptions, RestoreOptions, SnapshotOptions, repofile::SnapshotFile,
};
use serde::{Deserialize, Serialize};

use crate::events;

/// Etiqueta de los snapshots que crea hostingctl: la retención solo poda estos.
pub const TAG: &str = "hostingctl";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StorageKind {
    #[default]
    S3,
    Local,
}

impl StorageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::S3 => "s3",
            Self::Local => "local",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "s3" => Ok(Self::S3),
            "local" => Ok(Self::Local),
            other => Err(eyre!(
                "tipo de almacenamiento desconocido: {other} (s3 o local)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OffsiteConfig {
    #[serde(default)]
    pub kind: StorageKind,
    /// URL del servicio S3, p. ej. https://s3.us-central-1.wasabisys.com
    #[serde(default)]
    pub endpoint: String,
    #[serde(default = "default_region")]
    pub region: String,
    #[serde(default)]
    pub bucket: String,
    /// Carpeta dentro del bucket, una por servidor (p. ej. el hostname).
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: String,
    /// Direcciones `endpoint/bucket` en vez de `bucket.endpoint`: lo que piden
    /// SeaweedFS y MinIO; Wasabi acepta las dos.
    #[serde(default = "default_true")]
    pub path_style: bool,
    /// Carpeta del repositorio cuando `kind = "local"`.
    #[serde(default)]
    pub local_path: String,
    /// Contraseña del repositorio (cifra los datos). Vacía hasta `backup init`.
    #[serde(default)]
    pub password: String,
    /// Carpetas a respaldar (absolutas).
    #[serde(default)]
    pub paths: Vec<String>,
    /// Patrones a excluir (globs de gitignore), p. ej. `xapian-indexes`.
    #[serde(default)]
    pub excludes: Vec<String>,
    #[serde(default = "default_keep_daily")]
    pub keep_daily: u32,
    #[serde(default = "default_keep_weekly")]
    pub keep_weekly: u32,
    #[serde(default = "default_keep_monthly")]
    pub keep_monthly: u32,
}

impl Default for OffsiteConfig {
    fn default() -> Self {
        Self {
            kind: StorageKind::S3,
            endpoint: String::new(),
            region: default_region(),
            bucket: String::new(),
            prefix: String::new(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            path_style: true,
            local_path: String::new(),
            password: String::new(),
            paths: Vec::new(),
            excludes: Vec::new(),
            keep_daily: default_keep_daily(),
            keep_weekly: default_keep_weekly(),
            keep_monthly: default_keep_monthly(),
        }
    }
}

fn default_region() -> String {
    "us-east-1".to_string()
}

fn default_true() -> bool {
    true
}

fn default_keep_daily() -> u32 {
    7
}

fn default_keep_weekly() -> u32 {
    4
}

fn default_keep_monthly() -> u32 {
    6
}

impl OffsiteConfig {
    /// Dónde queda el repositorio, sin secretos.
    pub fn location(&self) -> String {
        match self.kind {
            StorageKind::S3 => format!(
                "s3 {}/{}{}",
                self.endpoint.trim_end_matches('/'),
                self.bucket,
                if self.prefix.is_empty() {
                    String::new()
                } else {
                    format!("/{}", self.prefix.trim_matches('/'))
                }
            ),
            StorageKind::Local => format!("local {}", self.local_path),
        }
    }

    /// Qué falta para conectarse al almacenamiento.
    pub fn storage_problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        match self.kind {
            StorageKind::S3 => {
                for (value, name) in [
                    (&self.endpoint, "endpoint"),
                    (&self.bucket, "bucket"),
                    (&self.access_key_id, "access key"),
                    (&self.secret_access_key, "secret key"),
                ] {
                    if value.trim().is_empty() {
                        problems.push(format!("falta {name}"));
                    }
                }
                let scheme_ok =
                    self.endpoint.starts_with("https://") || self.endpoint.starts_with("http://");
                if !self.endpoint.is_empty() && !scheme_ok {
                    problems.push("el endpoint debe empezar con https:// o http://".to_string());
                }
            }
            StorageKind::Local => {
                if !Path::new(&self.local_path).is_absolute() {
                    problems.push("la carpeta local debe ser una ruta absoluta".to_string());
                }
            }
        }
        problems
    }

    /// Qué falta para respaldar.
    pub fn backup_problems(&self) -> Vec<String> {
        let mut problems = self.storage_problems();
        if self.password.is_empty() {
            problems
                .push("el repositorio no está inicializado (hostingctl backup init)".to_string());
        }
        if self.paths.is_empty() {
            problems.push("no hay carpetas para respaldar".to_string());
        }
        for path in &self.paths {
            if !Path::new(path).is_absolute() {
                problems.push(format!("{path}: debe ser una ruta absoluta"));
            }
        }
        if self.keep_daily + self.keep_weekly + self.keep_monthly == 0 {
            problems.push("la retención no guarda ningún snapshot".to_string());
        }
        problems
    }

    fn backend_options(&self) -> BackendOptions {
        match self.kind {
            StorageKind::S3 => {
                let mut options = BTreeMap::new();
                options.insert("endpoint".to_string(), self.endpoint.trim().to_string());
                options.insert("region".to_string(), self.region.trim().to_string());
                options.insert("bucket".to_string(), self.bucket.trim().to_string());
                options.insert(
                    "root".to_string(),
                    format!("/{}", self.prefix.trim().trim_matches('/')),
                );
                options.insert(
                    "access_key_id".to_string(),
                    self.access_key_id.trim().to_string(),
                );
                options.insert(
                    "secret_access_key".to_string(),
                    self.secret_access_key.trim().to_string(),
                );
                options.insert(
                    "enable_virtual_host_style".to_string(),
                    (!self.path_style).to_string(),
                );
                BackendOptions::default()
                    .repository("opendal:s3")
                    .options(options)
            }
            StorageKind::Local => BackendOptions::default().repository(self.local_path.trim()),
        }
    }

    fn backends(&self) -> Result<RepositoryBackends> {
        let problems = self.storage_problems();
        if !problems.is_empty() {
            bail!("almacenamiento incompleto: {}", problems.join(", "));
        }
        self.backend_options()
            .to_backends()
            .map_err(|e| eyre!("{e}"))
            .wrap_err("conectando con el almacenamiento")
    }

    fn keep_options(&self) -> KeepOptions {
        let mut keep = KeepOptions::default();
        let some = |n: u32| (n > 0).then_some(n as i32);
        keep.keep_daily = some(self.keep_daily);
        keep.keep_weekly = some(self.keep_weekly);
        keep.keep_monthly = some(self.keep_monthly);
        keep
    }

    /// Los excludes como los entiende rustic: un glob con `!` delante excluye.
    fn excludes(&self) -> Excludes {
        let mut excludes = Excludes::default();
        excludes.globs = self
            .excludes
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .map(|p| {
                let p = p.trim_start_matches('!');
                if p.contains('/') {
                    format!("!{p}")
                } else {
                    format!("!**/{p}")
                }
            })
            .collect();
        excludes
    }
}

/// Estado del repositorio al probar la conexión.
pub enum Probe {
    /// Conecta, pero no hay repositorio todavía.
    Empty,
    /// Hay repositorio y la contraseña lo abre.
    Ready { snapshots: usize },
    /// Hay repositorio pero no tenemos contraseña.
    NeedsPassword,
}

/// Prueba la conexión y si el repositorio existe y abre.
pub fn probe(cfg: &OffsiteConfig) -> Result<Probe> {
    let backends = cfg.backends()?;
    let repo =
        Repository::new(&RepositoryOptions::default(), &backends).map_err(|e| eyre!("{e}"))?;
    let exists = repo
        .config_id()
        .map_err(|e| eyre!("{e}"))
        .wrap_err("leyendo el bucket (¿credenciales, bucket o endpoint?)")?
        .is_some();
    if !exists {
        return Ok(Probe::Empty);
    }
    if cfg.password.is_empty() {
        return Ok(Probe::NeedsPassword);
    }
    let repo = repo
        .open(&Credentials::Password(cfg.password.clone()))
        .map_err(|e| eyre!("{e}"))
        .wrap_err("abriendo el repositorio (¿contraseña?)")?;
    let snapshots = repo.get_all_snapshots().map_err(|e| eyre!("{e}"))?.len();
    Ok(Probe::Ready { snapshots })
}

/// Crea el repositorio con `password`. Falla si ya existe uno.
pub fn init(cfg: &OffsiteConfig, password: &str) -> Result<()> {
    let backends = cfg.backends()?;
    let repo =
        Repository::new(&RepositoryOptions::default(), &backends).map_err(|e| eyre!("{e}"))?;
    if repo.config_id().map_err(|e| eyre!("{e}"))?.is_some() {
        bail!(
            "ya hay un repositorio en {}: usa `hostingctl backup init --password-stdin` con su contraseña",
            cfg.location()
        );
    }
    repo.init(
        &Credentials::Password(password.to_string()),
        &KeyOptions::default(),
        &ConfigOptions::default(),
    )
    .map_err(|e| eyre!("{e}"))
    .wrap_err("inicializando el repositorio")?;
    Ok(())
}

/// Comprueba que `password` abre el repositorio existente.
pub fn verify_password(cfg: &OffsiteConfig, password: &str) -> Result<()> {
    let backends = cfg.backends()?;
    Repository::new(&RepositoryOptions::default(), &backends)
        .map_err(|e| eyre!("{e}"))?
        .open(&Credentials::Password(password.to_string()))
        .map_err(|e| eyre!("{e}"))
        .wrap_err("la contraseña no abre el repositorio")?;
    Ok(())
}

fn open(cfg: &OffsiteConfig) -> Result<Repository<rustic_core::OpenStatus>> {
    if cfg.password.is_empty() {
        bail!("el repositorio no está inicializado: hostingctl backup init");
    }
    let backends = cfg.backends()?;
    Repository::new(&RepositoryOptions::default(), &backends)
        .map_err(|e| eyre!("{e}"))?
        .open(&Credentials::Password(cfg.password.clone()))
        .map_err(|e| eyre!("{e}"))
        .wrap_err("abriendo el repositorio")
}

pub struct RunReport {
    pub snapshot: String,
    pub files: u64,
    pub bytes: u64,
    pub added: u64,
    pub forgotten: usize,
    pub seconds: u64,
}

/// Respalda las carpetas configuradas y aplica la retención.
pub fn run(cfg: &OffsiteConfig, dry_run: bool) -> Result<RunReport> {
    let problems = cfg.backup_problems();
    if !problems.is_empty() {
        bail!("respaldo incompleto: {}", problems.join(", "));
    }
    for path in &cfg.paths {
        if !Path::new(path).exists() {
            bail!("{path} no existe");
        }
    }
    let _lock = RepoLock::acquire()?;
    let started = Instant::now();
    let repo = open(cfg)?.to_indexed_ids().map_err(|e| eyre!("{e}"))?;

    let mut opts = BackupOptions::default();
    opts.dry_run = dry_run;
    opts.excludes = cfg.excludes();
    let source = PathList::from_iter(cfg.paths.iter().map(PathBuf::from))
        .sanitize()
        .map_err(|e| eyre!("{e}"))?;
    let snap = SnapshotOptions::default()
        .add_tags(TAG)
        .map_err(|e| eyre!("{e}"))?
        .to_snapshot()
        .map_err(|e| eyre!("{e}"))?;
    let snap = repo
        .backup(&opts, &source, snap)
        .map_err(|e| eyre!("{e}"))
        .wrap_err("respaldando")?;
    let summary = snap.summary.clone().unwrap_or_default();

    let forgotten = if dry_run {
        0
    } else {
        forget(&repo, cfg, &snap.hostname)?
    };

    Ok(RunReport {
        snapshot: snap.id.to_string(),
        files: summary.total_files_processed,
        bytes: summary.total_bytes_processed,
        added: summary.data_added_packed,
        forgotten,
        seconds: started.elapsed().as_secs(),
    })
}

/// Borra (solo la referencia) los snapshots de este servidor que la retención
/// ya no guarda. El espacio se libera con `prune`.
fn forget<S: rustic_core::IndexedIds>(
    repo: &Repository<S>,
    cfg: &OffsiteConfig,
    hostname: &str,
) -> Result<usize> {
    let ours: Vec<SnapshotFile> = repo
        .get_all_snapshots()
        .map_err(|e| eyre!("{e}"))?
        .into_iter()
        .filter(|s| s.hostname == hostname && s.tags.contains(TAG))
        .collect();
    let now = jiff::Zoned::now();
    let decided = cfg
        .keep_options()
        .apply(ours, &now)
        .map_err(|e| eyre!("{e}"))?;
    let ids: Vec<_> = decided
        .into_iter()
        .filter(|s| !s.keep)
        .map(|s| s.snapshot.id)
        .collect();
    if !ids.is_empty() {
        repo.delete_snapshots(&ids).map_err(|e| eyre!("{e}"))?;
    }
    Ok(ids.len())
}

/// Libera el espacio de los datos que ya no usa ningún snapshot.
pub fn prune(cfg: &OffsiteConfig) -> Result<String> {
    let _lock = RepoLock::acquire()?;
    let repo = open(cfg)?;
    let opts = PruneOptions::default();
    let plan = repo.prune_plan(&opts).map_err(|e| eyre!("{e}"))?;
    let stats = format!(
        "packs a borrar: {}, a reempaquetar: {}",
        plan.stats.packs.unused, plan.stats.packs.repack
    );
    repo.prune(&opts, plan).map_err(|e| eyre!("{e}"))?;
    Ok(stats)
}

pub fn snapshots(cfg: &OffsiteConfig) -> Result<Vec<SnapshotFile>> {
    let mut snaps = open(cfg)?.get_all_snapshots().map_err(|e| eyre!("{e}"))?;
    snaps.sort_by(|a, b| a.time.cmp(&b.time));
    Ok(snaps)
}

/// Verifica la estructura del repositorio y, con `read_data`, lee y descifra
/// una parte de los datos (p. ej. `5%` o `1/10`).
pub fn check(cfg: &OffsiteConfig, read_data: Option<&str>) -> Result<()> {
    let _lock = RepoLock::acquire()?;
    let repo = open(cfg)?;
    let mut opts = CheckOptions::default();
    if let Some(subset) = read_data {
        opts.read_data = true;
        opts.read_data_subset = subset
            .parse()
            .map_err(|e| eyre!("subconjunto inválido `{subset}`: {e}"))?;
    }
    let results = repo.check(opts).map_err(|e| eyre!("{e}"))?;
    results.is_ok().map_err(|e| eyre!("{e}"))?;
    Ok(())
}

/// Restaura `snapshot[:ruta]` en `target`, que debe no existir o estar vacía:
/// nunca sobre los datos en uso.
pub fn restore(
    cfg: &OffsiteConfig,
    snapshot_path: &str,
    target: &Path,
    dry_run: bool,
) -> Result<()> {
    if target.exists()
        && fs::read_dir(target)
            .wrap_err_with(|| format!("leyendo {}", target.display()))?
            .next()
            .is_some()
    {
        bail!(
            "{} no está vacía: restaura en una carpeta nueva y copia desde ahí",
            target.display()
        );
    }
    let repo = open(cfg)?.to_indexed().map_err(|e| eyre!("{e}"))?;
    let node = repo
        .node_from_snapshot_path(snapshot_path, |_| true)
        .map_err(|e| eyre!("{e}"))
        .wrap_err_with(|| format!("buscando {snapshot_path}"))?;
    let ls = repo
        .ls(&node, &LsOptions::default())
        .map_err(|e| eyre!("{e}"))?;
    let mut dest_str = target.display().to_string();
    if node.is_dir() && !dest_str.ends_with('/') {
        dest_str.push('/');
    }
    let dest = LocalDestination::new(&dest_str, true, !node.is_dir()).map_err(|e| eyre!("{e}"))?;
    let opts = RestoreOptions::default();
    let plan = repo
        .prepare_restore(&opts, ls.clone(), &dest, dry_run)
        .map_err(|e| eyre!("{e}"))?;
    if !dry_run {
        repo.restore(plan, &opts, ls, &dest)
            .map_err(|e| eyre!("{e}"))?;
    }
    Ok(())
}

/// Un solo respaldo, poda o verificación a la vez en este servidor: el timer
/// diario y la poda semanal no deben pisarse si el primero tarda horas.
struct RepoLock {
    path: PathBuf,
}

impl RepoLock {
    fn acquire() -> Result<Self> {
        let dir = if Path::new("/run/lock").is_dir() {
            PathBuf::from("/run/lock")
        } else {
            std::env::temp_dir()
        };
        let path = dir.join("hostingctl-offsite.lock");
        if let Ok(pid) = fs::read_to_string(&path) {
            let pid = pid.trim();
            if !pid.is_empty() && Path::new(&format!("/proc/{pid}")).exists() {
                bail!("ya hay un respaldo en curso (pid {pid})");
            }
            let _ = fs::remove_file(&path);
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .wrap_err("tomando el lock del respaldo")?;
        write!(file, "{}", std::process::id())?;
        Ok(Self { path })
    }
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Evento del respaldo en el journal (SigNoz alerta sobre los fallidos).
pub fn emit(cfg: &OffsiteConfig, result: &Result<RunReport>) {
    let event = match result {
        Ok(r) => events::Event::new(
            "backup.offsite",
            events::Priority::Info,
            format!(
                "respaldo {} OK: {} archivos, {} nuevos en {} s",
                r.snapshot,
                r.files,
                human_bytes(r.added),
                r.seconds
            ),
        )
        .field("SNAPSHOT", r.snapshot.clone())
        .field("FILES", r.files.to_string())
        .field("BYTES_ADDED", r.added.to_string())
        .field("SECONDS", r.seconds.to_string())
        .field("RESULT", "ok"),
        Err(e) => events::Event::new(
            "backup.offsite",
            events::Priority::Error,
            format!("respaldo fallido: {e:#}"),
        )
        .field("RESULT", "error"),
    };
    events::emit(&event.field("LOCATION", cfg.location()));
}

/// Las advertencias de rustic (un archivo que desapareció mientras se leía, uno
/// sin permisos) a stderr: el journal del timer las guarda.
pub fn init_logging() {
    struct Stderr;
    impl log::Log for Stderr {
        // Solo rustic: opendal avisa de un 404 esperado (el repositorio aún no existe).
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Warn && metadata.target().starts_with("rustic")
        }
        fn log(&self, record: &log::Record) {
            if self.enabled(record.metadata()) {
                eprintln!(
                    "{}: {}",
                    record.level().as_str().to_lowercase(),
                    record.args()
                );
            }
        }
        fn flush(&self) {}
    }
    static LOGGER: Stderr = Stderr;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Lista separada por comas → valores limpios.
pub fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s3() -> OffsiteConfig {
        OffsiteConfig {
            endpoint: "https://s3.us-central-1.wasabisys.com".into(),
            bucket: "nubit-backups".into(),
            prefix: "/innves/".into(),
            access_key_id: "AK".into(),
            secret_access_key: "SK".into(),
            ..OffsiteConfig::default()
        }
    }

    #[test]
    fn location_never_shows_secrets() {
        let cfg = s3();
        assert_eq!(
            cfg.location(),
            "s3 https://s3.us-central-1.wasabisys.com/nubit-backups/innves"
        );
        assert!(!cfg.location().contains("SK"));
    }

    #[test]
    fn s3_needs_endpoint_bucket_and_keys() {
        let cfg = OffsiteConfig::default();
        assert_eq!(cfg.storage_problems().len(), 4);
        assert!(s3().storage_problems().is_empty());
        let mut bad = s3();
        bad.endpoint = "s3.example.com".into();
        assert_eq!(
            bad.storage_problems(),
            vec!["el endpoint debe empezar con https:// o http://".to_string()]
        );
    }

    #[test]
    fn backup_needs_password_paths_and_retention() {
        let mut cfg = s3();
        let problems = cfg.backup_problems();
        assert!(problems.iter().any(|p| p.contains("inicializado")));
        assert!(problems.iter().any(|p| p.contains("carpetas")));
        cfg.password = "x".into();
        cfg.paths = vec!["var/vmail".into()];
        assert_eq!(
            cfg.backup_problems(),
            vec!["var/vmail: debe ser una ruta absoluta".to_string()]
        );
        cfg.paths = vec!["/var/vmail".into()];
        cfg.keep_daily = 0;
        cfg.keep_weekly = 0;
        cfg.keep_monthly = 0;
        assert_eq!(
            cfg.backup_problems(),
            vec!["la retención no guarda ningún snapshot".to_string()]
        );
    }

    #[test]
    fn excludes_match_at_any_depth_unless_anchored() {
        let mut cfg = s3();
        cfg.excludes = vec![
            "xapian-indexes".into(),
            " ".into(),
            "!*.tmp".into(),
            "/var/vmail/corrupted".into(),
        ];
        assert_eq!(
            cfg.excludes().globs,
            vec![
                "!**/xapian-indexes".to_string(),
                "!**/*.tmp".to_string(),
                "!/var/vmail/corrupted".to_string(),
            ]
        );
    }

    #[test]
    fn retention_zero_means_off() {
        let mut cfg = s3();
        cfg.keep_weekly = 0;
        let keep = cfg.keep_options();
        assert_eq!(keep.keep_daily, Some(7));
        assert_eq!(keep.keep_weekly, None);
        assert_eq!(keep.keep_monthly, Some(6));
    }

    #[test]
    fn config_round_trips_with_defaults() {
        let cfg: OffsiteConfig = toml::from_str("bucket = \"b\"").unwrap();
        assert_eq!(cfg.kind, StorageKind::S3);
        assert!(cfg.path_style);
        assert_eq!(
            (cfg.keep_daily, cfg.keep_weekly, cfg.keep_monthly),
            (7, 4, 6)
        );
        let back: OffsiteConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn split_list_trims_and_drops_empty() {
        assert_eq!(
            split_list(" /var/vmail, ,/etc "),
            vec!["/var/vmail".to_string(), "/etc".to_string()]
        );
    }

    #[test]
    fn human_bytes_uses_binary_units() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }
}
