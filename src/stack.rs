//! Stacks de compose: proyectos de varios servicios (base de datos, Redis,
//! Mercure, otel...) que hostingctl no despliega pero cuyas variables y secretos
//! sí gestiona.
//!
//! hostingctl nunca escribe el yml. Lo lee a través de `docker compose config`, así
//! anclas, `extends` e `include` se resuelven igual que en compose:
//! - `--no-interpolate` da los placeholders (`${VAR}`, `${VAR:-x}`, `${VAR:?}`)
//!   tal cual, para saber qué variable usa cada servicio, cuáles faltan y cuáles
//!   del `.env` no usa nadie;
//! - `--hash` da el hash de configuración de cada servicio: si difiere del label
//!   del contenedor, `up` lo recrearía;
//! - la salida interpolada da el entorno final de cada servicio, para decir qué
//!   variables cambiaron (solo nombres).
//!
//! Los secretos de archivo (`secrets: x: file: ...`) se montan en el contenedor:
//! un archivo nuevo no llega hasta recrearlo, así que un secreto modificado después
//! del arranque del contenedor también cuenta como pendiente.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use serde_json::Value;

use crate::{
    envfile::{self, Diff},
    store::Stack,
};

const COMPOSE_FILES: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

// ---------------------------------------------------------------------------
// `.env` de compose
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// `None` para comentarios y líneas vacías.
    key: Option<String>,
    /// Texto original (puede abarcar varias líneas), para no tocar lo que no cambia.
    raw: String,
    /// Valor ya sin comillas ni escapes; sin interpolar.
    value: String,
    /// Valor sin comillas o con comillas dobles que contiene `$`: compose lo interpola.
    interpolated: bool,
}

/// El archivo de interpolación de compose. A diferencia de un env-file de
/// Docker, aquí las comillas sí cuentan: `'...'` es literal y `"..."` acepta
/// `\n`, `\"`, `\\` y `\$`; sin comillas, ` #` empieza un comentario.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DotEnv {
    entries: Vec<Entry>,
}

impl DotEnv {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let lines: Vec<&str> = text.lines().collect();
        let mut entries = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                entries.push(Entry {
                    key: None,
                    raw: line.to_string(),
                    value: String::new(),
                    interpolated: false,
                });
                i += 1;
                continue;
            }
            let body = trimmed
                .strip_prefix("export ")
                .map(str::trim_start)
                .unwrap_or(trimmed);
            let (key, rest) = body
                .split_once('=')
                .ok_or_else(|| eyre!("línea {}: falta '=' en '{}'", i + 1, body.trim()))?;
            let key = key.trim();
            if key.is_empty() || key.contains(char::is_whitespace) {
                bail!("línea {}: nombre de variable inválido: '{key}'", i + 1);
            }
            let rest = rest.trim_start();
            let start = i;
            let (value, interpolated) = match rest.chars().next() {
                Some(q @ ('"' | '\'')) => {
                    let mut buf = rest[1..].to_string();
                    loop {
                        if let Some(found) = unquote(&buf, q) {
                            break found;
                        }
                        i += 1;
                        if i >= lines.len() {
                            bail!("línea {}: comillas sin cerrar en {key}", start + 1);
                        }
                        buf.push('\n');
                        buf.push_str(lines[i]);
                    }
                }
                _ => {
                    let cut = [" #", "\t#"]
                        .iter()
                        .filter_map(|m| rest.find(m))
                        .min()
                        .unwrap_or(rest.len());
                    let value = rest[..cut].trim_end().to_string();
                    let interpolated = value.contains('$');
                    (value, interpolated)
                }
            };
            entries.push(Entry {
                key: Some(key.to_string()),
                raw: lines[start..=i].join("\n"),
                value,
                interpolated,
            });
            i += 1;
        }
        Ok(Self { entries })
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for entry in &self.entries {
            out.push_str(&entry.raw);
            out.push('\n');
        }
        out
    }

    pub fn vars(&self) -> Vec<(String, String)> {
        let mut order: Vec<String> = Vec::new();
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        for entry in &self.entries {
            if let Some(key) = &entry.key {
                if !values.contains_key(key) {
                    order.push(key.clone());
                }
                values.insert(key.clone(), entry.value.clone());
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

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.key.as_deref() == Some(key))
            .map(|e| e.value.as_str())
    }

    /// Guarda el valor literal: se citan los valores que compose interpretaría.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        envfile::validate_key(key)?;
        if value.contains(['\n', '\r', '\0']) {
            bail!("{key}: usa `stack env edit` para valores de varias líneas");
        }
        let entry = Entry {
            key: Some(key.to_string()),
            raw: format!("{key}={}", quote(value)),
            value: value.to_string(),
            interpolated: false,
        };
        match self
            .entries
            .iter()
            .position(|e| e.key.as_deref() == Some(key))
        {
            Some(idx) => {
                self.entries[idx] = entry;
                let mut seen = false;
                self.entries.retain(|e| {
                    if e.key.as_deref() != Some(key) {
                        return true;
                    }
                    let keep = !seen;
                    seen = true;
                    keep
                });
            }
            None => self.entries.push(entry),
        }
        Ok(())
    }

    pub fn unset(&mut self, key: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.key.as_deref() != Some(key));
        self.entries.len() != before
    }

    pub fn warnings(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| e.interpolated)
            .filter_map(|e| e.key.as_ref())
            .map(|k| format!("{k}: tiene '$' sin comillas simples; compose lo interpola"))
            .collect()
    }
}

/// Valor entre comillas `q` hasta la de cierre, y si compose lo interpola (un
/// `$` sin escapar entre comillas dobles); `None` si no se cierra.
fn unquote(text: &str, q: char) -> Option<(String, bool)> {
    let mut out = String::new();
    let mut interpolated = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == q {
            return Some((out, interpolated));
        }
        if q == '"' && c == '$' {
            interpolated = true;
        }
        if q == '"' && c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(e @ ('"' | '\\' | '$')) => out.push(e),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
            continue;
        }
        out.push(c);
    }
    None
}

/// Lo más simple que compose lee como el valor literal.
fn quote(value: &str) -> String {
    let plain = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-./:@%+,=".contains(c));
    if plain {
        value.to_string()
    } else if !value.contains('\'') {
        format!("'{value}'")
    } else {
        let mut out = String::from("\"");
        for c in value.chars() {
            match c {
                '"' | '\\' | '$' => {
                    out.push('\\');
                    out.push(c);
                }
                _ => out.push(c),
            }
        }
        out.push('"');
        out
    }
}

pub fn load_env(path: &Path) -> Result<DotEnv> {
    match fs::read_to_string(path) {
        Ok(text) => DotEnv::parse(&text).wrap_err_with(|| format!("{}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(DotEnv::default()),
        Err(err) => Err(err).wrap_err_with(|| format!("no se pudo leer {}", path.display())),
    }
}

/// Guarda el `.env` (0600, atómico, con historial) y dice qué cambió.
pub fn save_env(path: &Path, env: &DotEnv) -> Result<Diff> {
    let previous = load_env(path)?;
    envfile::replace_file(path, &env.render(), 0o600)?;
    Ok(diff_vars(&previous.vars(), &env.vars()))
}

pub fn diff_vars(old: &[(String, String)], new: &[(String, String)]) -> Diff {
    let map = |v: &[(String, String)]| v.iter().cloned().collect::<BTreeMap<_, _>>();
    envfile::diff_maps(&map(old), &map(new))
}

// ---------------------------------------------------------------------------
// Placeholders
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefKind {
    /// `$VAR` o `${VAR}`: sin valor queda vacía (compose solo avisa).
    Plain,
    /// `${VAR:-x}` o `${VAR-x}`.
    Default,
    /// `${VAR:?msg}` o `${VAR?msg}`: sin valor compose no arranca.
    Required,
    /// `${VAR:+x}`: solo cambia algo si tiene valor.
    Alternative,
}

fn scan_refs(text: &str, out: &mut Vec<(String, RefKind)>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'$' {
            i += 1;
            continue;
        }
        if b.get(i + 1) == Some(&b'$') {
            i += 2;
            continue;
        }
        if b.get(i + 1) == Some(&b'{') {
            let start = i + 2;
            let mut depth = 1;
            let mut j = start;
            while j < b.len() && depth > 0 {
                match b[j] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth != 0 {
                return;
            }
            let inner = &text[start..j - 1];
            let name_len = inner
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(inner.len());
            let (name, rest) = inner.split_at(name_len);
            let op = rest.strip_prefix(':').unwrap_or(rest);
            let kind = match op.chars().next() {
                None => RefKind::Plain,
                Some('-') => RefKind::Default,
                Some('?') => RefKind::Required,
                Some('+') => RefKind::Alternative,
                Some(_) => RefKind::Plain,
            };
            if !name.is_empty() {
                out.push((name.to_string(), kind));
            }
            if !op.is_empty() {
                scan_refs(&op[1..], out);
            }
            i = j;
            continue;
        }
        let rest = &text[i + 1..];
        let starts_ok = rest.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
        let len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        if starts_ok && len > 0 {
            out.push((rest[..len].to_string(), RefKind::Plain));
        }
        i += 1 + len;
    }
}

/// Dónde se usa una variable del stack.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VarUse {
    /// Servicios (o `(global)` para redes, volúmenes, etc.) que la interpolan.
    pub services: BTreeSet<String>,
    /// Alguna referencia no tiene default: sin valor queda vacía o compose falla.
    pub needs_value: bool,
    /// Alguna referencia es `${VAR:?}`: sin valor compose no arranca.
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretFile {
    pub name: String,
    pub file: PathBuf,
    pub services: Vec<String>,
}

/// Lo que dice el yml, sin interpolar.
#[derive(Debug, Clone, Default)]
pub struct Model {
    pub services: Vec<String>,
    pub refs: BTreeMap<String, VarUse>,
    /// Servicios que cargan el `.env` del stack entero con `env_file`.
    pub env_file_services: Vec<String>,
    pub secrets: Vec<SecretFile>,
}

const GLOBAL: &str = "(global)";

impl Model {
    pub fn from_json(config: &Value, env_path: &Path) -> Self {
        let mut model = Model::default();
        let env_path = canonical(env_path);
        let uses = |name: &str, value: &Value, refs: &mut BTreeMap<String, VarUse>| {
            let mut found = Vec::new();
            walk_strings(value, &mut |s| scan_refs(s, &mut found));
            for (var, kind) in found {
                let entry = refs.entry(var).or_default();
                entry.services.insert(name.to_string());
                entry.needs_value |= matches!(kind, RefKind::Plain | RefKind::Required);
                entry.required |= kind == RefKind::Required;
            }
        };
        let mut secret_users: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(services) = config.get("services").and_then(Value::as_object) {
            for (name, svc) in services {
                model.services.push(name.clone());
                let Some(fields) = svc.as_object() else {
                    continue;
                };
                for (field, value) in fields {
                    if field == "env_file" {
                        let loads_stack_env = as_list(value).iter().any(|f| {
                            let path = f.get("path").and_then(Value::as_str).or(f.as_str());
                            path.is_some_and(|p| canonical(Path::new(p)) == env_path)
                        });
                        if loads_stack_env {
                            model.env_file_services.push(name.clone());
                        }
                        continue;
                    }
                    if field == "secrets" {
                        for s in as_list(value) {
                            let source = s.get("source").and_then(Value::as_str).or(s.as_str());
                            if let Some(source) = source {
                                secret_users
                                    .entry(source.to_string())
                                    .or_default()
                                    .push(name.clone());
                            }
                        }
                    }
                    uses(name, value, &mut model.refs);
                }
            }
        }
        if let Some(top) = config.as_object() {
            for (key, value) in top {
                if key == "services" || key == "name" {
                    continue;
                }
                // Compose interpola también los bloques `x-*` (aunque ningún servicio
                // los use): una `${VAR:?}` ahí sin valor hace fallar todo el proyecto.
                let owner = if key.starts_with("x-") {
                    key.as_str()
                } else {
                    GLOBAL
                };
                uses(owner, value, &mut model.refs);
            }
        }
        if let Some(secrets) = config.get("secrets").and_then(Value::as_object) {
            for (name, def) in secrets {
                if let Some(file) = def.get("file").and_then(Value::as_str) {
                    model.secrets.push(SecretFile {
                        name: name.clone(),
                        file: PathBuf::from(file),
                        services: secret_users.remove(name).unwrap_or_default(),
                    });
                }
            }
        }
        model
    }

    /// Variables que el yml usa sin default y el `.env` no tiene.
    pub fn missing(&self, env: &DotEnv) -> Vec<String> {
        self.refs
            .iter()
            .filter(|(k, u)| u.needs_value && env.get(k).is_none())
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Variables del `.env` que nadie usa (ningún placeholder ni `env_file`).
    pub fn unused(&self, env: &DotEnv) -> Vec<String> {
        if !self.env_file_services.is_empty() {
            return Vec::new();
        }
        env.vars()
            .into_iter()
            .map(|(k, _)| k)
            .filter(|k| !self.refs.contains_key(k))
            .collect()
    }

    /// Variables que solo usan bloques `x-*`: si ningún servicio fusiona ese bloque
    /// (`<<: *ancla`), sobran el bloque y la variable, en ese orden.
    pub fn only_in_extensions(&self) -> Vec<String> {
        self.refs
            .iter()
            .filter(|(_, u)| {
                !u.services.is_empty() && u.services.iter().all(|s| s.starts_with("x-"))
            })
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// `db, redis` o `db · env_file: worker`.
    pub fn used_by(&self, key: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(u) = self.refs.get(key) {
            parts.push(u.services.iter().cloned().collect::<Vec<_>>().join(", "));
        }
        if !self.env_file_services.is_empty() {
            parts.push(format!("env_file: {}", self.env_file_services.join(", ")));
        }
        parts.join(" · ")
    }

    pub fn secret(&self, name: &str) -> Result<&SecretFile> {
        self.secrets.iter().find(|s| s.name == name).ok_or_else(|| {
            let names: Vec<&str> = self.secrets.iter().map(|s| s.name.as_str()).collect();
            eyre!(
                "el yml no declara un secreto de archivo '{name}' (declarados: {})",
                if names.is_empty() {
                    "ninguno".to_string()
                } else {
                    names.join(", ")
                }
            )
        })
    }
}

fn walk_strings(value: &Value, f: &mut dyn FnMut(&str)) {
    match value {
        Value::String(s) => f(s),
        Value::Array(items) => items.iter().for_each(|v| walk_strings(v, f)),
        Value::Object(map) => map.values().for_each(|v| walk_strings(v, f)),
        _ => {}
    }
}

fn as_list(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(items) => items.iter().collect(),
        Value::Null => Vec::new(),
        other => vec![other],
    }
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

// ---------------------------------------------------------------------------
// docker compose
// ---------------------------------------------------------------------------

pub fn env_path(stack: &Stack) -> PathBuf {
    stack
        .env_file
        .clone()
        .unwrap_or_else(|| stack.dir.join(".env"))
}

/// Archivos de compose del stack, en el orden de `-f`.
pub fn compose_files(stack: &Stack) -> Result<Vec<PathBuf>> {
    if !stack.compose_files.is_empty() {
        return Ok(stack.compose_files.clone());
    }
    COMPOSE_FILES
        .iter()
        .map(|f| stack.dir.join(f))
        .find(|p| p.exists())
        .map(|p| vec![p])
        .ok_or_else(|| {
            eyre!(
                "no hay compose.yml ni docker-compose.yml en {}",
                stack.dir.display()
            )
        })
}

/// Los archivos de compose para mostrar: `a.yml + b.yml`.
pub fn compose_files_label(stack: &Stack) -> Result<String> {
    Ok(compose_files(stack)?
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(" + "))
}

/// Los archivos con que compose creó los contenedores del proyecto (label
/// `com.docker.compose.project.config_files`), si todos existen todavía. Así un
/// stack levantado con `-f compose.yml -f limits.yml` se registra con los dos.
pub fn detect_compose_files(project: &str) -> Vec<PathBuf> {
    let Ok(out) = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            &format!("label=com.docker.compose.project={project}"),
            "--format",
            "{{.Label \"com.docker.compose.project.config_files\"}}",
        ])
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut sets: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    sets.sort_unstable();
    sets.dedup();
    usable_config_files(&sets)
}

/// Un solo juego de archivos para todo el proyecto, y que existan todos; si no,
/// nada (se usa el compose por defecto o el `--file` que se dé).
fn usable_config_files(sets: &[&str]) -> Vec<PathBuf> {
    let [only] = sets else {
        return Vec::new();
    };
    let files: Vec<PathBuf> = only.split(',').map(PathBuf::from).collect();
    if files.iter().all(|f| f.is_file()) {
        files
    } else {
        Vec::new()
    }
}

/// `docker compose` del stack. Con `interpolate`, las variables del `.env` que
/// son referencias a OpenBao van resueltas en el entorno del proceso: compose
/// prefiere el entorno al `.env`, así el secreto nunca se escribe a disco.
fn compose(stack: &Stack, interpolate: bool) -> Result<Command> {
    let mut cmd = Command::new("docker");
    cmd.current_dir(&stack.dir)
        .arg("compose")
        .arg("-p")
        .arg(&stack.project)
        .arg("--project-directory")
        .arg(&stack.dir);
    for file in compose_files(stack)? {
        cmd.arg("-f").arg(file);
    }
    let env = env_path(stack);
    if env.exists() {
        if interpolate {
            let vars = load_env(&env)?.vars();
            let secrets = crate::secrets::resolve_env(&vars)
                .wrap_err("no se pudieron leer los secretos del stack en OpenBao")?;
            cmd.envs(secrets);
        }
        cmd.arg("--env-file").arg(env);
    }
    Ok(cmd)
}

/// `stack compose`: `docker compose` del stack con estos argumentos, con los
/// secretos de OpenBao resueltos y la terminal heredada. Para scripts que hoy
/// llaman a compose directo (un deploy propio): sin esto, compose leería las
/// referencias `openbao:` del `.env` como si fueran los valores. Devuelve el
/// código de salida de compose.
pub fn passthrough(stack: &Stack, args: &[String]) -> Result<i32> {
    let status = compose(stack, true)?
        .args(args)
        .status()
        .wrap_err("no se pudo ejecutar docker compose")?;
    Ok(status.code().unwrap_or(1))
}

fn compose_output(stack: &Stack, args: &[&str]) -> Result<(String, String)> {
    let out = compose(stack, !args.contains(&"--no-interpolate"))?
        .args(args)
        .stdin(Stdio::null())
        .output()
        .wrap_err("no se pudo ejecutar docker compose")?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        bail!(
            "docker compose {} falló: {}",
            args.join(" "),
            compose_error(&stderr)
        );
    }
    Ok((stdout, stderr))
}

/// El mensaje útil de compose, sin el prefijo `time=... level=...`.
fn compose_error(stderr: &str) -> String {
    stderr
        .lines()
        .map(|l| match l.find("msg=") {
            Some(i) => l[i + 4..].trim_matches('"').replace("\\\"", "\""),
            None => l.to_string(),
        })
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn model(stack: &Stack) -> Result<Model> {
    let (json, _) = compose_output(stack, &["config", "--no-interpolate", "--format", "json"])?;
    let config: Value = serde_json::from_str(&json).wrap_err("salida de compose config")?;
    Ok(Model::from_json(&config, &env_path(stack)))
}

/// Imágenes de bases de datos: necesitan tiempo para cerrarse limpias.
const DATABASE_IMAGES: &[&str] = &[
    "mariadb", "mysql", "percona", "postgres", "postgis", "mongo",
];

/// Menos que esto y una base grande puede no alcanzar a cerrarse.
const MIN_DB_GRACE_SECS: u64 = 30;

/// Bases de datos sin `stop_grace_period` suficiente. Docker espera 10 s por
/// defecto antes de matarlas: al arrancar tienen que recuperarse del corte.
pub fn grace_warnings(config: &Value) -> Vec<String> {
    let Some(services) = config.get("services").and_then(Value::as_object) else {
        return Vec::new();
    };
    services
        .iter()
        .filter_map(|(name, svc)| {
            let image = svc.get("image").and_then(Value::as_str)?;
            let repo = image.rsplit('/').next().unwrap_or(image);
            let repo = repo.split([':', '@']).next().unwrap_or(repo);
            if !DATABASE_IMAGES.iter().any(|db| repo.starts_with(db)) {
                return None;
            }
            let grace = svc.get("stop_grace_period").and_then(Value::as_str);
            match grace.map(duration_secs) {
                Some(Some(secs)) if secs >= MIN_DB_GRACE_SECS => None,
                Some(_) => Some(format!(
                    "{name} ({repo}): stop_grace_period {} es poco para una base de datos; usa 2m",
                    grace.unwrap_or_default()
                )),
                None => Some(format!(
                    "{name} ({repo}): sin stop_grace_period, Docker la mata a los 10 s al detenerla; \
                     agrega `stop_grace_period: 2m` al servicio"
                )),
            }
        })
        .collect()
}

/// Segundos de una duración de compose (`2m`, `1m30s`, `90s`, `500ms`).
fn duration_secs(text: &str) -> Option<u64> {
    let mut total_ms: u64 = 0;
    let mut number = String::new();
    let mut chars = text.trim().chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
            continue;
        }
        let mut unit = c.to_string();
        if c == 'm' && chars.peek() == Some(&'s') {
            unit.push(chars.next()?);
        }
        let value: f64 = number.parse().ok()?;
        number.clear();
        let ms = match unit.as_str() {
            "h" => value * 3_600_000.0,
            "m" => value * 60_000.0,
            "s" => value * 1_000.0,
            "ms" => value,
            _ => return None,
        };
        total_ms += ms as u64;
    }
    if !number.is_empty() {
        // Un número solo son segundos.
        total_ms += (number.parse::<f64>().ok()? * 1_000.0) as u64;
    }
    Some(total_ms / 1_000)
}

/// Avisos de `stop_grace_period` con la configuración interpolada.
pub fn database_warnings(stack: &Stack) -> Result<Vec<String>> {
    let (json, _) = compose_output(stack, &["config", "--format", "json"])?;
    let config: Value = serde_json::from_str(&json).wrap_err("salida de compose config")?;
    Ok(grace_warnings(&config))
}

/// Errores (p. ej. `${VAR:?}` sin valor) y avisos de compose con el `.env` actual.
pub fn validate(stack: &Stack) -> Result<Vec<String>> {
    let (_, stderr) = compose_output(stack, &["config", "-q"])?;
    Ok(stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(compose_error)
        .collect())
}

#[derive(Debug)]
pub enum ServiceSync {
    Applied,
    /// `up` lo recrearía: cambió su configuración (con estas variables de
    /// entorno, si alguna) o un secreto que monta.
    Pending {
        env: Diff,
        config_changed: bool,
        secrets: Vec<String>,
    },
    /// No hay contenedor (o está detenido sin crear).
    Missing,
    Unknown(String),
}

#[derive(Debug)]
pub struct ServiceState {
    pub service: String,
    pub containers: Vec<String>,
    pub sync: ServiceSync,
}

impl ServiceState {
    pub fn is_pending(&self) -> bool {
        matches!(self.sync, ServiceSync::Pending { .. })
    }

    pub fn line(&self) -> (bool, String) {
        let name = if self.containers.is_empty() {
            self.service.clone()
        } else {
            format!("{} ({})", self.service, self.containers.join(", "))
        };
        match &self.sync {
            ServiceSync::Applied => (true, format!("{name}: al día")),
            ServiceSync::Missing => (true, format!("{name}: sin contenedor")),
            ServiceSync::Unknown(e) => (false, format!("{name}: no se pudo comparar ({e})")),
            ServiceSync::Pending {
                env,
                config_changed,
                secrets,
            } => {
                let mut parts = Vec::new();
                if !env.is_empty() {
                    parts.push(env.summary());
                }
                if !secrets.is_empty() {
                    parts.push(format!("secretos: {}", secrets.join(", ")));
                }
                if *config_changed && env.is_empty() {
                    parts.push("cambió otra configuración (imagen, comando, puertos...)".into());
                }
                (
                    false,
                    format!("{name}: sin aplicar → {}", parts.join("   ")),
                )
            }
        }
    }
}

/// Estado de cada servicio frente a lo que dicen hoy el yml, el `.env` y los secretos.
pub fn status(stack: &Stack) -> Result<Vec<ServiceState>> {
    let (json, _) = compose_output(stack, &["config", "--format", "json"])?;
    let config: Value = serde_json::from_str(&json).wrap_err("salida de compose config")?;
    let (hashes, _) = compose_output(stack, &["config", "--hash", "*"])?;
    let hashes: BTreeMap<String, String> = hashes
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(s, h)| (s.to_string(), h.trim().to_string()))
        .collect();
    let containers = project_containers(&stack.project)?;
    let secret_files: BTreeMap<String, PathBuf> = config
        .get("secrets")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let file = v.get("file")?.as_str()?;
                    Some((k.clone(), PathBuf::from(file)))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut out = Vec::new();
    let services = config
        .get("services")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (service, svc) in &services {
        let names: Vec<String> = containers
            .iter()
            .filter(|c| c.service == *service)
            .map(|c| c.name.clone())
            .collect();
        let sync = service_sync(service, svc, &names, &containers, &hashes, &secret_files);
        out.push(ServiceState {
            service: service.clone(),
            containers: names,
            sync,
        });
    }
    Ok(out)
}

fn service_sync(
    service: &str,
    svc: &Value,
    names: &[String],
    containers: &[ProjectContainer],
    hashes: &BTreeMap<String, String>,
    secret_files: &BTreeMap<String, PathBuf>,
) -> ServiceSync {
    if names.is_empty() {
        return ServiceSync::Missing;
    }
    let (expected, ignored) = expected_env(svc);
    let mounted: Vec<(String, PathBuf)> = svc
        .get("secrets")
        .map(as_list)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| s.get("source").and_then(Value::as_str).or(s.as_str()))
        .filter_map(|s| secret_files.get(s).map(|f| (s.to_string(), f.clone())))
        .collect();
    for name in names {
        let info = match envfile::container_info(name) {
            Ok(Some(info)) => info,
            Ok(None) => return ServiceSync::Missing,
            Err(e) => return ServiceSync::Unknown(format!("{e:#}")),
        };
        let mut want = envfile::env_map(&info.image_env);
        want.extend(expected.clone());
        let mut have = envfile::env_map(&info.env);
        for key in &ignored {
            want.remove(key);
            have.remove(key);
        }
        let env = envfile::diff_maps(&have, &want);
        let label = containers
            .iter()
            .find(|c| c.name == *name)
            .map(|c| c.config_hash.as_str())
            .unwrap_or_default();
        let config_changed = hashes.get(service).is_some_and(|h| h != label);
        let secrets: Vec<String> = mounted
            .iter()
            .filter(|(_, file)| {
                let modified = fs::metadata(file).and_then(|m| m.modified()).ok();
                match (modified, info.started_at) {
                    (Some(m), Some(started)) => chrono::DateTime::<chrono::Utc>::from(m) > started,
                    _ => false,
                }
            })
            .map(|(name, _)| name.clone())
            .collect();
        if config_changed || !env.is_empty() || !secrets.is_empty() {
            return ServiceSync::Pending {
                env,
                config_changed,
                secrets,
            };
        }
    }
    ServiceSync::Applied
}

/// El entorno que compose le daría al servicio. Las variables sin valor
/// (`- VAR`) vienen del entorno de quien corre compose: no se comparan.
fn expected_env(svc: &Value) -> (BTreeMap<String, String>, Vec<String>) {
    let mut env = BTreeMap::new();
    let mut ignored = Vec::new();
    let unescape = |s: &str| s.replace("$$", "$");
    match svc.get("environment") {
        Some(Value::Object(map)) => {
            for (k, v) in map {
                match v {
                    Value::Null => ignored.push(k.clone()),
                    Value::String(s) => {
                        env.insert(k.clone(), unescape(s));
                    }
                    other => {
                        env.insert(k.clone(), other.to_string());
                    }
                }
            }
        }
        Some(Value::Array(items)) => {
            for item in items.iter().filter_map(Value::as_str) {
                match item.split_once('=') {
                    Some((k, v)) => {
                        env.insert(k.to_string(), unescape(v));
                    }
                    None => ignored.push(item.to_string()),
                }
            }
        }
        _ => {}
    }
    (env, ignored)
}

struct ProjectContainer {
    name: String,
    service: String,
    config_hash: String,
}

fn project_containers(project: &str) -> Result<Vec<ProjectContainer>> {
    let out = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            &format!("label=com.docker.compose.project={project}"),
            "--format",
            "{{.Names}}\t{{.Label \"com.docker.compose.service\"}}\t{{.Label \"com.docker.compose.config-hash\"}}",
        ])
        .stderr(Stdio::null())
        .output()
        .wrap_err("docker ps")?;
    if !out.status.success() {
        bail!("docker ps falló");
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut parts = l.split('\t');
            Some(ProjectContainer {
                name: parts.next()?.to_string(),
                service: parts.next()?.to_string(),
                config_hash: parts.next().unwrap_or_default().to_string(),
            })
        })
        .collect())
}

/// Argumentos de `up`: con `all`, todo el proyecto (compose decide qué recrear);
/// si no, solo esos servicios, recreados aunque su hash no cambie (un secreto
/// nuevo no cambia el hash) y sin tocar sus dependencias.
pub fn up_args(services: &[String], all: bool) -> Vec<String> {
    let mut args: Vec<String> = vec!["up".into(), "-d".into()];
    if !all {
        args.extend(["--no-deps".into(), "--force-recreate".into()]);
        args.extend(services.iter().cloned());
    }
    args
}

/// Lo que haría `up` sin hacerlo (`--dry-run`).
pub fn plan(stack: &Stack, services: &[String], all: bool) -> Result<Vec<String>> {
    let mut args = up_args(services, all);
    args.push("--dry-run".into());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, stderr) = compose_output(stack, &refs)?;
    Ok(stdout
        .lines()
        .chain(stderr.lines())
        .map(compose_error)
        .map(|l| {
            l.trim()
                .trim_start_matches("DRY-RUN MODE -")
                .trim()
                .to_string()
        })
        .filter(|l| {
            // Solo las acciones; `Recreated`/`Started` repiten lo mismo con nombres temporales.
            let last = l.rsplit(' ').next().unwrap_or_default();
            matches!(
                last,
                "Recreate"
                    | "Create"
                    | "Creating"
                    | "Stop"
                    | "Stopping"
                    | "Remove"
                    | "Removing"
                    | "Start"
            ) || l.starts_with("WARN")
                || l.contains("orphan")
        })
        .collect())
}

/// Corre `up` con la salida en la terminal.
pub fn apply(stack: &Stack, services: &[String], all: bool) -> Result<()> {
    let status = compose(stack, true)?
        .args(up_args(services, all))
        .status()
        .wrap_err("no se pudo ejecutar docker compose")?;
    if !status.success() {
        bail!("docker compose up terminó con {status}");
    }
    Ok(())
}

/// Nombre de proyecto por defecto: el que ya usan los contenedores de la carpeta
/// (Portainer y compose ponen la ruta en un label) o, si no hay, el de la carpeta.
pub fn guess_project(dir: &Path) -> String {
    let wanted = canonical(dir);
    let found = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--format",
            "{{.Label \"com.docker.compose.project\"}}\t{{.Label \"com.docker.compose.project.working_dir\"}}",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout).lines().find_map(|l| {
                let (project, wd) = l.split_once('\t')?;
                (!project.is_empty() && canonical(Path::new(wd)) == wanted)
                    .then(|| project.to_string())
            })
        });
    found.unwrap_or_else(|| {
        dir.file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    })
}

pub fn container_count(project: &str) -> usize {
    project_containers(project).map(|c| c.len()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Secretos de archivo
// ---------------------------------------------------------------------------

pub fn read_secret(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).wrap_err_with(|| format!("no se pudo leer {}", path.display())),
    }
}

/// Tamaño en bytes sin leer el contenido; `None` si no existe.
pub fn secret_size(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

/// Escribe el secreto sin salto de línea final (se lee entero). Un archivo nuevo
/// queda 0644 para que un contenedor que no corre como root pueda leerlo
/// (compose lo monta tal cual): lo protege la carpeta, que se crea 0700. Un
/// archivo existente conserva sus permisos.
pub fn write_secret(path: &Path, value: &str) -> Result<()> {
    if value.contains('\0') {
        bail!("el secreto no puede tener bytes nulos");
    }
    envfile::replace_file(path, value, 0o644)
}

/// Aviso si otros usuarios del servidor pueden leer el archivo de un secreto.
pub fn secret_permission_warning(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = path.parent()?;
        let dir_open = fs::metadata(dir).ok()?.permissions().mode() & 0o001 != 0;
        let file_readable = fs::metadata(path).ok()?.permissions().mode() & 0o004 != 0;
        if dir_open && file_readable {
            return Some(format!(
                "{} deja entrar a otros usuarios del servidor y el secreto es legible: \
                 chmod 700 a la carpeta (o 600 al archivo si el contenedor corre como root)",
                dir.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    None
}

// ---------------------------------------------------------------------------
// Salida de la CLI
// ---------------------------------------------------------------------------

pub fn print_env(stack: &Stack, reveal: bool) -> Result<()> {
    let path = env_path(stack);
    let env = load_env(&path)?;
    let model = model(stack).ok();
    println!("{}", path.display());
    let vars = env.vars();
    if vars.is_empty() {
        println!("  (sin variables)");
    }
    let width = vars.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (key, value) in &vars {
        let shown = if reveal {
            value.clone()
        } else {
            envfile::masked(key, value)
        };
        let used = model
            .as_ref()
            .map(|m| m.used_by(key))
            .filter(|u| !u.is_empty())
            .map(|u| format!("   ← {u}"))
            .unwrap_or_default();
        println!("  {key:<width$}  {shown}{used}");
    }
    for warning in env.warnings() {
        println!("  aviso: {warning}");
    }
    Ok(())
}

/// `stack check`: qué falta, qué sobra y quién usa qué. `false` si falta algo.
pub fn print_check(stack: &Stack) -> Result<bool> {
    let env = load_env(&env_path(stack))?;
    let model = model(stack)?;
    println!(
        "{} — servicios: {}",
        compose_files_label(stack)?,
        model.services.join(", ")
    );
    let missing = model.missing(&env);
    let unused = model.unused(&env);
    let width = model.refs.keys().map(String::len).max().unwrap_or(0);
    println!("\nvariables del yml:");
    for (key, var) in &model.refs {
        let state = match env.get(key) {
            Some(_) => "ok",
            None if var.required => "FALTA (compose no arranca)",
            None if var.needs_value => "FALTA (queda vacía)",
            None => "usa el default",
        };
        let services: Vec<&str> = var.services.iter().map(String::as_str).collect();
        println!("  {key:<width$}  {state:<26}  {}", services.join(", "));
    }
    if !model.env_file_services.is_empty() {
        println!(
            "\ncargan el .env entero (env_file): {}",
            model.env_file_services.join(", ")
        );
    }
    if !unused.is_empty() {
        println!("\nen el .env sin uso: {}", unused.join(", "));
    }
    let extension_only = model.only_in_extensions();
    if !extension_only.is_empty() {
        println!(
            "\nsolo las usan bloques x-* (no las borres del .env sin quitar antes el bloque del yml, \
             si ningún servicio lo fusiona): {}",
            extension_only.join(", ")
        );
    }
    if !model.secrets.is_empty() {
        println!("\nsecretos de archivo:");
        for s in &model.secrets {
            let state = match secret_size(&s.file) {
                Some(0) => "VACÍO".to_string(),
                Some(bytes) => format!("{bytes} bytes"),
                None => "FALTA EL ARCHIVO".to_string(),
            };
            println!(
                "  {}  {state}  {}  ← {}",
                s.name,
                s.file.display(),
                s.services.join(", ")
            );
        }
    }
    match validate(stack) {
        Ok(warnings) => {
            for w in warnings {
                println!("\naviso de compose: {w}");
            }
            for w in database_warnings(stack).unwrap_or_default() {
                println!("\naviso: {w}");
            }
        }
        Err(e) => {
            println!("\nerror de compose: {e:#}");
            return Ok(false);
        }
    }
    Ok(missing.is_empty())
}

pub fn print_status(stack: &Stack) -> Result<()> {
    for state in status(stack)? {
        let (ok, line) = state.line();
        println!("{} {line}", if ok { "✓" } else { "!" });
    }
    Ok(())
}

pub fn print_secrets(stack: &Stack) -> Result<()> {
    let model = model(stack)?;
    if model.secrets.is_empty() {
        println!("el yml no declara secretos de archivo (secrets: <nombre>: file: ...)");
    }
    for s in &model.secrets {
        let state = match secret_size(&s.file) {
            Some(0) => "vacío".to_string(),
            Some(bytes) => format!("•••••• ({bytes} bytes)"),
            None => "falta el archivo".to_string(),
        };
        println!(
            "  {}  {state}  {}  ← {}",
            s.name,
            s.file.display(),
            if s.services.is_empty() {
                "ningún servicio".to_string()
            } else {
                s.services.join(", ")
            }
        );
    }
    Ok(())
}

pub fn report_saved(stack: &Stack, what: &str, changes: &Diff, warnings: &[String]) {
    println!("{what}: {}", changes.summary());
    for w in warnings {
        println!("aviso: {w}");
    }
    if !changes.is_empty() {
        println!(
            "sin aplicar: `hostingctl stack apply {}` recrea los servicios afectados",
            stack.name
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detected_compose_files_need_one_set_that_exists() {
        let dir = std::env::temp_dir().join(format!("stackfiles-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("compose.yml"), dir.join("limits.yml"));
        fs::write(&a, "").unwrap();
        fs::write(&b, "").unwrap();
        let set = format!("{},{}", a.display(), b.display());
        assert_eq!(usable_config_files(&[&set]), vec![a.clone(), b.clone()]);
        // Contenedores creados con juegos distintos: no se adivina.
        let other = a.display().to_string();
        assert!(usable_config_files(&[&set, &other]).is_empty());
        // Un archivo que ya no existe (Portainer lo borró): tampoco.
        let gone = format!("{},{}", a.display(), dir.join("nope.yml").display());
        assert!(usable_config_files(&[&gone]).is_empty());
        assert!(usable_config_files(&[]).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dotenv_parses_quotes_comments_export_and_multiline() {
        let text = "# c\nA='a$b \"c\" \\n'\nB=\"x\\$y \\\"q\\\" it's \\\\ end\"\nC=plain value # comment\nD=no#comment\nexport E=exp\nF='multi\nline'\nG=$A-x\n";
        let env = DotEnv::parse(text).unwrap();
        assert_eq!(env.get("A"), Some("a$b \"c\" \\n"));
        assert_eq!(env.get("B"), Some("x$y \"q\" it's \\ end"));
        assert_eq!(env.get("C"), Some("plain value"));
        assert_eq!(env.get("D"), Some("no#comment"));
        assert_eq!(env.get("E"), Some("exp"));
        assert_eq!(env.get("F"), Some("multi\nline"));
        assert_eq!(env.render(), text);
        assert_eq!(
            env.warnings(),
            vec!["G: tiene '$' sin comillas simples; compose lo interpola".to_string()]
        );
        assert!(DotEnv::parse("A=\"open\n").is_err());
        assert!(DotEnv::parse("NOEQUALS\n").is_err());
    }

    #[test]
    fn dotenv_set_quotes_so_the_value_stays_literal() {
        let mut env = DotEnv::parse("# keep\nA=1\nB=2\nA=3\n").unwrap();
        env.set("A", "plain-value_1.2:3@x").unwrap();
        env.set("S", "has space $HOME #x").unwrap();
        env.set("Q", "it's \"$x\" \\").unwrap();
        assert_eq!(
            env.render(),
            "# keep\nA=plain-value_1.2:3@x\nB=2\nS='has space $HOME #x'\nQ=\"it's \\\"\\$x\\\" \\\\\"\n"
        );
        let reparsed = DotEnv::parse(&env.render()).unwrap();
        assert_eq!(reparsed.get("S"), Some("has space $HOME #x"));
        assert_eq!(reparsed.get("Q"), Some("it's \"$x\" \\"));
        assert!(env.set("BAD", "a\nb").is_err());
        assert!(env.unset("B"));
    }

    #[test]
    fn scans_placeholders_with_defaults_required_and_escapes() {
        let mut refs = Vec::new();
        scan_refs(
            "${A} $B ${C:-x} ${D-y} ${E:?err} ${F+z} $$G ${H:-${I}} $1 ${J:?}",
            &mut refs,
        );
        assert_eq!(
            refs,
            vec![
                ("A".into(), RefKind::Plain),
                ("B".into(), RefKind::Plain),
                ("C".into(), RefKind::Default),
                ("D".into(), RefKind::Default),
                ("E".into(), RefKind::Required),
                ("F".into(), RefKind::Alternative),
                ("H".into(), RefKind::Default),
                ("I".into(), RefKind::Plain),
                ("J".into(), RefKind::Required),
            ]
        );
    }

    fn sample_config() -> Value {
        serde_json::json!({
            "name": "efact",
            "secrets": {"db_pass": {"file": "/s/secrets/db_pass.txt", "name": "efact_db_pass"}},
            "volumes": {"data": {"name": "${VOLUME_NAME:-efact_data}"}},
            "x-common": {"image": "${IGNORED}"},
            "services": {
                "db": {
                    "environment": {
                        "MARIADB_ROOT_PASSWORD": "${DB_ROOT_PASSWORD:?falta}",
                        "MARIADB_DATABASE": "${DB_NAME:-efact}",
                        "TZ": "America/Lima"
                    },
                    "image": "mariadb:${DB_TAG}",
                    "secrets": [{"source": "db_pass", "target": "/run/secrets/db_pass"}]
                },
                "redis": {
                    "command": "redis-server --requirepass $REDIS_PASSWORD",
                    "env_file": [{"path": "/s/other.env", "required": true}]
                },
                "otel": {"environment": ["ENDPOINT=${OTEL_ENDPOINT}", "PASSTHRU", "COST=$$5"]}
            }
        })
    }

    #[test]
    fn model_maps_vars_to_services_and_finds_missing_and_unused() {
        let model = Model::from_json(&sample_config(), Path::new("/s/.env"));
        assert_eq!(model.services, vec!["db", "otel", "redis"]);
        assert_eq!(model.used_by("REDIS_PASSWORD"), "redis");
        assert_eq!(model.used_by("VOLUME_NAME"), "(global)");
        assert!(model.refs["DB_ROOT_PASSWORD"].required);
        assert!(!model.refs["DB_NAME"].needs_value);
        assert_eq!(model.used_by("IGNORED"), "x-common");
        assert_eq!(model.only_in_extensions(), vec!["IGNORED"]);
        assert!(model.env_file_services.is_empty());
        assert_eq!(
            model.secrets,
            vec![SecretFile {
                name: "db_pass".into(),
                file: "/s/secrets/db_pass.txt".into(),
                services: vec!["db".into()],
            }]
        );
        let env = DotEnv::parse("DB_ROOT_PASSWORD=x\nREDIS_PASSWORD=y\nOLD=1\n").unwrap();
        assert_eq!(
            model.missing(&env),
            vec!["DB_TAG", "IGNORED", "OTEL_ENDPOINT"]
        );
        assert_eq!(model.unused(&env), vec!["OLD"]);
    }

    #[test]
    fn vars_used_only_by_an_extension_are_not_unused() {
        let model = Model::from_json(&sample_config(), Path::new("/s/.env"));
        let env = DotEnv::parse("IGNORED=1\n").unwrap();
        assert!(model.unused(&env).is_empty());
    }

    #[test]
    fn databases_without_enough_grace_are_flagged() {
        let config = serde_json::json!({"services": {
            "db": {"image": "mariadb:11.4"},
            "pg": {"image": "docker.io/library/postgres:17@sha256:abc", "stop_grace_period": "2m0s"},
            "short": {"image": "mysql:8", "stop_grace_period": "10s"},
            "redis": {"image": "redis:8-alpine"},
            "built": {"build": "."}
        }});
        let warnings = grace_warnings(&config);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].starts_with("db (mariadb): sin stop_grace_period"));
        assert!(warnings[1].starts_with("short (mysql): stop_grace_period 10s"));
    }

    #[test]
    fn compose_durations() {
        assert_eq!(duration_secs("2m"), Some(120));
        assert_eq!(duration_secs("2m0s"), Some(120));
        assert_eq!(duration_secs("1m30s"), Some(90));
        assert_eq!(duration_secs("1h"), Some(3600));
        assert_eq!(duration_secs("500ms"), Some(0));
        assert_eq!(duration_secs("45"), Some(45));
        assert_eq!(duration_secs("soon"), None);
    }

    #[test]
    fn env_file_with_the_stack_env_uses_every_var() {
        let mut config = sample_config();
        config["services"]["redis"]["env_file"] = serde_json::json!([{"path": "/s/.env"}]);
        let model = Model::from_json(&config, Path::new("/s/.env"));
        assert_eq!(model.env_file_services, vec!["redis"]);
        let env = DotEnv::parse("OLD=1\n").unwrap();
        assert!(model.unused(&env).is_empty());
        assert_eq!(model.used_by("OLD"), "env_file: redis");
        assert_eq!(model.used_by("REDIS_PASSWORD"), "redis · env_file: redis");
    }

    #[test]
    fn expected_env_unescapes_and_skips_passthrough() {
        let svc = serde_json::json!({"environment": {"A": "x$$y", "B": null, "C": 5}});
        let (env, ignored) = expected_env(&svc);
        assert_eq!(env["A"], "x$y");
        assert_eq!(env["C"], "5");
        assert_eq!(ignored, vec!["B"]);
        let svc = serde_json::json!({"environment": ["A=1", "PASS"]});
        let (env, ignored) = expected_env(&svc);
        assert_eq!(env["A"], "1");
        assert_eq!(ignored, vec!["PASS"]);
    }

    #[test]
    fn up_targets_pending_services_or_everything() {
        assert_eq!(
            up_args(&["db".into(), "redis".into()], false),
            vec!["up", "-d", "--no-deps", "--force-recreate", "db", "redis"]
        );
        assert_eq!(up_args(&[], true), vec!["up", "-d"]);
    }

    #[test]
    fn secrets_are_written_without_newline_and_keep_history() {
        let dir = std::env::temp_dir().join(format!("hostingctl-secret-{}", uuid::Uuid::new_v4()));
        let path = dir.join("secrets/db_pass.txt");
        write_secret(&path, "uno").unwrap();
        write_secret(&path, "dos").unwrap();
        assert_eq!(read_secret(&path).unwrap().as_deref(), Some("dos"));
        assert_eq!(secret_size(&path), Some(3));
        assert_eq!(secret_size(&dir.join("nope")), None);
        assert_eq!(envfile::history(&path).unwrap().len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o644);
            assert_eq!(mode(&dir.join("secrets")), 0o700);
            assert!(secret_permission_warning(&path).is_none());
            fs::set_permissions(dir.join("secrets"), fs::Permissions::from_mode(0o755)).unwrap();
            assert!(secret_permission_warning(&path).is_some());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            write_secret(&path, "tres").unwrap();
            assert_eq!(mode(&path), 0o600);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
