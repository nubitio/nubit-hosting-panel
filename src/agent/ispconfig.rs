//! Perfil `ispconfig`: el agente junto a una instalación de ISPConfig.
//!
//! ISPConfig es el dueño de la configuración del servidor (vhosts, pools,
//! usuarios, bases): su cron la regenera desde `dbispconfig`. El agente nunca
//! escribe ahí. Solo lee `dbispconfig` para saber dónde vive cada sitio y
//! actúa dentro del contenido del sitio.

use std::{
    fs,
    path::{Path, PathBuf},
};

use color_eyre::eyre::{Context, Result, bail, eyre};
use mysql::{OptsBuilder, prelude::Queryable};

pub const DEFAULT_CONFIG_PATH: &str = "/usr/local/ispconfig/server/lib/config.inc.php";
/// Raíz de los sitios que crea ISPConfig.
pub const WWW_ROOT: &str = "/var/www";
/// Donde ISPConfig deja los logs de cada sitio (`<dominio>/error.log`).
pub const HTTPD_LOG_ROOT: &str = "/var/log/ispconfig/httpd";

/// Lo que el agente necesita de `config.inc.php` del servidor de ISPConfig.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IspConfigConf {
    pub db_host: String,
    pub db_port: u16,
    pub db_database: String,
    pub db_user: String,
    pub db_password: String,
    pub server_id: u32,
    pub version: Option<String>,
}

pub fn read_conf(path: &Path) -> Result<IspConfigConf> {
    let raw = fs::read_to_string(path)
        .wrap_err_with(|| format!("leyendo {} (¿es un servidor ISPConfig?)", path.display()))?;
    parse_conf(&raw)
}

/// Lee las asignaciones `$conf['clave'] = 'valor';` y `define('ISPC_APP_VERSION', '…')`.
pub fn parse_conf(raw: &str) -> Result<IspConfigConf> {
    let value = |key: &str| conf_value(raw, key);
    let required =
        |key: &str| value(key).ok_or_else(|| eyre!("config.inc.php no define $conf['{key}']"));
    let server_id = required("server_id")?
        .parse()
        .map_err(|_| eyre!("$conf['server_id'] no es un número"))?;
    let db_port = match value("db_port") {
        Some(port) if !port.is_empty() => port
            .parse()
            .map_err(|_| eyre!("$conf['db_port'] no es un puerto"))?,
        _ => 3306,
    };
    Ok(IspConfigConf {
        db_host: required("db_host")?,
        db_port,
        db_database: required("db_database")?,
        db_user: required("db_user")?,
        db_password: required("db_password")?,
        server_id,
        version: define_value(raw, "ISPC_APP_VERSION"),
    })
}

fn conf_value(raw: &str, key: &str) -> Option<String> {
    let needle = format!("$conf['{key}']");
    raw.lines().find_map(|line| {
        let rest = line.trim().strip_prefix(&needle)?;
        let rest = rest.trim_start().strip_prefix('=')?;
        php_string(rest.trim_start())
    })
}

fn define_value(raw: &str, name: &str) -> Option<String> {
    let needle = format!("define('{name}',");
    raw.lines().find_map(|line| {
        let rest = line.trim().strip_prefix(&needle)?;
        php_string(rest.trim_start())
    })
}

/// Literal PHP entre comillas simples o dobles, con `\'`, `\"` y `\\`.
fn php_string(raw: &str) -> Option<String> {
    let mut chars = raw.chars();
    let quote = chars.next().filter(|c| *c == '\'' || *c == '"')?;
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                escaped @ ('\\' | '\'' | '"') => out.push(escaped),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            },
            c if c == quote => return Some(out),
            c => out.push(c),
        }
    }
    None
}

/// Un sitio (vhost) de ISPConfig en este servidor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IspSite {
    pub domain_id: u64,
    pub domain: String,
    pub document_root: PathBuf,
    pub system_user: String,
    pub system_group: String,
    pub active: bool,
}

pub trait SiteDirectory {
    /// Sitio de este servidor con ese dominio, si existe.
    fn find(&self, domain: &str) -> Result<Option<IspSite>>;
}

/// Lee `dbispconfig` con el usuario de ISPConfig del propio servidor.
pub struct DbDirectory {
    conf: IspConfigConf,
}

impl DbDirectory {
    pub fn new(conf: IspConfigConf) -> Self {
        Self { conf }
    }

    fn connect(&self) -> Result<mysql::Conn> {
        let mut opts = OptsBuilder::new()
            .user(Some(&self.conf.db_user))
            .pass(Some(&self.conf.db_password))
            .db_name(Some(&self.conf.db_database));
        let socket = ["/run/mysqld/mysqld.sock", "/var/run/mysqld/mysqld.sock"]
            .into_iter()
            .find(|path| Path::new(path).exists());
        opts = match (self.conf.db_host.as_str(), socket) {
            ("localhost", Some(socket)) => opts.socket(Some(socket)),
            (host, _) => {
                let host = if host == "localhost" {
                    "127.0.0.1"
                } else {
                    host
                };
                opts.ip_or_hostname(Some(host)).tcp_port(self.conf.db_port)
            }
        };
        mysql::Conn::new(opts).wrap_err("conectando a dbispconfig")
    }

    /// Prueba la conexión al arrancar, para fallar con un mensaje claro.
    pub fn check(&self) -> Result<()> {
        self.connect()?
            .query_drop("SELECT 1 FROM web_domain LIMIT 1")?;
        Ok(())
    }
}

impl SiteDirectory for DbDirectory {
    fn find(&self, domain: &str) -> Result<Option<IspSite>> {
        let mut conn = self.connect()?;
        let row: Option<(u64, String, String, String, String, String)> = conn.exec_first(
            "SELECT domain_id, domain, document_root, system_user, system_group, active
             FROM web_domain
             WHERE type = 'vhost' AND server_id = ? AND domain = ?",
            (self.conf.server_id, domain),
        )?;
        Ok(row.map(
            |(domain_id, domain, document_root, system_user, system_group, active)| IspSite {
                domain_id,
                domain,
                document_root: PathBuf::from(document_root),
                system_user,
                system_group,
                active: active == "y",
            },
        ))
    }
}

/// Dominio tal como lo manda Control en `siteId`, normalizado y validado.
pub fn normalize_domain(raw: &str) -> Result<String> {
    let domain = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let valid = !domain.is_empty()
        && domain.len() <= 253
        && domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    if !valid {
        bail!("siteId is not a valid domain");
    }
    Ok(domain)
}

/// Rechaza filas que no parecen un sitio de ISPConfig: así un dato raro en
/// `dbispconfig` no hace que el agente lea fuera de `/var/www`.
pub fn validate_site(site: &IspSite, www_root: &Path) -> Result<PathBuf> {
    let user_ok = site
        .system_user
        .strip_prefix("web")
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    if !user_ok {
        bail!("site {} has an unexpected system user", site.domain);
    }
    let root = site
        .document_root
        .canonicalize()
        .wrap_err_with(|| format!("the folder of site {} does not exist", site.domain))?;
    let www = www_root
        .canonicalize()
        .unwrap_or_else(|_| www_root.to_path_buf());
    if !root.starts_with(&www) || root == www {
        bail!(
            "the folder of site {} is outside {}",
            site.domain,
            www.display()
        );
    }
    if !root.is_dir() {
        bail!("the folder of site {} is not a directory", site.domain);
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONF: &str = r#"<?php
$conf['app_title'] = 'ISPConfig';
$conf['db_type'] = 'mysql';
$conf['db_host'] = 'localhost';
$conf['db_port'] = '3306';
$conf['db_database'] = 'dbispconfig';
$conf['db_user'] = 'ispconfig';
$conf['db_password'] = 'it\'s "secret" \\ ok';
$conf['server_id'] = '2';
define('ISPC_APP_VERSION', '3.3.2');
"#;

    #[test]
    fn reads_the_server_config() {
        let conf = parse_conf(CONF).unwrap();
        assert_eq!(conf.db_host, "localhost");
        assert_eq!(conf.db_port, 3306);
        assert_eq!(conf.db_database, "dbispconfig");
        assert_eq!(conf.db_user, "ispconfig");
        assert_eq!(conf.db_password, r#"it's "secret" \ ok"#);
        assert_eq!(conf.server_id, 2);
        assert_eq!(conf.version.as_deref(), Some("3.3.2"));
    }

    #[test]
    fn a_config_without_server_id_is_refused() {
        let raw = CONF.replace("$conf['server_id'] = '2';", "");
        assert!(parse_conf(&raw).is_err());
    }

    #[test]
    fn domains_are_normalized_and_validated() {
        assert_eq!(normalize_domain("Example.COM.").unwrap(), "example.com");
        assert!(normalize_domain("../etc").is_err());
        assert!(normalize_domain("example").is_err());
        assert!(normalize_domain("a b.com").is_err());
        assert!(normalize_domain("-x.com").is_err());
    }

    fn temp_www() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hostingctl-www-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("clients/client1/web1")).unwrap();
        dir
    }

    fn site(root: PathBuf, user: &str) -> IspSite {
        IspSite {
            domain_id: 1,
            domain: "example.com".into(),
            document_root: root,
            system_user: user.into(),
            system_group: "client1".into(),
            active: true,
        }
    }

    #[test]
    fn a_site_must_live_under_www_with_a_web_user() {
        let www = temp_www();
        let ok = site(www.join("clients/client1/web1"), "web1");
        assert!(validate_site(&ok, &www).is_ok());

        assert!(validate_site(&site(www.join("clients/client1/web1"), "root"), &www).is_err());
        assert!(validate_site(&site(PathBuf::from("/etc"), "web1"), &www).is_err());
        assert!(validate_site(&site(www.clone(), "web1"), &www).is_err());
        assert!(
            validate_site(
                &site(www.join("clients/client1/web1/../../.."), "web1"),
                &www
            )
            .is_err()
        );
    }
}
