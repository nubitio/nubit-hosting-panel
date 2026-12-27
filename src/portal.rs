//! Lo que el portal de nubit-control puede ver y hacer con una app de este
//! servidor: estado, logs, reiniciar, volver a la versión anterior y cambiar
//! variables.
//!
//! Decide el servidor, no Control: sin un permiso local (`app portal-allow`)
//! no se lee ni se cambia nada, y solo las variables de ese permiso se ven o se
//! escriben. Los secretos se pueden reemplazar, nunca leer.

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
    deploy, docker, envfile, secrets,
    store::{App, RoleKind, Store},
};

const MAX_LOG_BYTES: usize = 64 * 1024;
const MAX_LOG_LINES: u64 = 500;
const HISTORY: usize = 10;

/// Cambios de variables pedidos desde el portal.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvChanges {
    #[serde(default)]
    pub set: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub unset: Vec<String>,
}

/// La app `cliente/app`, solo si tiene permiso de portal; devuelve también las
/// variables permitidas. Una app sin permiso y una que no existe responden igual.
pub fn allowed(store: &Store, reference: &str) -> Result<(App, Vec<String>)> {
    let denied = || eyre!("`{reference}` no está habilitada para el portal en este servidor");
    let (client, slug) = reference.split_once('/').ok_or_else(denied)?;
    let app = store
        .list_apps()?
        .into_iter()
        .find(|a| a.client_slug == client && a.slug == slug)
        .ok_or_else(denied)?;
    let keys = store.portal_grant(&app.id)?.ok_or_else(denied)?;
    Ok((app, keys))
}

/// Comprueba que los cambios solo tocan variables permitidas y que los valores
/// se pueden guardar. Una referencia a OpenBao no se acepta: la escribiría
/// quien no puede leer el secreto al que apunta.
pub fn check_changes(changes: &EnvChanges, keys: &[String]) -> Result<()> {
    if changes.set.is_empty() && changes.unset.is_empty() {
        bail!("no hay cambios");
    }
    for key in changes.set.keys().chain(&changes.unset) {
        if !keys.contains(key) {
            bail!("`{key}` no se puede cambiar desde el portal");
        }
    }
    for (key, value) in &changes.set {
        envfile::validate_key(key)?;
        envfile::validate_value(key, value)?;
        if secrets::is_ref(value) {
            bail!("{key}: no se admite una referencia a OpenBao");
        }
    }
    Ok(())
}

pub fn status(cfg: &Config, store: &Store, reference: &str) -> Result<Value> {
    let (app, keys) = allowed(store, reference)?;
    let history = store.list_deploys(&app.id, HISTORY)?;
    let image = deploy::current_image(store, &app.id).ok();
    let container = docker::app_container(&app.upstream);
    let (state, started_at) = container.as_deref().map(inspect).unwrap_or_default();
    let roles: Vec<Value> = store
        .list_deploy_roles(&app.id)?
        .iter()
        .filter(|r| matches!(r.kind, RoleKind::Worker))
        .map(|r| {
            let (state, _) = inspect(&deploy::role_container(&app, &r.name));
            json!({ "name": r.name, "state": state })
        })
        .collect();
    let file = envfile::load(&deploy::app_env_file(cfg, &app))?;
    let env: Vec<Value> = keys
        .iter()
        .map(|key| variable(key, file.get(key)))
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
    }))
}

/// Una variable como la ve el portal: el valor solo si no es un secreto.
fn variable(key: &str, value: Option<&str>) -> Value {
    let value = value.filter(|v| !v.is_empty());
    let secret = value.map_or_else(
        || envfile::is_secret(key, ""),
        |v| secrets::is_ref(v) || envfile::is_secret(key, v),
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
pub fn logs(store: &Store, reference: &str, role: Option<&str>, lines: u64) -> Result<Value> {
    let (app, _) = allowed(store, reference)?;
    let container = match role {
        None => docker::app_container(&app.upstream)
            .ok_or_else(|| eyre!("la app no tiene un contenedor"))?,
        Some(name) => {
            let known = store
                .list_deploy_roles(&app.id)?
                .iter()
                .any(|r| r.name == name && matches!(r.kind, RoleKind::Worker));
            if !known {
                bail!("la app no tiene el proceso `{name}`");
            }
            deploy::role_container(&app, name)
        }
    };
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
    let (app, keys) = allowed(store, reference)?;
    check_changes(changes, &keys)?;
    let path = deploy::app_env_file(cfg, &app);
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
        assert!(check_changes(&changes(&[("MONITOR_MARKUP_PEN", "60")], &[]), &keys()).is_ok());
        assert!(check_changes(&changes(&[], &["CULQI_SECRET_KEY"]), &keys()).is_ok());
        assert!(check_changes(&changes(&[("DATABASE_URL", "x")], &[]), &keys()).is_err());
        assert!(check_changes(&changes(&[], &["DATABASE_URL"]), &keys()).is_err());
        assert!(check_changes(&changes(&[], &[]), &keys()).is_err());
    }

    #[test]
    fn a_value_cannot_add_a_line_or_point_at_openbao() {
        let two_lines = changes(&[("MONITOR_MARKUP_PEN", "1\nDATABASE_URL=x")], &[]);
        assert!(check_changes(&two_lines, &keys()).is_err());
        let reference = changes(&[("CULQI_SECRET_KEY", "openbao:servers/ops/x#y")], &[]);
        assert!(check_changes(&reference, &keys()).is_err());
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
