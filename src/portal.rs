//! Lo que el portal de nubit-control puede ver y hacer con una app de este
//! servidor: estado, logs, reiniciar, volver a la versión anterior y cambiar
//! variables.
//!
//! Decide el servidor, no Control. Las apps de un cliente externo (`client
//! tenant`) se operan enteras: todas sus variables y comandos dentro de sus
//! propios contenedores (ya corre ahí cualquier código con un push). El resto
//! necesita un permiso local (`app portal-allow`) y solo ve esas variables.
//! Los secretos se pueden reemplazar, nunca leer.

use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
};

use color_eyre::eyre::{Context, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    config::Config,
    deploy, docker, domains, envfile, restore, secrets, services,
    store::{App, RoleKind, Store},
    tenant, usage,
};

const MAX_LOG_BYTES: usize = 64 * 1024;
const MAX_LOG_LINES: u64 = 500;
const HISTORY: usize = 10;
const MAX_COMMAND_BYTES: usize = 4000;
/// Lo que puede durar un comando del portal dentro del contenedor.
const COMMAND_SECONDS: &str = "600";

/// Qué puede hacer el portal con una app.
pub struct Access {
    pub app: App,
    /// Cliente externo: variables libres y consola.
    pub tenant: bool,
    /// Variables que el portal ve; si no es `tenant`, las únicas que cambia.
    pub keys: Vec<String>,
    /// Apuntan a OpenBao: las administra la plataforma.
    pub locked: Vec<String>,
}

/// Comando pedido desde la consola del portal.
/// Respaldos que se ofrecen para restaurar.
const RESTORE_POINTS: usize = 14;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exec {
    #[serde(default)]
    pub role: Option<String>,
    pub command: String,
}

/// Cambios de variables pedidos desde el portal.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvChanges {
    #[serde(default)]
    pub set: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub unset: Vec<String>,
}

/// La app `cliente/app`, solo si el portal puede operarla. Una app sin permiso
/// y una que no existe responden igual.
pub fn allowed(cfg: &Config, store: &Store, reference: &str) -> Result<Access> {
    let denied = || eyre!("`{reference}` no está habilitada para el portal en este servidor");
    let (client, slug) = reference.split_once('/').ok_or_else(denied)?;
    let app = store
        .list_apps()?
        .into_iter()
        .find(|a| a.client_slug == client && a.slug == slug)
        .ok_or_else(denied)?;
    let file = envfile::load(&deploy::app_env_file(cfg, &app))?;
    let tenant = tenant::is_tenant(store, &app)? && store.deploy_target(&app.id)?.is_some();
    let keys = if tenant {
        file.keys().into_iter().map(String::from).collect()
    } else {
        store.portal_grant(&app.id)?.ok_or_else(denied)?
    };
    let provided: Vec<String> = store
        .app_services(&app.id)?
        .into_iter()
        .filter_map(|s| s.env_key)
        .collect();
    let locked = keys
        .iter()
        .filter(|k| provided.contains(k) || file.get(k).is_some_and(secrets::is_ref))
        .cloned()
        .collect();
    Ok(Access {
        app,
        tenant,
        keys,
        locked,
    })
}

/// Comprueba que los cambios solo tocan variables permitidas y que los valores
/// se pueden guardar. Una referencia a OpenBao no se acepta ni se pisa.
pub fn check_changes(changes: &EnvChanges, access: &Access) -> Result<()> {
    if changes.set.is_empty() && changes.unset.is_empty() {
        bail!("no hay cambios");
    }
    for key in changes.set.keys().chain(&changes.unset) {
        if access.locked.contains(key) || (!access.tenant && !access.keys.contains(key)) {
            bail!("`{key}` no se puede cambiar desde el portal");
        }
        envfile::validate_key(key)?;
    }
    for (key, value) in &changes.set {
        envfile::validate_value(key, value)?;
        if secrets::is_ref(value) {
            bail!("{key}: no se admite una referencia a OpenBao");
        }
    }
    Ok(())
}

/// El contenedor web o el de un worker (`role`).
fn container(store: &Store, app: &App, role: Option<&str>) -> Result<String> {
    let Some(name) = role else {
        return docker::app_container(&app.upstream)
            .ok_or_else(|| eyre!("la app no tiene un contenedor"));
    };
    let known = store
        .list_deploy_roles(&app.id)?
        .iter()
        .any(|r| r.name == name && matches!(r.kind, RoleKind::Worker));
    if !known {
        bail!("la app no tiene el proceso `{name}`");
    }
    Ok(deploy::role_container(app, name))
}

/// Corre un comando dentro del contenedor de la app, con la salida en la del
/// proceso, y devuelve su código de salida.
pub fn exec(cfg: &Config, store: &Store, reference: &str, request: &Exec) -> Result<i32> {
    let access = allowed(cfg, store, reference)?;
    check_command(&access, request)?;
    let container = container(store, &access.app, request.role.as_deref())?;
    // El límite se pone dentro: matar a `docker exec` no mata lo que corre.
    let script = format!(
        "if command -v timeout >/dev/null 2>&1; then exec timeout -s KILL {COMMAND_SECONDS} sh -c \"$0\"; else exec sh -c \"$0\"; fi"
    );
    let status = Command::new("docker")
        .args(["exec", &container, "sh", "-c", &script, &request.command])
        .stdin(Stdio::null())
        .status()
        .wrap_err("docker exec")?;
    Ok(status.code().unwrap_or(1))
}

/// Solo el dueño de una app de cliente externo descarga sus datos.
pub fn check_download(access: &Access, store: &Store, kind: &str) -> Result<()> {
    if !access.tenant || store.app_service(&access.app.id, kind)?.is_none() {
        bail!("no hay nada que descargar");
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub struct Restore {
    pub service: String,
    /// La fecha de un respaldo, o `previous`.
    pub at: String,
}

/// Solo el dueño de una app de cliente externo pisa sus datos.
pub fn check_restore(access: &Access, store: &Store, request: &Restore) -> Result<()> {
    check_download_access(access, store, &request.service)?;
    if request.at != restore::PREVIOUS
        && store
            .app_backup(&access.app.id, &request.service, &request.at)?
            .is_none()
    {
        bail!("ese respaldo no existe");
    }
    Ok(())
}

fn check_download_access(access: &Access, store: &Store, kind: &str) -> Result<()> {
    if !access.tenant || store.app_service(&access.app.id, kind)?.is_none() {
        bail!("esta app no tiene ese servicio en el portal");
    }
    Ok(())
}

/// Los dominios propios son de clientes externos.
pub fn check_domain(access: &Access, store: &Store, change: &domains::Change) -> Result<()> {
    if !access.tenant {
        bail!("esta app no gestiona dominios en el portal");
    }
    domains::check(store, &access.app, change)
}

pub fn check_command(access: &Access, request: &Exec) -> Result<()> {
    if !access.tenant {
        bail!("esta app no tiene consola en el portal");
    }
    let command = request.command.trim();
    if command.is_empty() || command.len() > MAX_COMMAND_BYTES || command.contains('\0') {
        bail!("comando vacío o demasiado largo");
    }
    Ok(())
}

pub fn status(cfg: &Config, store: &Store, reference: &str) -> Result<Value> {
    let access = allowed(cfg, store, reference)?;
    let app = &access.app;
    let history = store.list_deploys(&app.id, HISTORY)?;
    let image = deploy::current_image(store, &app.id).ok();
    let container = docker::app_container(&app.upstream);
    let (state, started_at) = container.as_deref().map(inspect).unwrap_or_default();
    let roles: Vec<Value> = store
        .list_deploy_roles(&app.id)?
        .iter()
        .filter(|r| matches!(r.kind, RoleKind::Worker))
        .map(|r| {
            let (state, _) = inspect(&deploy::role_container(app, &r.name));
            json!({ "name": r.name, "state": state })
        })
        .collect();
    let file = envfile::load(&deploy::app_env_file(cfg, app))?;
    let env: Vec<Value> = access
        .keys
        .iter()
        .map(|key| {
            let mut out = variable(key, file.get(key));
            out["locked"] = json!(access.locked.contains(key));
            out
        })
        .collect();
    Ok(json!({
        "domain": app.domain,
        "state": state,
        "startedAt": started_at,
        "image": image,
        "roles": roles,
        "deploys": history.iter().map(|d| json!({
            "at": d.started_at.to_rfc3339(),
            "status": d.status,
            "image": d.image_ref,
            "origin": origin(&d.actor),
        })).collect::<Vec<_>>(),
        "env": env,
        "domains": if access.tenant { Some(domains::status(store, app)?) } else { None },
        "usage": usage::summary(store, app)?
            .iter()
            .map(|(process, now, peak)| json!({
                "process": process,
                "memory": now.memory,
                "memoryLimit": now.limit,
                "memoryPeak": peak,
                "cpu": now.cpu,
            }))
            .collect::<Vec<_>>(),
        // Consola y variables nuevas.
        "console": access.tenant,
        "services": store
            .app_services(&app.id)?
            .iter()
            .map(|s| Ok(json!({
                "restorePoints": store
                    .app_backups(&app.id, &s.kind)?
                    .into_iter()
                    .filter(|(_, path, _)| path.is_file())
                    .take(RESTORE_POINTS)
                    .map(|(at, _, bytes)| json!({ "at": at, "bytes": bytes }))
                    .collect::<Vec<_>>(),
                "restoredAt": store.app_service_restored(&app.id, &s.kind)?,
                "kind": s.kind,
                "lastBackupAt": s.last_backup_at,
                "lastBackupBytes": s.last_backup_bytes,
            })))
            .collect::<Result<Vec<_>>>()?,
        "downloads": access.tenant && services::downloads()?.is_some(),
    }))
}

/// Una variable como la ve el portal: el valor solo si no es un secreto.
fn variable(key: &str, value: Option<&str>) -> Value {
    let value = value.filter(|v| !v.is_empty());
    let secret = value.map_or_else(
        || envfile::is_secret(key, ""),
        |v| secrets::is_ref(v) || envfile::is_secret(key, v) || envfile::value_looks_secret(v),
    );
    json!({
        "key": key,
        "set": value.is_some(),
        // No `secret`: Control borra de los resultados toda clave con ese nombre.
        "hidden": secret,
        "value": value.filter(|_| !secret),
    })
}

/// Quién lanzó un deploy, sin nombres de usuarios del servidor.
fn origin(actor: &str) -> &'static str {
    if actor.starts_with("oidc:") || actor.starts_with("ssh:") {
        "ci"
    } else if actor.starts_with("portal:") {
        "portal"
    } else {
        "operator"
    }
}

fn inspect(container: &str) -> (String, Option<String>) {
    let out = Command::new("docker")
        .args([
            "inspect",
            "--format",
            "{{.State.Status}} {{.State.StartedAt}}",
            container,
        ])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success());
    let Some(out) = out else {
        return ("missing".to_string(), None);
    };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    match text.split_once(' ') {
        Some((state, started)) => (state.to_string(), Some(started.to_string())),
        None => (text, None),
    }
}

/// Las últimas líneas del contenedor web o de un worker (`role`).
pub fn logs(
    cfg: &Config,
    store: &Store,
    reference: &str,
    role: Option<&str>,
    lines: u64,
) -> Result<Value> {
    let access = allowed(cfg, store, reference)?;
    let container = container(store, &access.app, role)?;
    let text = tail(&container, lines.clamp(1, MAX_LOG_LINES))?;
    Ok(json!({ "log": text }))
}

/// `docker logs` con stdout y stderr en el orden en que salieron.
fn tail(container: &str, lines: u64) -> Result<String> {
    let (mut reader, writer) = std::io::pipe()?;
    let mut command = Command::new("docker");
    command
        .args(["logs", "--tail", &lines.to_string(), container])
        .stdout(writer.try_clone()?)
        .stderr(writer);
    let mut child = command.spawn().wrap_err("docker logs")?;
    // El `Command` conserva los extremos de escritura: sin soltarlo no hay EOF.
    drop(command);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    if !child.wait()?.success() {
        bail!("no se pudieron leer los logs");
    }
    let cut = bytes.len().saturating_sub(MAX_LOG_BYTES);
    Ok(String::from_utf8_lossy(&bytes[cut..]).into_owned())
}

/// Guarda los cambios y vuelve a desplegar la imagen actual. Si la versión
/// nueva no arranca, el archivo vuelve a como estaba: la app sigue sirviendo
/// con las variables anteriores.
pub fn apply_env(
    cfg: &Config,
    store: &Store,
    reference: &str,
    changes: &EnvChanges,
    opts: &deploy::Options,
) -> Result<()> {
    let access = allowed(cfg, store, reference)?;
    check_changes(changes, &access)?;
    save_and_redeploy(cfg, store, &access.app, changes, opts)
}

/// Lo que comparten el portal y el admin de Control una vez comprobados los
/// cambios: guardar, desplegar y, si no arranca, dejar el archivo como estaba.
pub(crate) fn save_and_redeploy(
    cfg: &Config,
    store: &Store,
    app: &App,
    changes: &EnvChanges,
    opts: &deploy::Options,
) -> Result<()> {
    let path = deploy::app_env_file(cfg, app);
    let previous = envfile::load(&path)?;
    let mut next = previous.clone();
    for (key, value) in &changes.set {
        next.set(key, value)?;
    }
    for key in &changes.unset {
        next.unset(key);
    }
    let diff = envfile::save(&path, &next)?;
    println!("variables guardadas: {}", diff.summary());
    if let Err(err) = deploy::redeploy(cfg, store, &app.id, opts) {
        // `partial`: la web ya corre con las variables nuevas; no se deshace.
        let failed = store
            .list_deploys(&app.id, 1)?
            .first()
            .is_none_or(|d| d.status != "partial");
        if failed {
            restore(&path, &previous)?;
        }
        return Err(err);
    }
    Ok(())
}

fn restore(path: &Path, previous: &envfile::EnvFile) -> Result<()> {
    envfile::save(path, previous)?;
    println!("las variables anteriores quedaron restauradas");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(tenant: bool) -> Access {
        Access {
            app: App {
                id: "1".into(),
                client_slug: "acme".into(),
                slug: "shop".into(),
                domain: "shop.test".into(),
                upstream: "acme_shop_live:80".into(),
                notes: None,
                created_at: chrono::Utc::now(),
            },
            tenant,
            keys: keys(),
            locked: vec![],
        }
    }

    fn keys() -> Vec<String> {
        vec!["CULQI_SECRET_KEY".into(), "MONITOR_MARKUP_PEN".into()]
    }

    fn changes(set: &[(&str, &str)], unset: &[&str]) -> EnvChanges {
        EnvChanges {
            set: set
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            unset: unset.iter().map(|k| k.to_string()).collect(),
        }
    }

    #[test]
    fn only_granted_variables_can_change() {
        assert!(
            check_changes(
                &changes(&[("MONITOR_MARKUP_PEN", "60")], &[]),
                &access(false)
            )
            .is_ok()
        );
        assert!(check_changes(&changes(&[], &["CULQI_SECRET_KEY"]), &access(false)).is_ok());
        assert!(check_changes(&changes(&[("DATABASE_URL", "x")], &[]), &access(false)).is_err());
        assert!(check_changes(&changes(&[], &["DATABASE_URL"]), &access(false)).is_err());
        assert!(check_changes(&changes(&[], &[]), &access(false)).is_err());
    }

    #[test]
    fn a_value_cannot_add_a_line_or_point_at_openbao() {
        let two_lines = changes(&[("MONITOR_MARKUP_PEN", "1\nDATABASE_URL=x")], &[]);
        assert!(check_changes(&two_lines, &access(false)).is_err());
        let reference = changes(&[("CULQI_SECRET_KEY", "openbao:servers/ops/x#y")], &[]);
        assert!(check_changes(&reference, &access(false)).is_err());
    }

    #[test]
    fn a_tenant_adds_variables_but_not_over_the_platform_ones() {
        let mut mine = access(true);
        assert!(check_changes(&changes(&[("NEW_ONE", "x")], &[]), &mine).is_ok());
        mine.locked = vec!["DATABASE_URL".into()];
        assert!(check_changes(&changes(&[], &["DATABASE_URL"]), &mine).is_err());
    }

    #[test]
    fn only_a_tenant_has_a_console() {
        let request = Exec {
            role: None,
            command: "ls".into(),
        };
        assert!(check_command(&access(true), &request).is_ok());
        assert!(check_command(&access(false), &request).is_err());
    }

    #[test]
    fn secrets_are_never_returned() {
        let secret = variable("CULQI_SECRET_KEY", Some("sk_live_123456789"));
        assert_eq!(secret["value"], Value::Null);
        assert_eq!(secret["set"], true);
        assert_eq!(secret["hidden"], true);
        let plain = variable("MONITOR_MARKUP_PEN", Some("50"));
        assert_eq!(plain["value"], "50");
        assert_eq!(variable("MONITOR_MARKUP_PEN", Some(""))["set"], false);
    }

    #[test]
    fn a_deploy_origin_hides_server_users() {
        assert_eq!(origin("local:master"), "operator");
        assert_eq!(origin("oidc:jorge"), "ci");
        assert_eq!(origin("portal:12"), "portal");
    }
}
