//! Variables de entorno de las apps desplegadas: los archivos que `deploy` pasa a
//! Docker con `--env-file` (`<deploy_env_dir>/<cliente>/<app>.env` y
//! `<app>.<rol>.env`).
//!
//! Docker lee esos archivos solo al crear un contenedor: un cambio no llega a la
//! app hasta el siguiente deploy. Por eso este módulo, además de editar, compara lo
//! que dicen los archivos con lo que tiene cada contenedor y sabe redesplegar la
//! imagen actual para aplicarlo (blue/green, sin cortar el tráfico).
//!
//! El formato es el de `docker --env-file`, no el de compose: `CLAVE=valor` tal
//! cual, sin comillas ni escapes, una variable por línea. Los comentarios, líneas
//! vacías y el orden se conservan al editar.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use chrono::Utc;
use color_eyre::eyre::{Result, WrapErr, bail, eyre};

use crate::{
    config::Config,
    deploy, docker,
    store::{App, RoleKind, Store},
};

const HISTORY_DIR: &str = ".history";
/// Versiones anteriores que se guardan por archivo.
const HISTORY_KEEP: usize = 20;

// ---------------------------------------------------------------------------
// Formato
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    Var {
        key: String,
        value: String,
    },
    /// `CLAVE` sin `=`: Docker toma el valor del entorno de quien corre `docker run`.
    Inherit(String),
    /// Comentario o línea vacía, tal cual.
    Raw(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvFile {
    lines: Vec<Line>,
}

impl EnvFile {
    /// Mismas reglas que Docker: se ignora el espacio inicial, `#` comenta y el
    /// nombre no puede tener espacios. El valor es todo lo que sigue al primer `=`.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut lines = Vec::new();
        for (n, raw) in text.lines().enumerate() {
            let trimmed = raw.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                lines.push(Line::Raw(raw.to_string()));
                continue;
            }
            match trimmed.split_once('=') {
                Some((key, value)) => {
                    if key.is_empty() || key.contains(char::is_whitespace) {
                        bail!("línea {}: nombre de variable inválido: '{key}'", n + 1);
                    }
                    lines.push(Line::Var {
                        key: key.to_string(),
                        value: value.to_string(),
                    });
                }
                None => {
                    let key = trimmed.trim_end();
                    if key.contains(char::is_whitespace) {
                        bail!("línea {}: falta '=' en '{key}'", n + 1);
                    }
                    lines.push(Line::Inherit(key.to_string()));
                }
            }
        }
        Ok(Self { lines })
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            match line {
                Line::Var { key, value } => {
                    out.push_str(key);
                    out.push('=');
                    out.push_str(value);
                }
                Line::Inherit(key) => out.push_str(key),
                Line::Raw(raw) => out.push_str(raw),
            }
            out.push('\n');
        }
        out
    }

    /// Variables en el orden en que aparecen; si una se repite, vale la última
    /// (como en Docker).
    pub fn vars(&self) -> Vec<(String, String)> {
        let mut order: Vec<String> = Vec::new();
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        for line in &self.lines {
            if let Line::Var { key, value } = line {
                if !values.contains_key(key) {
                    order.push(key.clone());
                }
                values.insert(key.clone(), value.clone());
            }
        }
        order
            .into_iter()
            .map(|k| {
                let v = values.remove(&k).unwrap_or_default();
                (k, v)
            })
            .collect()
    }

    /// Los nombres definidos, sin repetir y ordenados.
    pub fn keys(&self) -> std::collections::BTreeSet<&str> {
        self.lines
            .iter()
            .filter_map(|line| match line {
                Line::Var { key, .. } => Some(key.as_str()),
                _ => None,
            })
            .collect()
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.lines.iter().rev().find_map(|line| match line {
            Line::Var { key: k, value } if k == key => Some(value.as_str()),
            _ => None,
        })
    }

    pub fn inherited(&self) -> Vec<String> {
        self.lines
            .iter()
            .filter_map(|line| match line {
                Line::Inherit(key) => Some(key.clone()),
                _ => None,
            })
            .collect()
    }

    /// Cambia el valor donde ya estaba (quitando repeticiones) o la agrega al final.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        validate_key(key)?;
        validate_value(key, value)?;
        let new = Line::Var {
            key: key.to_string(),
            value: value.to_string(),
        };
        match self.position(key) {
            Some(idx) => {
                self.lines[idx] = new;
                let mut seen = false;
                self.lines.retain(|line| {
                    if line_key(line) != Some(key) {
                        return true;
                    }
                    let keep = !seen;
                    seen = true;
                    keep
                });
            }
            None => self.lines.push(new),
        }
        Ok(())
    }

    pub fn unset(&mut self, key: &str) -> bool {
        let before = self.lines.len();
        self.lines.retain(|line| line_key(line) != Some(key));
        self.lines.len() != before
    }

    /// Avisos que no impiden guardar: valores que Docker no tratará como el autor
    /// probablemente espera.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (key, value) in self.vars() {
            let quoted = value.len() >= 2
                && ((value.starts_with('"') && value.ends_with('"'))
                    || (value.starts_with('\'') && value.ends_with('\'')));
            if quoted {
                out.push(format!(
                    "{key}: tiene comillas; Docker las pasa tal cual a la app (no es compose)"
                ));
            }
            if value != value.trim_end() {
                out.push(format!("{key}: termina en espacio; Docker lo conserva"));
            }
        }
        for key in self.inherited() {
            out.push(format!(
                "{key}: sin '=', toma el valor del entorno de hostingctl al desplegar"
            ));
        }
        out
    }

    fn position(&self, key: &str) -> Option<usize> {
        self.lines
            .iter()
            .position(|line| line_key(line) == Some(key))
    }
}

fn line_key(line: &Line) -> Option<&str> {
    match line {
        Line::Var { key, .. } | Line::Inherit(key) => Some(key),
        Line::Raw(_) => None,
    }
}

pub fn validate_key(key: &str) -> Result<()> {
    let mut chars = key.chars();
    let valid = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        bail!("nombre inválido '{key}': usa letras, números y _ (sin empezar por número)");
    }
    Ok(())
}

pub fn validate_value(key: &str, value: &str) -> Result<()> {
    if value.contains(['\n', '\r', '\0']) {
        bail!("{key}: un env-file de Docker no admite valores de varias líneas");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Diferencias
// ---------------------------------------------------------------------------

/// Nombres de variables que cambian; nunca los valores.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diff {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }

    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "sin cambios".to_string();
        }
        let mut parts = Vec::new();
        if !self.added.is_empty() {
            parts.push(format!("+ {}", self.added.join(", ")));
        }
        if !self.changed.is_empty() {
            parts.push(format!("~ {}", self.changed.join(", ")));
        }
        if !self.removed.is_empty() {
            parts.push(format!("- {}", self.removed.join(", ")));
        }
        parts.join("   ")
    }
}

pub(crate) fn diff_maps(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) -> Diff {
    let mut diff = Diff::default();
    for (key, value) in new {
        match old.get(key) {
            None => diff.added.push(key.clone()),
            Some(prev) if prev != value => diff.changed.push(key.clone()),
            _ => {}
        }
    }
    diff.removed = old
        .keys()
        .filter(|k| !new.contains_key(*k))
        .cloned()
        .collect();
    diff
}

pub fn diff(old: &EnvFile, new: &EnvFile) -> Diff {
    let map = |f: &EnvFile| -> BTreeMap<String, String> {
        let mut m: BTreeMap<String, String> = f.vars().into_iter().collect();
        for key in f.inherited() {
            m.insert(key, "\0inherit".to_string());
        }
        m
    };
    diff_maps(&map(old), &map(new))
}

/// Lo que le falta a un contenedor para tener lo que dicen sus archivos: el
/// entorno de la imagen con los archivos encima, en orden, contra el del
/// contenedor. Las variables heredadas (`CLAVE` sin `=`) no se comparan.
fn pending(image_env: &[String], files: &[EnvFile], container_env: &[String]) -> Diff {
    let mut expected = env_map(image_env);
    let mut ignored: BTreeSet<String> = BTreeSet::new();
    for file in files {
        for (key, value) in file.vars() {
            expected.insert(key, value);
        }
        ignored.extend(file.inherited());
    }
    // El contenedor tiene el secreto, el archivo la referencia: no se comparan.
    // Un cambio en OpenBao se aplica con `env apply`.
    ignored.extend(
        expected
            .iter()
            .filter(|(_, v)| crate::secrets::is_ref(v))
            .map(|(k, _)| k.clone()),
    );
    let mut actual = env_map(container_env);
    for key in &ignored {
        expected.remove(key);
        actual.remove(key);
    }
    diff_maps(&actual, &expected)
}

pub(crate) fn env_map(env: &[String]) -> BTreeMap<String, String> {
    env.iter()
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (kv.clone(), String::new()),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Secretos
// ---------------------------------------------------------------------------

const SECRET_HINTS: &[&str] = &[
    "SECRET",
    "PASS",
    "PWD",
    "TOKEN",
    "KEY",
    "PRIVATE",
    "CREDENTIAL",
    "AUTH",
    "SALT",
    "DSN",
    "CERT",
    "SIGNATURE",
];

/// Si el valor se oculta al listar: por el nombre, o porque es una URL con
/// contraseña.
pub fn is_secret(key: &str, value: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SECRET_HINTS.iter().any(|h| upper.contains(h)) || url_password_span(value).is_some()
}

/// Si el valor, por su forma, es una credencial aunque el nombre no lo diga:
/// una cabecera de autorización, una llave PEM o un token largo (hex, base64,
/// JWT, UUID). Es la regla de lo que sale del servidor hacia Control: ahí un
/// valor oculto de más no cuesta nada y uno mostrado de más es una fuga.
pub fn value_looks_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.contains("authorization") || lower.contains("-----begin") {
        return true;
    }
    if ["bearer", "basic"]
        .iter()
        .any(|scheme| carries_credential(&lower, scheme))
    {
        return true;
    }
    value
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+')))
        .any(token_like)
}

/// `bearer <algo>` o `basic <algo>` (también con `%20`): un esquema de
/// autorización seguido de su credencial.
fn carries_credential(lower: &str, scheme: &str) -> bool {
    lower.match_indices(scheme).any(|(at, _)| {
        let rest = &lower[at + scheme.len()..];
        let rest = rest.strip_prefix("%20").or_else(|| rest.strip_prefix(' '));
        rest.is_some_and(|r| {
            r.bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || b"._~+/=-".contains(b))
                .count()
                >= 8
        })
    })
}

/// Un tramo largo y con varios dígitos: un token, no un nombre ni una ruta.
fn token_like(run: &str) -> bool {
    run.len() >= 32
        && run.bytes().filter(u8::is_ascii_digit).count() >= 4
        && run.bytes().any(|b| b.is_ascii_alphabetic())
}

/// El valor para mostrar sin revelar secretos. En una URL con credenciales se
/// oculta solo la contraseña, así se sigue viendo a qué host apunta.
pub fn masked(key: &str, value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if crate::secrets::is_ref(value) {
        return "(en OpenBao)".to_string();
    }
    if let Some((start, end)) = url_password_span(value) {
        return format!("{}••••{}", &value[..start], &value[end..]);
    }
    if is_secret(key, value) {
        return format!("•••••• ({} car.)", value.chars().count());
    }
    value.to_string()
}

/// Posición de la contraseña en `esquema://usuario:contraseña@host...`.
fn url_password_span(value: &str) -> Option<(usize, usize)> {
    let scheme_end = value.find("://")? + 3;
    let rest = &value[scheme_end..];
    let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_len];
    let at = authority.rfind('@')?;
    let colon = authority[..at].find(':')?;
    (colon + 1 < at).then_some((scheme_end + colon + 1, scheme_end + at))
}

// ---------------------------------------------------------------------------
// Archivos de una app
// ---------------------------------------------------------------------------

/// Un archivo de variables de una app y quién lo recibe.
#[derive(Debug, Clone)]
pub struct Target {
    /// `app` o `rol <nombre>`.
    pub label: String,
    pub role: Option<String>,
    pub path: PathBuf,
    /// Contenedores que reciben este archivo y que siguen corriendo entre
    /// deploys, con todos los archivos que les llegan (en orden).
    pub containers: Vec<(String, Vec<PathBuf>)>,
    /// Las tareas corren solo durante el deploy: no hay contenedor que comparar.
    pub tasks: Vec<String>,
}

/// El archivo de la app y uno por rol, aunque todavía no existan.
pub fn targets(cfg: &Config, store: &Store, app: &App) -> Result<Vec<Target>> {
    if store.deploy_target(&app.id)?.is_none() {
        bail!(
            "{}/{} no tiene deploy configurado: sus variables viven en su propio compose \
             (hostingctl deploy setup para pasarla a deploys blue/green)",
            app.client_slug,
            app.slug
        );
    }
    let roles = store.list_deploy_roles(&app.id)?;
    let app_path = deploy::app_env_file(cfg, app);
    let mut app_target = Target {
        label: "app".to_string(),
        role: None,
        path: app_path.clone(),
        containers: Vec::new(),
        tasks: Vec::new(),
    };
    if let Some(web) = docker::app_container(&app.upstream) {
        app_target.containers.push((web, vec![app_path]));
    }
    let mut out = Vec::new();
    let mut role_targets = Vec::new();
    for role in &roles {
        let files = deploy::role_env_files(cfg, app, role);
        let mut target = Target {
            label: format!("rol {}", role.name),
            role: Some(role.name.clone()),
            path: deploy::role_env_file(cfg, app, &role.name),
            containers: Vec::new(),
            tasks: Vec::new(),
        };
        match role.kind {
            RoleKind::Worker => {
                let container = deploy::role_container(app, &role.name);
                target.containers.push((container.clone(), files));
                if role.app_env {
                    app_target
                        .containers
                        .push((container, deploy::role_env_files(cfg, app, role)));
                }
            }
            RoleKind::Task => {
                target.tasks.push(role.name.clone());
                if role.app_env {
                    app_target.tasks.push(role.name.clone());
                }
            }
        }
        role_targets.push(target);
    }
    out.push(app_target);
    out.extend(role_targets);
    Ok(out)
}

/// El archivo de la app o de uno de sus roles (que debe existir en el deploy).
pub fn target(cfg: &Config, store: &Store, app: &App, role: Option<&str>) -> Result<Target> {
    let all = targets(cfg, store, app)?;
    let names: Vec<String> = all.iter().filter_map(|t| t.role.clone()).collect();
    all.into_iter()
        .find(|t| t.role.as_deref() == role)
        .ok_or_else(|| {
            eyre!(
                "{}/{} no tiene el rol '{}' (roles: {})",
                app.client_slug,
                app.slug,
                role.unwrap_or_default(),
                if names.is_empty() {
                    "ninguno".to_string()
                } else {
                    names.join(", ")
                }
            )
        })
}

/// Un archivo que no existe es un archivo vacío.
pub fn load(path: &Path) -> Result<EnvFile> {
    match fs::read_to_string(path) {
        Ok(text) => EnvFile::parse(&text).wrap_err_with(|| format!("{}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(EnvFile::default()),
        Err(err) => Err(err).wrap_err_with(|| format!("no se pudo leer {}", path.display())),
    }
}

/// Lo que Docker recibe de varios archivos en orden: si una variable se repite,
/// vale la del último. Los que no existen se saltan.
pub fn merged_vars(files: &[PathBuf]) -> Result<Vec<(String, String)>> {
    let mut order: Vec<String> = Vec::new();
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    for path in files.iter().filter(|p| p.exists()) {
        for (key, value) in load(path)?.vars() {
            if !values.contains_key(&key) {
                order.push(key.clone());
            }
            values.insert(key, value);
        }
    }
    Ok(order
        .into_iter()
        .map(|k| {
            let v = values.remove(&k).unwrap_or_default();
            (k, v)
        })
        .collect())
}

/// Variables que terminan siendo una referencia a OpenBao: `deploy` las pasa con
/// `-e CLAVE` y el secreto en el entorno de `docker`, nunca en un archivo.
pub fn ref_keys(files: &[PathBuf]) -> Vec<String> {
    merged_vars(files)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| crate::secrets::is_ref(v))
        .map(|(k, _)| k)
        .collect()
}

/// Borra las versiones anteriores de un archivo (p. ej. después de pasar sus
/// secretos a OpenBao, para que no queden copias). Devuelve cuántas borró.
pub fn purge_history(path: &Path) -> Result<usize> {
    let versions = history(path)?;
    for (_, file) in &versions {
        fs::remove_file(file).wrap_err_with(|| format!("no se pudo borrar {}", file.display()))?;
    }
    Ok(versions.len())
}

/// Guarda con permisos 0600 y reemplazo atómico; la versión anterior queda en
/// `.history/` junto al archivo. Devuelve qué variables cambiaron.
pub fn save(path: &Path, file: &EnvFile) -> Result<Diff> {
    let previous = load(path)?;
    let changes = diff(&previous, file);
    replace_file(path, &file.render(), 0o600)?;
    Ok(changes)
}

/// Reemplazo atómico que deja la versión anterior en `.history/` (0600). Un
/// archivo nuevo se crea con `new_mode`; uno existente conserva sus permisos. Si
/// la carpeta no existe se crea con 0700.
pub(crate) fn replace_file(path: &Path, contents: &str, new_mode: u32) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| eyre!("ruta sin carpeta: {}", path.display()))?;
    create_private_dir(dir)?;
    let mut mode = new_mode;
    if path.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            mode = fs::metadata(path)?.permissions().mode() & 0o777;
        }
        let history = dir.join(HISTORY_DIR);
        create_private_dir(&history)?;
        // Dos guardados en el mismo milisegundo chocarían: el segundo usa el siguiente
        // (el orden de las versiones se mantiene).
        let mut at = Utc::now();
        let backup = loop {
            let stamp = at.format("%Y%m%dT%H%M%S%.3fZ");
            let candidate = history.join(format!("{}.{stamp}", file_name(path)?));
            if !candidate.exists() {
                break candidate;
            }
            at += chrono::Duration::milliseconds(1);
        };
        write_with_mode(&backup, &fs::read(path)?, 0o600)?;
        prune_history(&history, &file_name(path)?)?;
    }
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        file_name(path)?,
        uuid::Uuid::new_v4()
    ));
    write_with_mode(&tmp, contents.as_bytes(), mode)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Versiones anteriores de un archivo, de la más reciente a la más antigua.
pub fn history(path: &Path) -> Result<Vec<(String, PathBuf)>> {
    let Some(dir) = path.parent() else {
        return Ok(Vec::new());
    };
    let prefix = format!("{}.", file_name(path)?);
    let mut out: Vec<(String, PathBuf)> = match fs::read_dir(dir.join(HISTORY_DIR)) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let stamp = name.strip_prefix(&prefix)?;
                // `web.env.<fecha>` no debe confundirse con `web.env.migrate...`:
                // las fechas empiezan con dígito.
                stamp
                    .starts_with(|c: char| c.is_ascii_digit())
                    .then(|| (stamp.to_string(), e.path()))
            })
            .collect(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err.into()),
    };
    out.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(out)
}

fn prune_history(history_dir: &Path, name: &str) -> Result<()> {
    let fake = history_dir.with_file_name(name);
    for (_, old) in history(&fake)?.into_iter().skip(HISTORY_KEEP) {
        let _ = fs::remove_file(old);
    }
    Ok(())
}

fn file_name(path: &Path) -> Result<String> {
    Ok(path
        .file_name()
        .ok_or_else(|| eyre!("ruta sin nombre: {}", path.display()))?
        .to_string_lossy()
        .to_string())
}

pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        return Ok(());
    }
    fs::create_dir_all(dir).wrap_err_with(|| format!("no se pudo crear {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    write_with_mode(path, contents.as_bytes(), 0o600)
}

fn write_with_mode(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options
        .open(path)
        .wrap_err_with(|| format!("no se pudo escribir {}", path.display()))?;
    file.write_all(contents)?;
    file.sync_all()?;
    // umask pudo quitar bits al crear: dejar exactamente los pedidos.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Estado de los contenedores
// ---------------------------------------------------------------------------

pub enum Sync {
    /// El contenedor tiene exactamente lo que dicen sus archivos.
    Applied,
    /// Hay cambios guardados que el contenedor no tiene.
    Pending(Diff),
    /// No hay contenedor (todavía no se desplegó, o está borrado).
    Missing,
    Unknown(String),
}

/// Lo que importa de un contenedor para saber si tiene su configuración al día.
pub(crate) struct ContainerInfo {
    pub env: Vec<String>,
    pub image_env: Vec<String>,
    pub started_at: Option<chrono::DateTime<Utc>>,
}

/// `Ok(None)` si el contenedor no existe.
pub(crate) fn container_info(container: &str) -> Result<Option<ContainerInfo>> {
    let out = Command::new("docker")
        .args([
            "inspect",
            "--format",
            "{{json .Config.Env}}\n{{.Image}}\n{{.State.StartedAt}}",
            container,
        ])
        .stderr(Stdio::null())
        .output()
        .wrap_err("docker inspect")?;
    if !out.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let mut lines = text.lines();
    let env: Vec<String> = lines
        .next()
        .and_then(|l| serde_json::from_str::<Option<Vec<String>>>(l).ok())
        .ok_or_else(|| eyre!("docker inspect devolvió algo inesperado"))?
        .unwrap_or_default();
    let image = lines.next().unwrap_or_default().trim().to_string();
    let started_at = lines
        .next()
        .and_then(|l| chrono::DateTime::parse_from_rfc3339(l.trim()).ok())
        .map(|d| d.with_timezone(&Utc));
    let image_env = Command::new("docker")
        .args([
            "image",
            "inspect",
            "--format",
            "{{json .Config.Env}}",
            &image,
        ])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<Option<Vec<String>>>(&o.stdout).ok())
        .flatten()
        .unwrap_or_default();
    Ok(Some(ContainerInfo {
        env,
        image_env,
        started_at,
    }))
}

pub fn container_sync(container: &str, files: &[PathBuf]) -> Sync {
    let (container_env, image_env) = match container_info(container) {
        Ok(Some(info)) => (info.env, info.image_env),
        Ok(None) => return Sync::Missing,
        Err(err) => return Sync::Unknown(format!("{err:#}")),
    };
    let mut parsed = Vec::new();
    for path in files.iter().filter(|p| p.exists()) {
        match load(path) {
            Ok(file) => parsed.push(file),
            Err(err) => return Sync::Unknown(format!("{err:#}")),
        }
    }
    let diff = pending(&image_env, &parsed, &container_env);
    if diff.is_empty() {
        Sync::Applied
    } else {
        Sync::Pending(diff)
    }
}

/// Una línea por contenedor que recibe el archivo: al día o qué le falta.
pub fn sync_lines(target: &Target) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    for (container, files) in &target.containers {
        let line = match container_sync(container, files) {
            Sync::Applied => (true, format!("{container}: al día")),
            Sync::Pending(diff) => (
                false,
                format!("{container}: sin aplicar → {}", diff.summary()),
            ),
            Sync::Missing => (
                true,
                format!("{container}: no existe (se crea al desplegar)"),
            ),
            Sync::Unknown(err) => (false, format!("{container}: no se pudo comparar ({err})")),
        };
        out.push(line);
    }
    for task in &target.tasks {
        out.push((
            true,
            format!("tarea {task}: toma las variables en cada deploy"),
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Comandos
// ---------------------------------------------------------------------------

pub fn print_list(target: &Target, reveal: bool) -> Result<()> {
    let file = load(&target.path)?;
    println!("{}  ({})", target.path.display(), target.label);
    let vars = file.vars();
    if vars.is_empty() {
        println!("  (sin variables)");
    }
    let width = vars.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (key, value) in &vars {
        let shown = if reveal {
            value.clone()
        } else {
            masked(key, value)
        };
        println!("  {key:<width$}  {shown}");
    }
    for key in file.inherited() {
        println!("  {key:<width$}  (del entorno de hostingctl)");
    }
    for warning in file.warnings() {
        println!("  aviso: {warning}");
    }
    Ok(())
}

pub fn print_status(cfg: &Config, store: &Store, app: &App) -> Result<()> {
    for target in targets(cfg, store, app)? {
        let vars = load(&target.path)?.vars().len();
        let state = if target.path.exists() {
            format!("{vars} variables")
        } else {
            "no existe".to_string()
        };
        println!("{} — {} ({state})", target.label, target.path.display());
        for (ok, line) in sync_lines(&target) {
            println!("  {} {line}", if ok { "✓" } else { "!" });
        }
    }
    Ok(())
}

/// Lo que se imprime tras guardar un archivo.
pub fn report_saved(app: &App, target: &Target, changes: &Diff, file: &EnvFile) {
    println!("{}: {}", target.path.display(), changes.summary());
    for warning in file.warnings() {
        println!("aviso: {warning}");
    }
    if !changes.is_empty() {
        println!(
            "sin aplicar: corre `hostingctl env apply {} {}` (o usa --apply) para redesplegar \
             la imagen actual con estas variables",
            app.client_slug, app.slug
        );
    }
}

/// `CLAVE=valor`, o `CLAVE` sola para pedir el valor (oculto si hay terminal; si
/// no, la primera línea de stdin). Así un secreto no queda en el historial.
pub fn parse_assignment(arg: &str) -> Result<(String, String)> {
    match arg.split_once('=') {
        Some((key, value)) => Ok((key.to_string(), value.to_string())),
        None => Ok((
            arg.to_string(),
            prompt_hidden(&format!("valor de {arg}: "))?,
        )),
    }
}

pub(crate) fn prompt_hidden(prompt: &str) -> Result<String> {
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\n', '\r']).to_string());
    }
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    eprint!("{prompt}");
    io::stderr().flush()?;
    crossterm::terminal::enable_raw_mode()?;
    let mut value = String::new();
    let result = loop {
        match event::read() {
            Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Enter => break Ok(()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    break Err(eyre!("cancelado"));
                }
                KeyCode::Esc => break Err(eyre!("cancelado")),
                KeyCode::Backspace => {
                    value.pop();
                }
                KeyCode::Char(c) => value.push(c),
                _ => {}
            },
            Ok(Event::Paste(text)) => value.push_str(&text),
            Ok(_) => {}
            Err(err) => break Err(err.into()),
        }
    };
    crossterm::terminal::disable_raw_mode()?;
    eprintln!();
    result.map(|()| value)
}

/// Abre el archivo en `$VISUAL`/`$EDITOR` (o nano/vi) sobre una copia privada
/// junto al original, valida y guarda. `None` si no hubo cambios o se canceló.
pub fn edit_interactive(path: &Path) -> Result<Option<(EnvFile, Diff)>> {
    let previous = load(path)?;
    let header = "# CLAVE=valor, una por línea. Sin comillas: Docker pasa el valor tal cual.\n";
    let Some(text) = edit_text(path, header, 0o600, &|text| {
        EnvFile::parse(text).map(|_| ())
    })?
    else {
        return Ok(None);
    };
    let file = EnvFile::parse(&text)?;
    let changes = diff(&previous, &file);
    Ok(Some((file, changes)))
}

/// Abre `path` en `$VISUAL`/`$EDITOR` (o nano/vi) sobre una copia privada junto
/// al original, valida con `validate` y guarda con [`replace_file`]. Devuelve el
/// texto guardado, o `None` si no hubo cambios o se canceló.
pub(crate) fn edit_text(
    path: &Path,
    header_if_new: &str,
    new_mode: u32,
    validate: &dyn Fn(&str) -> Result<()>,
) -> Result<Option<String>> {
    let original = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    let dir = path
        .parent()
        .ok_or_else(|| eyre!("ruta sin carpeta: {}", path.display()))?;
    create_private_dir(dir)?;
    let tmp = dir.join(format!(
        ".{}.edit-{}",
        file_name(path)?,
        uuid::Uuid::new_v4()
    ));
    let initial = if original.is_empty() {
        header_if_new.to_string()
    } else {
        original.clone()
    };
    write_private(&tmp, &initial)?;
    let outcome = (|| -> Result<Option<String>> {
        loop {
            run_editor(&tmp)?;
            let text = fs::read_to_string(&tmp)?;
            if text == initial {
                return Ok(None);
            }
            match validate(&text) {
                Ok(()) => {
                    replace_file(path, &text, new_mode)?;
                    return Ok(Some(text));
                }
                Err(err) => {
                    eprintln!("error: {err:#}");
                    if !ask_yes("¿Volver a editar? [S/n] ", true)? {
                        return Ok(None);
                    }
                }
            }
        }
    })();
    let _ = fs::remove_file(&tmp);
    outcome
}

fn run_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .ok()
        .filter(|e| !e.trim().is_empty())
        .unwrap_or_else(|| {
            if Command::new("sh")
                .args(["-c", "command -v nano"])
                .stdout(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
            {
                "nano".to_string()
            } else {
                "vi".to_string()
            }
        });
    // `sh -c` para que $EDITOR pueda traer argumentos (p. ej. `code -w`).
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(path)
        .status()
        .wrap_err_with(|| format!("no se pudo abrir el editor '{editor}'"))?;
    if !status.success() {
        bail!("el editor terminó con {status}");
    }
    Ok(())
}

pub fn ask_yes(prompt: &str, default: bool) -> Result<bool> {
    if !io::stdin().is_terminal() {
        return Ok(false);
    }
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    Ok(match answer.trim().to_lowercase().as_str() {
        "" => default,
        a => a.starts_with('s') || a.starts_with('y'),
    })
}

/// `import`: con `replace`, el archivo queda igual al importado; si no, sus
/// variables se agregan o actualizan y el resto se conserva.
pub fn merge(current: &EnvFile, incoming: &EnvFile, replace: bool) -> Result<EnvFile> {
    if replace {
        return Ok(incoming.clone());
    }
    let mut out = current.clone();
    for (key, value) in incoming.vars() {
        validate_value(&key, &value)?;
        // Un nombre que Docker acepta pero `set` no: se respeta tal cual.
        if validate_key(&key).is_err() {
            if out.position(&key).is_none() {
                out.lines.push(Line::Var { key, value });
            }
            continue;
        }
        out.set(&key, &value)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_shaped_like_a_credential_is_a_secret_whatever_its_name() {
        let hex = "0123456789abcdef".repeat(4);
        for value in [
            format!("Authorization=Bearer%20{hex}"),
            format!("x-api-key={hex}"),
            "Bearer abcdefgh12345678".to_string(),
            "Basic dXNlcjpwYXNzd29yZA==".to_string(),
            "-----BEGIN PRIVATE KEY-----".to_string(),
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0".to_string(),
            "3f2b8c1e-9d4a-4e7b-8c6f-1a2b3c4d5e6f".to_string(),
            "ewogICJ0eXBlIjogInNlcnZpY2VfYWNjb3VudCIsCiAgInByb2plY3RfaWQiOiAi".to_string(),
        ] {
            assert!(value_looks_secret(&value), "{value}");
        }
    }

    #[test]
    fn ordinary_settings_are_not_taken_for_credentials() {
        for value in [
            "prod",
            "https://ingest.example.test",
            "deployment.environment=production,openinference.project.name=nubit-inbox",
            "/opt/hosting/data/nubit/inbox/attachments/of/the/application",
            "Nubit Inbox <noreply@inbox.example.test>",
            "ghcr.io/nubitio/nubit-inbox:v0.43.0",
            "my-very-long-service-name-for-production-v2-europe",
            "1119689014281680",
            "basic",
            "tracecontext,baggage",
            "text-embedding-3-small",
        ] {
            assert!(!value_looks_secret(value), "{value}");
        }
    }

    #[test]
    fn parse_and_render_keep_comments_order_and_raw_values() {
        let text = "# db\nDATABASE_URL=mysql://u:p@db/app?x=1\n\n  APP_ENV=prod\nQUOTED=\"a b\"\nHOST_ONLY\n";
        let file = EnvFile::parse(text).unwrap();
        assert_eq!(
            file.vars(),
            vec![
                ("DATABASE_URL".into(), "mysql://u:p@db/app?x=1".into()),
                ("APP_ENV".into(), "prod".into()),
                ("QUOTED".into(), "\"a b\"".into()),
            ]
        );
        assert_eq!(file.inherited(), vec!["HOST_ONLY".to_string()]);
        // El espacio inicial no se conserva (Docker lo ignora); lo demás sí.
        assert_eq!(
            file.render(),
            "# db\nDATABASE_URL=mysql://u:p@db/app?x=1\n\nAPP_ENV=prod\nQUOTED=\"a b\"\nHOST_ONLY\n"
        );
    }

    #[test]
    fn parse_rejects_names_with_spaces_like_docker() {
        assert!(EnvFile::parse("BAD NAME=1\n").is_err());
        assert!(EnvFile::parse("=1\n").is_err());
        assert!(EnvFile::parse("TWO WORDS\n").is_err());
    }

    #[test]
    fn last_duplicate_wins_and_set_collapses_duplicates_in_place() {
        let mut file = EnvFile::parse("A=1\nB=2\nA=3\n").unwrap();
        assert_eq!(file.get("A"), Some("3"));
        assert_eq!(
            file.vars(),
            vec![("A".into(), "3".into()), ("B".into(), "2".into())]
        );
        file.set("A", "9").unwrap();
        assert_eq!(file.render(), "A=9\nB=2\n");
        file.set("C", "x=y").unwrap();
        assert_eq!(file.render(), "A=9\nB=2\nC=x=y\n");
        assert!(file.unset("B"));
        assert!(!file.unset("B"));
        assert_eq!(file.render(), "A=9\nC=x=y\n");
    }

    #[test]
    fn set_validates_names_and_single_line_values() {
        let mut file = EnvFile::default();
        assert!(file.set("1ABC", "x").is_err());
        assert!(file.set("A-B", "x").is_err());
        assert!(file.set("KEY", "a\nb").is_err());
        assert!(file.set("_OK_2", "").is_ok());
    }

    #[test]
    fn masks_secret_names_and_only_the_password_of_urls() {
        assert_eq!(masked("APP_ENV", "prod"), "prod");
        assert_eq!(masked("APP_SECRET", "abcdef"), "•••••• (6 car.)");
        assert_eq!(masked("JWT_PASSPHRASE", "x"), "•••••• (1 car.)");
        assert_eq!(
            masked("DATABASE_URL", "mysql://efact:s3cr@t@db:3306/efact?v=8"),
            "mysql://efact:••••@db:3306/efact?v=8"
        );
        assert_eq!(
            masked("MERCURE_URL", "http://php/.well-known/mercure"),
            "http://php/.well-known/mercure"
        );
        assert_eq!(
            masked("REDIS_URL", "redis://redis:6379"),
            "redis://redis:6379"
        );
        assert_eq!(masked("SENTRY_DSN", ""), "");
    }

    #[test]
    fn diff_reports_names_only() {
        let old = EnvFile::parse("A=1\nB=2\nC=3\n").unwrap();
        let new = EnvFile::parse("A=1\nB=20\nD=4\n").unwrap();
        let d = diff(&old, &new);
        assert_eq!(d.added, vec!["D"]);
        assert_eq!(d.changed, vec!["B"]);
        assert_eq!(d.removed, vec!["C"]);
        assert_eq!(d.summary(), "+ D   ~ B   - C");
    }

    #[test]
    fn pending_compares_image_plus_files_against_container() {
        let image = vec!["PATH=/usr/bin".to_string(), "APP_ENV=dev".to_string()];
        let app = EnvFile::parse("APP_ENV=prod\nSECRET=a\nFROM_HOST\n").unwrap();
        let role = EnvFile::parse("DB_OWNER=x\n").unwrap();
        let container = vec![
            "PATH=/usr/bin".to_string(),
            "APP_ENV=prod".to_string(),
            "SECRET=a".to_string(),
            "DB_OWNER=x".to_string(),
            "FROM_HOST=whatever".to_string(),
        ];
        assert!(pending(&image, &[app.clone(), role.clone()], &container).is_empty());

        let changed = EnvFile::parse("APP_ENV=prod\nSECRET=b\nNEW=1\n").unwrap();
        let d = pending(&image, &[changed, role], &container);
        assert_eq!(d.added, vec!["NEW"]);
        assert_eq!(d.changed, vec!["SECRET"]);
        // FROM_HOST ya no está en el archivo: el contenedor la tiene de más.
        assert_eq!(d.removed, vec!["FROM_HOST"]);
    }

    #[test]
    fn references_are_not_compared_with_the_container() {
        let file =
            EnvFile::parse("APP_SECRET=openbao:servers/h/apps/n/w#APP_SECRET\nA=1\n").unwrap();
        let container = vec!["APP_SECRET=the-real-one".to_string(), "A=1".to_string()];
        assert!(pending(&[], &[file], &container).is_empty());
        assert_eq!(
            masked("APP_SECRET", "openbao:servers/h/apps/n/w#APP_SECRET"),
            "(en OpenBao)"
        );
    }

    #[test]
    fn merged_vars_follow_docker_order_and_purge_clears_history() {
        let dir = std::env::temp_dir().join(format!("hostingctl-envfile-{}", uuid::Uuid::new_v4()));
        let app = dir.join("nubit/web.env");
        let role = dir.join("nubit/web.worker.env");
        save(&app, &EnvFile::parse("A=1\nK=openbao:p/q#K\n").unwrap()).unwrap();
        save(
            &role,
            &EnvFile::parse("K=plain\nB=openbao:p/q#B\n").unwrap(),
        )
        .unwrap();
        let files = vec![app.clone(), role.clone(), dir.join("nubit/missing.env")];
        assert_eq!(
            merged_vars(&files).unwrap(),
            vec![
                ("A".to_string(), "1".to_string()),
                ("K".to_string(), "plain".to_string()),
                ("B".to_string(), "openbao:p/q#B".to_string()),
            ]
        );
        assert_eq!(ref_keys(&files), vec!["B"]);

        save(&app, &EnvFile::parse("A=2\n").unwrap()).unwrap();
        assert_eq!(history(&app).unwrap().len(), 1);
        assert_eq!(purge_history(&app).unwrap(), 1);
        assert!(history(&app).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_is_private_keeps_history_and_restores() {
        let dir = std::env::temp_dir().join(format!("hostingctl-envfile-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nubit/web.env");
        let first = EnvFile::parse("A=1\n").unwrap();
        let changes = save(&path, &first).unwrap();
        assert_eq!(changes.added, vec!["A"]);
        assert!(history(&path).unwrap().is_empty());

        let mut second = load(&path).unwrap();
        second.set("A", "2").unwrap();
        assert_eq!(save(&path, &second).unwrap().changed, vec!["A"]);
        let versions = history(&path).unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(fs::read_to_string(&versions[0].1).unwrap(), "A=1\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "A=2\n");

        // Un rol no se confunde con el historial de la app.
        save(&dir.join("nubit/web.migrate.env"), &first).unwrap();
        save(&dir.join("nubit/web.migrate.env"), &second).unwrap();
        assert_eq!(history(&path).unwrap().len(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&versions[0].1), 0o600);
            assert_eq!(mode(&dir.join("nubit")), 0o700);
        }
        for _ in 0..(HISTORY_KEEP + 3) {
            save(&path, &second).unwrap();
        }
        assert_eq!(history(&path).unwrap().len(), HISTORY_KEEP);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merge_updates_or_replaces() {
        let current = EnvFile::parse("# c\nA=1\nB=2\n").unwrap();
        let incoming = EnvFile::parse("B=20\nC=3\n").unwrap();
        assert_eq!(
            merge(&current, &incoming, false).unwrap().render(),
            "# c\nA=1\nB=20\nC=3\n"
        );
        assert_eq!(
            merge(&current, &incoming, true).unwrap().render(),
            "B=20\nC=3\n"
        );
    }
}
