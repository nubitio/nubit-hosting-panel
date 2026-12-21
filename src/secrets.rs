//! Secretos en OpenBao, la única fuente de verdad de los secretos de máquina.
//!
//! Un valor de la configuración puede ser una referencia `openbao:<ruta>#<campo>`
//! en vez del secreto: la ruta es relativa al montaje KV v2 (`kv` por defecto),
//! p. ej. `openbao:servers/innves/backup#secret_access_key`. El servidor entra a
//! OpenBao con su propia identidad AppRole, que solo puede leer sus rutas.
//!
//! Cada lectura correcta deja una copia local (solo root) que se usa únicamente
//! cuando OpenBao no responde: un servidor sigue respaldando o desplegando aunque
//! OpenBao esté caído o sellado. Si OpenBao responde y rechaza (permiso retirado,
//! secreto borrado), no hay copia que valga: se borra y falla.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const PREFIX: &str = "openbao:";
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenBaoConfig {
    /// p. ej. https://144.91.106.48:8200
    pub addr: String,
    /// CA propia de OpenBao (PEM). Vacía: las CA del sistema.
    #[serde(default = "default_ca_cert")]
    pub ca_cert: PathBuf,
    /// Montaje KV v2 de los secretos.
    #[serde(default = "default_mount")]
    pub mount: String,
    #[serde(default = "default_approle_mount")]
    pub approle_mount: String,
    #[serde(default = "default_role_id_file")]
    pub role_id_file: PathBuf,
    #[serde(default = "default_secret_id_file")]
    pub secret_id_file: PathBuf,
}

pub const CREDENTIALS_DIR: &str = "/etc/hostingctl/openbao";

fn default_ca_cert() -> PathBuf {
    Path::new(CREDENTIALS_DIR).join("ca.crt")
}
fn default_mount() -> String {
    "kv".to_string()
}
fn default_approle_mount() -> String {
    "approle".to_string()
}
fn default_role_id_file() -> PathBuf {
    Path::new(CREDENTIALS_DIR).join("role-id")
}
fn default_secret_id_file() -> PathBuf {
    Path::new(CREDENTIALS_DIR).join("secret-id")
}

impl OpenBaoConfig {
    pub fn new(addr: &str, ca_cert: Option<PathBuf>) -> Self {
        Self {
            addr: addr.trim().trim_end_matches('/').to_string(),
            ca_cert: ca_cert.unwrap_or_else(default_ca_cert),
            mount: default_mount(),
            approle_mount: default_approle_mount(),
            role_id_file: default_role_id_file(),
            secret_id_file: default_secret_id_file(),
        }
    }
}

// ── Referencias ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub path: String,
    pub field: String,
}

impl SecretRef {
    /// `None` si el valor no es una referencia (es el secreto mismo).
    pub fn parse(value: &str) -> Option<Result<Self>> {
        let rest = value.trim().strip_prefix(PREFIX)?;
        Some(Self::parse_rest(rest))
    }

    fn parse_rest(rest: &str) -> Result<Self> {
        let (path, field) = rest
            .split_once('#')
            .ok_or_else(|| eyre!("referencia sin campo: {PREFIX}{rest} (falta #campo)"))?;
        validate_path(path)?;
        if field.is_empty()
            || !field
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            bail!("campo inválido en {PREFIX}{rest}");
        }
        Ok(Self {
            path: path.to_string(),
            field: field.to_string(),
        })
    }

    pub fn new(path: &str, field: &str) -> Result<Self> {
        Self::parse_rest(&format!("{path}#{field}"))
    }

    pub fn to_value(&self) -> String {
        format!("{PREFIX}{}#{}", self.path, self.field)
    }
}

pub fn is_ref(value: &str) -> bool {
    value.trim().starts_with(PREFIX)
}

pub fn validate_path(path: &str) -> Result<()> {
    let ok = !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'));
    if !ok {
        bail!("ruta de OpenBao inválida: {path:?} (p. ej. servers/innves/backup)");
    }
    Ok(())
}

// ── Cliente ────────────────────────────────────────────────────────────────

pub type Secret = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// No hubo respuesta útil: red, timeout, 5xx, sellado. Vale la copia local.
    Unavailable(String),
    /// OpenBao respondió que no: credenciales, permiso o ruta. No vale la copia.
    Rejected(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Unavailable(why) | FetchError::Rejected(why) => f.write_str(why),
        }
    }
}

pub trait Source {
    fn read(&mut self, path: &str) -> std::result::Result<Secret, FetchError>;
}

pub struct Client {
    cfg: OpenBaoConfig,
    http: ureq::Agent,
    token: Option<String>,
    /// Configuración local rota (p. ej. falta la CA): cada lectura cuenta como
    /// OpenBao no disponible, para que la copia local siga sirviendo.
    broken: Option<String>,
}

impl Client {
    /// Cliente que entra con la identidad AppRole del servidor al primer uso.
    pub fn new(cfg: &OpenBaoConfig) -> Result<Self> {
        let addr = cfg.addr.trim_end_matches('/');
        let url = url::Url::parse(addr).wrap_err_with(|| format!("dirección inválida: {addr}"))?;
        let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if url.scheme() != "https" && !(url.scheme() == "http" && local) {
            bail!("OpenBao debe usarse por https: {addr}");
        }
        let mut builder = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .user_agent(concat!("hostingctl/", env!("CARGO_PKG_VERSION")));
        if url.scheme() == "https" && !cfg.ca_cert.as_os_str().is_empty() {
            let pem = fs::read(&cfg.ca_cert)
                .wrap_err_with(|| format!("leyendo la CA {}", cfg.ca_cert.display()))?;
            let cert = ureq::tls::Certificate::from_pem(&pem)
                .map_err(|e| eyre!("CA inválida en {}: {e}", cfg.ca_cert.display()))?;
            builder = builder.tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::new_with_certs(&[cert]))
                    .build(),
            );
        }
        Ok(Self {
            cfg: OpenBaoConfig {
                addr: addr.to_string(),
                ..cfg.clone()
            },
            http: builder.build().into(),
            token: None,
            broken: None,
        })
    }

    /// Como `new`, pero si la configuración local no sirve devuelve un cliente
    /// que responde «no disponible» en vez de fallar antes de mirar la copia.
    pub fn lenient(cfg: &OpenBaoConfig) -> Self {
        Self::new(cfg).unwrap_or_else(|e| Self {
            cfg: cfg.clone(),
            http: ureq::Agent::new_with_defaults(),
            token: None,
            broken: Some(format!("{e:#}")),
        })
    }

    /// Cliente con un token dado (p. ej. uno de un solo uso para migrar).
    pub fn with_token(cfg: &OpenBaoConfig, token: &str) -> Result<Self> {
        let mut client = Self::new(cfg)?;
        if token.trim().is_empty() {
            bail!("token vacío");
        }
        client.token = Some(token.trim().to_string());
        Ok(client)
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> std::result::Result<Value, FetchError> {
        if let Some(why) = &self.broken {
            return Err(FetchError::Unavailable(why.clone()));
        }
        let url = format!("{}/v1/{path}", self.cfg.addr);
        let what = format!("{method} {path}");
        let result = match (method, body) {
            ("GET", _) => {
                let mut req = self.http.get(&url);
                if let Some(t) = &self.token {
                    req = req.header("X-Vault-Token", t);
                }
                req.call()
            }
            (_, body) => {
                let mut req = self.http.post(&url);
                if let Some(t) = &self.token {
                    req = req.header("X-Vault-Token", t);
                }
                req.header("content-type", "application/json")
                    .send(body.unwrap_or_else(|| json!({})).to_string())
            }
        };
        let mut response = result.map_err(|e| FetchError::Unavailable(format!("{what}: {e}")))?;
        let status = response.status().as_u16();
        let body: Value = if status == 204 {
            Value::Null
        } else {
            response.body_mut().read_json().unwrap_or(Value::Null)
        };
        if (200..300).contains(&status) {
            return Ok(body);
        }
        // Los mensajes de error de OpenBao no incluyen valores de secretos.
        let errors = body
            .get("errors")
            .and_then(Value::as_array)
            .map(|e| {
                e.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        let why = format!("{what}: HTTP {status} {errors}").trim().to_string();
        if status == 429 || status >= 500 {
            Err(FetchError::Unavailable(why))
        } else {
            Err(FetchError::Rejected(why))
        }
    }

    fn login(&mut self) -> std::result::Result<(), FetchError> {
        if let Some(why) = &self.broken {
            return Err(FetchError::Unavailable(why.clone()));
        }
        if self.token.is_some() {
            return Ok(());
        }
        let read = |p: &Path| {
            fs::read_to_string(p)
                .map(|s| s.trim().to_string())
                .map_err(|e| FetchError::Rejected(format!("leyendo {}: {e}", p.display())))
        };
        let role_id = read(&self.cfg.role_id_file)?;
        let secret_id = read(&self.cfg.secret_id_file)?;
        let body = self.call(
            "POST",
            &format!("auth/{}/login", self.cfg.approle_mount),
            Some(json!({ "role_id": role_id, "secret_id": secret_id })),
        )?;
        let token = body
            .pointer("/auth/client_token")
            .and_then(Value::as_str)
            .ok_or_else(|| FetchError::Rejected("login sin token en la respuesta".into()))?;
        self.token = Some(token.to_string());
        Ok(())
    }

    /// Políticas y vencimiento del token con que se entró.
    pub fn whoami(&mut self) -> std::result::Result<(Vec<String>, u64), FetchError> {
        self.login()?;
        let body = self.call("GET", "auth/token/lookup-self", None)?;
        let policies = body
            .pointer("/data/policies")
            .and_then(Value::as_array)
            .map(|p| {
                p.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let ttl = body
            .pointer("/data/ttl")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok((policies, ttl))
    }

    /// Escribe una versión nueva. Con `only_if_new`, falla si la ruta ya existe.
    pub fn write(
        &mut self,
        path: &str,
        data: &Secret,
        only_if_new: bool,
    ) -> std::result::Result<(), FetchError> {
        self.login()?;
        let mut body = json!({ "data": data });
        if only_if_new {
            body["options"] = json!({ "cas": 0 });
        }
        self.call(
            "POST",
            &format!("{}/data/{path}", self.cfg.mount),
            Some(body),
        )
        .map(|_| ())
    }

    /// Revoca el token en uso (para tokens de un solo uso).
    pub fn revoke_self(&mut self) -> std::result::Result<(), FetchError> {
        self.call("POST", "auth/token/revoke-self", None)
            .map(|_| ())
    }
}

impl Source for Client {
    fn read(&mut self, path: &str) -> std::result::Result<Secret, FetchError> {
        self.login()?;
        let body = self.call("GET", &format!("{}/data/{path}", self.cfg.mount), None)?;
        let data = body
            .pointer("/data/data")
            .and_then(Value::as_object)
            .ok_or_else(|| FetchError::Rejected(format!("{path}: respuesta sin datos")))?;
        Ok(data
            .iter()
            .map(|(k, v)| {
                let v = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                (k.clone(), v)
            })
            .collect())
    }
}

// ── Copia local ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub path: String,
    pub fetched_at: DateTime<Utc>,
    pub data: Secret,
}

pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("secrets-cache"),
        }
    }

    fn file(&self, path: &str) -> PathBuf {
        // La ruta ya está validada: solo [A-Za-z0-9_.-/].
        self.dir.join(format!("{}.json", path.replace('/', "__")))
    }

    pub fn store(&self, path: &str, data: &Secret) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        }
        let entry = CacheEntry {
            path: path.to_string(),
            fetched_at: Utc::now(),
            data: data.clone(),
        };
        let target = self.file(path);
        let tmp = target.with_extension("json.tmp");
        {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(&serde_json::to_vec(&entry)?)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &target)?;
        Ok(())
    }

    pub fn load(&self, path: &str) -> Option<CacheEntry> {
        let raw = fs::read(self.file(path)).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    pub fn remove(&self, path: &str) {
        let _ = fs::remove_file(self.file(path));
    }
}

// ── Resolución ─────────────────────────────────────────────────────────────

/// Cómo se obtuvo un secreto, para `secrets status` y el doctor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    OpenBao,
    LocalCopy { fetched_at: DateTime<Utc> },
}

pub struct Resolver<S: Source> {
    source: Option<S>,
    cache: Cache,
    fetched: HashMap<String, (Secret, Origin)>,
    /// Avisos de copias locales usadas; quien llama decide cómo publicarlos.
    pub warnings: Vec<String>,
}

impl Resolver<Client> {
    /// Resolver con la identidad del servidor, o sin OpenBao si no está configurado
    /// (entonces cualquier referencia falla con un mensaje claro).
    pub fn for_config(cfg: &crate::config::Config) -> Result<Self> {
        let source = cfg.openbao.as_ref().map(Client::lenient);
        Ok(Resolver::new(source, Cache::new(&cfg.data_dir)))
    }
}

impl<S: Source> Resolver<S> {
    pub fn new(source: Option<S>, cache: Cache) -> Self {
        Self {
            source,
            cache,
            fetched: HashMap::new(),
            warnings: Vec::new(),
        }
    }

    /// El valor tal cual si no es una referencia; si lo es, el secreto.
    pub fn resolve(&mut self, value: &str) -> Result<String> {
        match SecretRef::parse(value) {
            None => Ok(value.to_string()),
            Some(r) => self.resolve_ref(&r?).map(|(v, _)| v),
        }
    }

    pub fn resolve_ref(&mut self, r: &SecretRef) -> Result<(String, Origin)> {
        let (secret, origin) = self.secret(&r.path)?;
        let value = secret
            .get(&r.field)
            .cloned()
            .ok_or_else(|| eyre!("{} no tiene el campo {}", r.path, r.field))?;
        Ok((value, origin))
    }

    fn secret(&mut self, path: &str) -> Result<(Secret, Origin)> {
        if let Some(hit) = self.fetched.get(path) {
            return Ok(hit.clone());
        }
        let source = self.source.as_mut().ok_or_else(|| {
            eyre!("la configuración usa {PREFIX}{path} pero este servidor no está conectado a OpenBao: hostingctl secrets setup")
        })?;
        let hit = match source.read(path) {
            Ok(secret) => {
                if let Err(e) = self.cache.store(path, &secret) {
                    self.warnings
                        .push(format!("no se guardó la copia local de {path}: {e:#}"));
                }
                (secret, Origin::OpenBao)
            }
            Err(FetchError::Unavailable(why)) => match self.cache.load(path) {
                Some(entry) => {
                    self.warnings.push(format!(
                        "OpenBao no responde ({why}); uso la copia local de {path} del {}",
                        entry.fetched_at.format("%Y-%m-%d %H:%M UTC")
                    ));
                    (
                        entry.data,
                        Origin::LocalCopy {
                            fetched_at: entry.fetched_at,
                        },
                    )
                }
                None => bail!("OpenBao no responde ({why}) y no hay copia local de {path}"),
            },
            Err(FetchError::Rejected(why)) => {
                self.cache.remove(path);
                bail!("OpenBao rechazó la lectura de {path}: {why}");
            }
        };
        self.fetched.insert(path.to_string(), hit.clone());
        Ok(hit)
    }
}

// ── Variables de entorno ───────────────────────────────────────────────────

/// Resolver del proceso para las variables de las apps y los stacks: se instala
/// una vez al arrancar, así cada `docker run` o `docker compose` lo comparte (y
/// cada ruta se lee una sola vez por comando).
static ENV_RESOLVER: std::sync::Mutex<Option<Resolver<Client>>> = std::sync::Mutex::new(None);

pub fn install(cfg: &crate::config::Config) {
    if let (Ok(resolver), Ok(mut slot)) = (Resolver::for_config(cfg), ENV_RESOLVER.lock()) {
        *slot = Some(resolver);
    }
}

/// Las variables cuyo valor es una referencia, con el secreto en su lugar; las
/// demás no se devuelven. Los avisos (copia local usada) salen por stderr.
pub fn resolve_env(vars: &[(String, String)]) -> Result<Vec<(String, String)>> {
    if !vars.iter().any(|(_, v)| is_ref(v)) {
        return Ok(Vec::new());
    }
    let mut slot = ENV_RESOLVER
        .lock()
        .map_err(|_| eyre!("el resolver de OpenBao quedó inutilizable"))?;
    let resolver = slot
        .as_mut()
        .ok_or_else(|| eyre!("hay variables en OpenBao pero hostingctl no cargó la conexión"))?;
    resolve_env_with(resolver, vars)
}

pub fn resolve_env_with<S: Source>(
    resolver: &mut Resolver<S>,
    vars: &[(String, String)],
) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (key, value) in vars.iter().filter(|(_, v)| is_ref(v)) {
        let secret = resolver
            .resolve(value)
            .wrap_err_with(|| format!("variable {key}"))?;
        out.push((key.clone(), secret));
    }
    for warning in resolver.warnings.drain(..) {
        eprintln!("aviso: {warning}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read},
        net::TcpListener,
    };

    fn secret(pairs: &[(&str, &str)]) -> Secret {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    struct Fake {
        answer: std::result::Result<Secret, FetchError>,
        calls: usize,
    }

    impl Source for Fake {
        fn read(&mut self, _path: &str) -> std::result::Result<Secret, FetchError> {
            self.calls += 1;
            self.answer.clone()
        }
    }

    fn resolver(dir: &Path, answer: std::result::Result<Secret, FetchError>) -> Resolver<Fake> {
        Resolver::new(Some(Fake { answer, calls: 0 }), Cache::new(dir))
    }

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hostingctl-secrets-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn env_resolution_returns_only_references() {
        let dir = tempdir("env");
        let mut r = resolver(&dir, Ok(secret(&[("APP_SECRET", "s3cr3t")])));
        let vars = vec![
            ("A".to_string(), "1".to_string()),
            (
                "APP_SECRET".to_string(),
                "openbao:servers/h/apps/n/w#APP_SECRET".to_string(),
            ),
        ];
        assert_eq!(
            resolve_env_with(&mut r, &vars).unwrap(),
            vec![("APP_SECRET".to_string(), "s3cr3t".to_string())]
        );
        let mut denied = resolver(&dir, Err(FetchError::Rejected("403".into())));
        assert!(resolve_env_with(&mut denied, &vars).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn references_parse_and_round_trip() {
        let r = SecretRef::parse("openbao:servers/innves/backup#secret_access_key")
            .unwrap()
            .unwrap();
        assert_eq!(r.path, "servers/innves/backup");
        assert_eq!(r.field, "secret_access_key");
        assert_eq!(
            r.to_value(),
            "openbao:servers/innves/backup#secret_access_key"
        );
        assert!(SecretRef::parse("plain-secret").is_none());
        for bad in [
            "openbao:servers/x",
            "openbao:/abs#f",
            "openbao:a/../b#f",
            "openbao:a//b#f",
            "openbao:a b#f",
            "openbao:a#",
            "openbao:a#f g",
        ] {
            assert!(SecretRef::parse(bad).unwrap().is_err(), "{bad}");
        }
    }

    #[test]
    fn literals_pass_through_without_openbao() {
        let dir = tempdir("literal");
        let mut r: Resolver<Fake> = Resolver::new(None, Cache::new(&dir));
        assert_eq!(r.resolve("AKIA123").unwrap(), "AKIA123");
        let err = r.resolve("openbao:servers/x/backup#k").unwrap_err();
        assert!(err.to_string().contains("secrets setup"), "{err}");
    }

    #[test]
    fn reads_once_per_path_and_keeps_a_private_copy() {
        let dir = tempdir("read");
        let mut r = resolver(&dir, Ok(secret(&[("a", "1"), ("b", "2")])));
        assert_eq!(r.resolve("openbao:servers/x/backup#a").unwrap(), "1");
        assert_eq!(r.resolve("openbao:servers/x/backup#b").unwrap(), "2");
        assert_eq!(r.source.as_ref().unwrap().calls, 1);
        assert!(r.warnings.is_empty());
        let file = dir.join("secrets-cache/servers__x__backup.json");
        assert!(file.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let mode = fs::metadata(dir.join("secrets-cache"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
        let err = r.resolve("openbao:servers/x/backup#missing").unwrap_err();
        assert!(err.to_string().contains("no tiene el campo missing"));
    }

    #[test]
    fn local_copy_is_used_only_when_openbao_is_unavailable() {
        let dir = tempdir("fallback");
        resolver(&dir, Ok(secret(&[("k", "v1")])))
            .resolve("openbao:p/q#k")
            .unwrap();

        let mut down = resolver(&dir, Err(FetchError::Unavailable("timeout".into())));
        assert_eq!(down.resolve("openbao:p/q#k").unwrap(), "v1");
        assert_eq!(down.warnings.len(), 1);
        assert!(down.warnings[0].contains("copia local de p/q"));

        // Una negativa de OpenBao no se tapa con la copia: además la borra.
        let mut denied = resolver(&dir, Err(FetchError::Rejected("HTTP 403".into())));
        assert!(denied.resolve("openbao:p/q#k").is_err());
        let mut down = resolver(&dir, Err(FetchError::Unavailable("timeout".into())));
        let err = down.resolve("openbao:p/q#k").unwrap_err();
        assert!(err.to_string().contains("no hay copia local"), "{err}");
    }

    #[test]
    fn missing_ca_counts_as_unavailable_for_the_local_copy() {
        let dir = tempdir("ca");
        let cfg = OpenBaoConfig::new("https://127.0.0.1:8200", Some(dir.join("nope.pem")));
        assert!(Client::new(&cfg).is_err());
        assert!(matches!(
            Client::lenient(&cfg).read("p/q"),
            Err(FetchError::Unavailable(_))
        ));
    }

    #[test]
    fn config_needs_https_except_on_loopback() {
        let cfg = OpenBaoConfig::new("http://10.0.0.5:8200", Some(PathBuf::new()));
        assert!(Client::new(&cfg).is_err());
        let cfg = OpenBaoConfig::new("http://127.0.0.1:8200/", Some(PathBuf::new()));
        assert!(Client::new(&cfg).is_ok());
        assert_eq!(cfg.addr, "http://127.0.0.1:8200");
    }

    /// Servidor HTTP mínimo: responde en orden, una respuesta por conexión, y
    /// devuelve las peticiones (línea, token, cuerpo) que recibió.
    fn serve(replies: Vec<(u16, &'static str)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut len = 0;
                let mut token = String::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("x-vault-token:") {
                        token = h["x-vault-token:".len()..].trim().to_string();
                    }
                    if h == "\r\n" {
                        break;
                    }
                }
                let mut req_body = vec![0; len];
                reader.read_exact(&mut req_body).unwrap();
                seen.push(format!(
                    "{} token={token} {}",
                    line.trim(),
                    String::from_utf8_lossy(&req_body)
                ));
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
            seen
        });
        (addr, handle)
    }

    fn client_cfg(addr: &str, dir: &Path) -> OpenBaoConfig {
        fs::write(dir.join("role-id"), "role-1\n").unwrap();
        fs::write(dir.join("secret-id"), "sid-1\n").unwrap();
        OpenBaoConfig {
            role_id_file: dir.join("role-id"),
            secret_id_file: dir.join("secret-id"),
            ..OpenBaoConfig::new(addr, Some(PathBuf::new()))
        }
    }

    #[test]
    fn client_logs_in_with_approle_and_reads_kv_v2() {
        let dir = tempdir("http");
        let (addr, server) = serve(vec![
            (200, r#"{"auth":{"client_token":"tok-1"}}"#),
            (200, r#"{"data":{"data":{"key":"AK","n":3},"metadata":{}}}"#),
        ]);
        let mut client = Client::new(&client_cfg(&addr, &dir)).unwrap();
        let s = client.read("servers/x/backup").unwrap();
        assert_eq!(s.get("key").unwrap(), "AK");
        assert_eq!(s.get("n").unwrap(), "3");
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("POST /v1/auth/approle/login"));
        assert!(seen[0].contains(r#""role_id":"role-1""#));
        assert!(seen[1].starts_with("GET /v1/kv/data/servers/x/backup"));
        assert!(seen[1].contains("token=tok-1"));
    }

    #[test]
    fn client_tells_sealed_from_denied() {
        let dir = tempdir("status");
        let (addr, server) = serve(vec![(503, r#"{"errors":["Vault is sealed"]}"#)]);
        let mut client = Client::new(&client_cfg(&addr, &dir)).unwrap();
        assert!(matches!(
            client.read("p/q"),
            Err(FetchError::Unavailable(_))
        ));
        server.join().unwrap();

        let (addr, server) = serve(vec![
            (200, r#"{"auth":{"client_token":"t"}}"#),
            (403, r#"{"errors":["permission denied"]}"#),
        ]);
        let mut client = Client::new(&client_cfg(&addr, &dir)).unwrap();
        match client.read("p/q") {
            Err(FetchError::Rejected(why)) => assert!(why.contains("permission denied")),
            other => panic!("{other:?}"),
        }
        server.join().unwrap();

        // Nadie escucha: indisponible, no rechazado.
        let cfg = client_cfg("http://127.0.0.1:9", &dir);
        assert!(matches!(
            Client::new(&cfg).unwrap().read("p/q"),
            Err(FetchError::Unavailable(_))
        ));
    }

    #[test]
    fn write_can_refuse_to_overwrite() {
        let dir = tempdir("write");
        let (addr, server) = serve(vec![(200, r#"{"data":{"version":1}}"#)]);
        let mut client = Client::with_token(&client_cfg(&addr, &dir), "one-time").unwrap();
        client
            .write("servers/x/backup", &secret(&[("a", "1")]), true)
            .unwrap();
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("POST /v1/kv/data/servers/x/backup"));
        assert!(seen[0].contains("token=one-time"));
        assert!(seen[0].contains(r#""cas":0"#));
    }
}
