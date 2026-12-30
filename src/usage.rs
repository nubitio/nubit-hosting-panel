//! Cuánto usa cada app que ve el portal: memoria y CPU de sus contenedores,
//! tomadas cada pocos minutos para poder decir también el máximo de la semana.

use std::process::Command;

use chrono::{Duration, Utc};
use color_eyre::eyre::{Result, bail};
use serde_json::{Value, json};

use crate::{
    deploy, docker,
    store::{App, RoleKind, Store},
};

/// Cada cuánto toma muestras el agente.
pub const EVERY: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const PEAK_DAYS: i64 = 7;
const KEEP_DAYS: i64 = 30;
/// Cerca del límite: tres muestras seguidas sobre esta parte de la memoria.
const HIGH_MEMORY: f64 = 0.9;
const HIGH_WINDOW_MINUTES: i64 = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub memory: u64,
    pub limit: u64,
    pub cpu: f64,
}

/// Los contenedores de la app, con el nombre que ve el cliente.
fn containers(store: &Store, app: &App) -> Result<Vec<(String, String)>> {
    let mut all = Vec::new();
    if let Some(web) = docker::app_container(&app.upstream) {
        all.push(("web".to_string(), web));
    }
    for role in store.list_deploy_roles(&app.id)? {
        if matches!(role.kind, RoleKind::Worker) {
            let container = deploy::role_container(app, &role.name);
            all.push((role.name, container));
        }
    }
    for service in store.app_services(&app.id)? {
        all.push((service.kind, service.container));
    }
    Ok(all)
}

/// Guarda una muestra de cada app visible en el portal y olvida las viejas.
pub fn sample(store: &Store) -> Result<()> {
    let out = Command::new("docker")
        .args([
            "stats",
            "--no-stream",
            "--format",
            "{{.Name}}|{{.CPUPerc}}|{{.MemUsage}}",
        ])
        .output()?;
    if !out.status.success() {
        bail!(
            "docker stats: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let running = String::from_utf8_lossy(&out.stdout);
    let now = Utc::now();
    for app in portal_apps(store)? {
        for (process, container) in containers(store, &app)? {
            if let Some(sample) = find(&running, &container) {
                store.put_usage(&app.id, &process, now, &sample)?;
            }
        }
    }
    store.prune_usage(now - Duration::days(KEEP_DAYS))
}

/// Cómo está cada app del portal, para que Control pueda avisar a su dueño:
/// qué procesos no corren, cuáles están al borde de su memoria y cómo terminó la última publicación.
pub fn health(store: &Store) -> Result<Vec<Value>> {
    let mut apps = Vec::new();
    for app in portal_apps(store)? {
        let stopped: Vec<String> = containers(store, &app)?
            .into_iter()
            .filter(|(_, container)| !running(container))
            .map(|(process, _)| process)
            .collect();
        let deploy = store.list_deploys(&app.id, 1)?.into_iter().next();
        apps.push(json!({
            "ref": format!("{}/{}", app.client_slug, app.slug),
            "stopped": stopped,
            "memory_high": store.memory_above(
                &app.id,
                Utc::now() - Duration::minutes(HIGH_WINDOW_MINUTES),
                HIGH_MEMORY,
            )?,
            "deploy": deploy.map(|d| json!({
                "at": d.started_at.to_rfc3339(),
                "status": d.status,
            })),
        }));
    }
    Ok(apps)
}

/// Las apps que alguien ve en el portal y que ya se publicaron alguna vez.
fn portal_apps(store: &Store) -> Result<Vec<App>> {
    let mut apps = Vec::new();
    for app in store.list_apps()? {
        if (store.client_is_tenant(&app.client_slug)? || store.portal_grant(&app.id)?.is_some())
            && !store.list_deploys(&app.id, 1)?.is_empty()
        {
            apps.push(app);
        }
    }
    Ok(apps)
}

fn running(container: &str) -> bool {
    Command::new("docker")
        .args(["inspect", "--format", "{{.State.Running}}", container])
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
}

/// Última muestra y máximo de la semana de cada proceso de la app.
pub fn summary(store: &Store, app: &App) -> Result<Vec<(String, Sample, u64)>> {
    store.usage_since(&app.id, Utc::now() - Duration::days(PEAK_DAYS))
}

fn find(stats: &str, container: &str) -> Option<Sample> {
    stats.lines().find_map(|line| {
        let mut parts = line.split('|');
        if parts.next()? != container {
            return None;
        }
        let cpu = parts.next()?.trim_end_matches('%').parse().ok()?;
        let (used, limit) = parts.next()?.split_once(" / ")?;
        Some(Sample {
            memory: bytes(used)?,
            limit: bytes(limit)?,
            cpu,
        })
    })
}

/// `946.8MiB`, `1.25GiB`, `456KiB` o `0B`.
fn bytes(text: &str) -> Option<u64> {
    let split = text.find(|c: char| c.is_ascii_alphabetic())?;
    let value: f64 = text[..split].trim().parse().ok()?;
    let unit = match &text[split..] {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((value * unit) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_is_read_from_docker_stats() {
        let stats = "other|1.00%|1MiB / 2MiB\nacme_shop_blue|12.50%|946.5MiB / 1.25GiB\n";
        let sample = find(stats, "acme_shop_blue").unwrap();
        assert_eq!(sample.memory, 946 * 1024 * 1024 + 512 * 1024);
        assert_eq!(sample.limit, 1280 * 1024 * 1024);
        assert_eq!(sample.cpu, 12.5);
        assert_eq!(find(stats, "acme_shop_green"), None);
    }
}
