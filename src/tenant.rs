//! Clientes externos (`client tenant <slug>`): su código corre en el mismo
//! servidor que el de otros, así que cada app suya va en una red propia a la
//! que solo se suma Caddy, con límites y sin privilegios nuevos. Vale para
//! todas sus apps, actuales y futuras; no hay nada que aprobar app por app.

use std::{net::Ipv4Addr, process::Command};

use color_eyre::eyre::{Context, Result, bail, eyre};

use crate::{
    config::Config,
    store::{App, Store},
};

/// De aquí salen las redes `/27`: el reparto por defecto de Docker se agota
/// con unas treinta redes.
const POOL: Ipv4Addr = Ipv4Addr::new(10, 210, 0, 0);
const POOL_PREFIX: u32 = 16;
const SUBNET_PREFIX: u32 = 27;

/// Límites de una app cuando su deploy no dice otros.
const MEMORY: &str = "512m";
const CPUS: &str = "2";
const PIDS: &str = "512";

/// Red propia de la app. El prefijo `zz_` la ordena al final: Docker elige la
/// puerta de enlace de Caddy por nombre, y así conectarlo no la cambia.
pub fn network(app: &App) -> String {
    format!("zz_app_{}_{}", app.client_slug, app.slug)
}

pub fn is_tenant(store: &Store, app: &App) -> Result<bool> {
    store.client_is_tenant(&app.client_slug)
}

/// Banderas de `docker run` que encierran el contenedor de un cliente.
pub fn hardening(memory_set: bool, cpus_set: bool) -> Vec<String> {
    let mut args = vec![
        "--security-opt",
        "no-new-privileges",
        "--cap-drop",
        "NET_RAW",
        "--pids-limit",
        PIDS,
    ];
    if !memory_set {
        args.extend(["--memory", MEMORY]);
    }
    if !cpus_set {
        args.extend(["--cpus", CPUS]);
    }
    args.into_iter().map(String::from).collect()
}

/// Crea la red de la app si falta y suma a Caddy. Se puede repetir.
pub fn ensure_network(cfg: &Config, app: &App) -> Result<()> {
    let name = network(app);
    if docker_out(&["network", "inspect", &name]).is_err() {
        create(&name)?;
    }
    let attached = docker_out(&[
        "network",
        "inspect",
        "--format",
        "{{range .Containers}}{{.Name}} {{end}}",
        &name,
    ])?;
    if !attached
        .split_whitespace()
        .any(|c| c == cfg.caddy_container)
    {
        docker_out(&["network", "connect", &name, &cfg.caddy_container])
            .wrap_err_with(|| format!("no se pudo conectar Caddy a {name}"))?;
    }
    Ok(())
}

/// Vuelve a sumar a Caddy a las redes de las apps que ya corren aisladas: si
/// se recrea su contenedor, pierde las conexiones hechas a mano.
pub fn repair(cfg: &Config, store: &Store) -> Result<()> {
    for app in store.list_apps()? {
        if is_tenant(store, &app)? && docker_out(&["network", "inspect", &network(&app)]).is_ok() {
            ensure_network(cfg, &app)?;
        }
    }
    Ok(())
}

fn create(name: &str) -> Result<()> {
    let ids = docker_out(&["network", "ls", "--quiet"])?;
    let mut inspect = vec![
        "network",
        "inspect",
        "--format",
        "{{range .IPAM.Config}}{{.Subnet}} {{end}}",
    ];
    inspect.extend(ids.split_whitespace());
    let used = docker_out(&inspect)?;
    let subnet = free_subnet(used.split_whitespace())
        .ok_or_else(|| eyre!("no quedan subredes libres para apps de clientes"))?;
    docker_out(&["network", "create", "--subnet", &subnet, name])?;
    Ok(())
}

/// Primera `/27` del rango que no se solapa con ninguna en uso.
fn free_subnet<'a>(used: impl Iterator<Item = &'a str>) -> Option<String> {
    let used: Vec<(u32, u32)> = used.filter_map(range).collect();
    let size = 1u32 << (32 - SUBNET_PREFIX);
    let start = u32::from(POOL);
    (0..1u32 << (SUBNET_PREFIX - POOL_PREFIX))
        .map(|i| start + i * size)
        .find(|first| {
            let last = first + size - 1;
            used.iter().all(|(a, b)| last < *a || *first > *b)
        })
        .map(|first| format!("{}/{SUBNET_PREFIX}", Ipv4Addr::from(first)))
}

fn range(cidr: &str) -> Option<(u32, u32)> {
    let (ip, prefix) = cidr.split_once('/')?;
    let ip = u32::from(ip.parse::<Ipv4Addr>().ok()?);
    let prefix: u32 = prefix.parse().ok()?;
    let host = u32::MAX.checked_shr(prefix).unwrap_or(0);
    Some((ip & !host, ip | host))
}

fn docker_out(args: &[&str]) -> Result<String> {
    let out = Command::new("docker").args(args).output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_free_subnet_skips_the_ones_in_use() {
        assert_eq!(free_subnet([].into_iter()).unwrap(), "10.210.0.0/27");
        assert_eq!(
            free_subnet(["10.210.0.0/27", "172.18.0.0/16"].into_iter()).unwrap(),
            "10.210.0.32/27"
        );
        assert_eq!(free_subnet(["10.0.0.0/8"].into_iter()), None);
    }

    #[test]
    fn limits_of_the_deploy_win_over_the_defaults() {
        let own = hardening(true, true);
        assert!(!own.iter().any(|a| a == "--memory" || a == "--cpus"));
        assert!(hardening(false, false).iter().any(|a| a == "--memory"));
    }
}
