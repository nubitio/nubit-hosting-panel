//! Dominios propios que el dueño de una app agrega desde el portal. Solo entra
//! uno cuyo DNS demuestra que es suyo: un registro TXT con el código de su app.

use std::{collections::BTreeSet, net::Ipv4Addr, process::Command};

use color_eyre::eyre::{Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    caddy,
    config::Config,
    store::{App, Store},
};

/// Bajo qué nombre va el registro TXT.
pub const PREFIX: &str = "_nubit-verify";
const LIMIT: usize = 5;
/// Resolutor por HTTPS: ve lo publicado, no lo que este servidor tenga en caché.
const RESOLVER: &str = "https://cloudflare-dns.com/dns-query";

#[derive(Debug, Serialize, Deserialize)]
pub struct Change {
    pub domain: String,
    #[serde(default)]
    pub remove: bool,
}

/// Lo que el portal muestra: los dominios de la app y qué poner en el DNS.
pub fn status(store: &Store, app: &App) -> Result<Value> {
    let added = store.portal_domains(&app.id)?;
    let others = store
        .list_domain_aliases()?
        .into_iter()
        .filter(|a| a.app_id == app.id && !added.contains(&a.domain))
        .map(|a| a.domain);
    let domains: Vec<Value> = std::iter::once(app.domain.clone())
        .chain(others)
        .map(|domain| json!({ "domain": domain, "removable": false }))
        .chain(
            added
                .iter()
                .map(|domain| json!({ "domain": domain, "removable": true })),
        )
        .collect();
    Ok(json!({
        "list": domains,
        "limit": LIMIT,
        "verifyPrefix": PREFIX,
        "verifyValue": token(app),
        "addresses": public_addresses(),
    }))
}

/// Comprueba lo que se puede saber sin salir a la red.
pub fn check(store: &Store, app: &App, change: &Change) -> Result<()> {
    if !hostname(&change.domain) {
        bail!("escribe solo el dominio, por ejemplo tienda.midominio.com");
    }
    let added = store.portal_domains(&app.id)?;
    if change.remove {
        if !added.contains(&change.domain) {
            bail!("ese dominio no se puede quitar desde el portal");
        }
    } else if added.len() >= LIMIT {
        bail!("la app ya tiene {LIMIT} dominios propios");
    }
    Ok(())
}

pub fn apply(cfg: &Config, store: &Store, app: &App, change: &Change) -> Result<()> {
    check(store, app, change)?;
    let domain = &change.domain;
    if change.remove {
        store.remove_portal_domain(&app.id, domain)?;
        return reload(cfg, store);
    }
    if !published(domain)?.contains(&token(app)) {
        bail!(
            "no encontré el registro TXT {PREFIX}.{domain} con tu código; puede tardar unos minutos"
        );
    }
    store.add_portal_domain(&app.id, domain)?;
    if let Err(err) = reload(cfg, store) {
        store.remove_portal_domain(&app.id, domain)?;
        return Err(err);
    }
    Ok(())
}

fn reload(cfg: &Config, store: &Store) -> Result<()> {
    caddy::apply(
        cfg,
        &store.list_apps()?,
        &store.list_domain_aliases()?,
        true,
    )
}

/// El código de la app. No es secreto: solo sirve a quien manda en el DNS.
fn token(app: &App) -> String {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, app.id.as_bytes());
    let hex: String = digest.as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("nubit-verify={hex}")
}

fn published(domain: &str) -> Result<BTreeSet<String>> {
    let body = ureq::get(&format!("{RESOLVER}?name={PREFIX}.{domain}&type=TXT"))
        .header("Accept", "application/dns-json")
        .call()
        .map_err(|_| eyre!("no pude consultar el DNS; inténtalo de nuevo"))?
        .into_body()
        .read_to_string()?;
    Ok(records(&serde_json::from_str(&body)?))
}

/// Los textos de una respuesta `dns-json`, sin las comillas.
fn records(answer: &Value) -> BTreeSet<String> {
    answer["Answer"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|record| record["type"] == 16)
        .filter_map(|record| record["data"].as_str())
        .map(|data| data.trim_matches('"').to_string())
        .collect()
}

/// Un nombre de host público y nada más: ni esquema, ni puerto, ni comodín.
fn hostname(value: &str) -> bool {
    let labels: Vec<&str> = value.split('.').collect();
    value.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
        && labels
            .last()
            .is_some_and(|l| l.chars().any(|c| c.is_ascii_lowercase()))
}

/// Las IPv4 públicas del servidor, para el registro A.
fn public_addresses() -> Vec<String> {
    let Ok(out) = Command::new("hostname").arg("-I").output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
        .filter(|ip| !internal(*ip))
        .map(|ip| ip.to_string())
        .collect()
}

/// Privadas, locales y 100.64.0.0/10 (la red del túnel).
fn internal(ip: Ipv4Addr) -> bool {
    let tunnel = ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]);
    tunnel || ip.is_private() || ip.is_loopback() || ip.is_link_local()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_public_hostnames_are_accepted() {
        assert!(hostname("tienda.midominio.com.pe") && hostname("xn--peru-8na.pe"));
        for bad in [
            "localhost",
            "https://a.pe",
            "a.pe:80",
            "a.pe/x",
            "*.a.pe",
            "A.pe",
            "10.0.0.1",
            "a..pe",
            "-a.pe",
            "a.pe {",
        ] {
            assert!(!hostname(bad), "{bad}");
        }
    }

    #[test]
    fn txt_answers_are_read_without_quotes() {
        let answer = json!({ "Answer": [
            { "type": 5, "data": "otro.pe." },
            { "type": 16, "data": "\"nubit-verify=abc\"" },
        ]});
        assert_eq!(
            records(&answer),
            BTreeSet::from(["nubit-verify=abc".to_string()])
        );
        assert!(records(&json!({ "Status": 3 })).is_empty());
    }
}
