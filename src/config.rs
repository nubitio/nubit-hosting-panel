use std::{collections::HashMap, fs, path::PathBuf};

use color_eyre::eyre::{Context, Result, eyre};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub data_dir: PathBuf,
    pub caddyfile_path: PathBuf,
    pub caddy_managed_path: PathBuf,
    pub caddy_validate_command: Option<String>,
    pub caddy_reload_command: Option<String>,
    #[serde(default = "default_sqlcmd_path")]
    pub mssql_sqlcmd_path: String,
    #[serde(default = "default_backup_dir")]
    pub backup_dir: PathBuf,
    #[serde(default = "default_wp_sites_dir")]
    pub wp_sites_dir: PathBuf,
    #[serde(default = "default_wp_network")]
    pub wp_network: String,
    #[serde(default = "default_wp_image")]
    pub wp_image: String,
    #[serde(default = "default_wp_cli_image")]
    pub wp_cli_image: String,
    #[serde(default)]
    pub db_servers: HashMap<String, DbServerSecret>,
    /// Contenedor de Caddy; los health checks de deploy corren desde él, así se
    /// prueba la misma ruta de red que usará el tráfico real.
    #[serde(default = "default_caddy_container")]
    pub caddy_container: String,
    /// Red Docker compartida con Caddy donde corren las apps desplegadas.
    #[serde(default = "default_wp_network")]
    pub deploy_network: String,
    /// Se activa en memoria al desplegar la app de un cliente (`tenant`).
    #[serde(skip)]
    pub isolate: bool,
    /// Carpeta con los `.env` de cada app: `<dir>/<cliente>/<app>.env`.
    #[serde(default = "default_deploy_env_dir")]
    pub deploy_env_dir: PathBuf,
    /// Imágenes de deploys exitosos que se conservan por app para rollback sin registro.
    #[serde(default = "default_deploy_keep_images")]
    pub deploy_keep_images: usize,
    /// authorized_keys donde hostingctl gestiona las claves de deploy.
    #[serde(default = "default_deploy_authorized_keys")]
    pub deploy_authorized_keys: PathBuf,
    /// Respaldo de carpetas fuera del servidor (rustic): `hostingctl backup`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offsite: Option<crate::offsite::OffsiteConfig>,
    /// Conexión a OpenBao: `hostingctl secrets setup`. Los valores
    /// `openbao:<ruta>#<campo>` de esta configuración se leen de ahí.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openbao: Option<crate::secrets::OpenBaoConfig>,
    /// Deploys desde GitHub Actions por OIDC (comando `app.deploy` del agente).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_oidc: Option<crate::oidc::OidcConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbServerSecret {
    pub url: String,
}

impl Config {
    pub fn default_path() -> Result<PathBuf> {
        let dir = dirs::config_dir()
            .ok_or_else(|| eyre!("no se pudo resolver el directorio de configuración"))?
            .join("nubit-hosting-panel");
        Ok(dir.join("config.toml"))
    }

    pub fn load_or_create() -> Result<Self> {
        let path = Self::default_path()?;
        if !path.exists() {
            let cfg = Self::default()?;
            cfg.save()?;
            return Ok(cfg);
        }
        let raw =
            fs::read_to_string(&path).wrap_err_with(|| format!("leyendo {}", path.display()))?;
        let cfg: Self =
            toml::from_str(&raw).wrap_err_with(|| format!("parseando {}", path.display()))?;
        // Re-escribir siempre: agrega campos nuevos con defaults, preserva existentes
        cfg.save()?;
        Ok(cfg)
    }

    pub fn default() -> Result<Self> {
        let data_dir = dirs::data_dir()
            .ok_or_else(|| eyre!("no se pudo resolver el directorio de datos"))?
            .join("nubit-hosting-panel");

        Ok(Self {
            data_dir,
            caddyfile_path: PathBuf::from("/data/compose/1/conf/Caddyfile"),
            caddy_managed_path: PathBuf::from("/data/compose/1/conf/hostingctl.caddy"),
            caddy_validate_command: Some(
                "docker exec caddy caddy validate --config /etc/caddy/Caddyfile".to_string(),
            ),
            caddy_reload_command: Some(
                "docker exec caddy caddy reload --config /etc/caddy/Caddyfile".to_string(),
            ),
            mssql_sqlcmd_path: "/opt/mssql-tools18/bin/sqlcmd".to_string(),
            backup_dir: PathBuf::from("./backups"),
            wp_sites_dir: PathBuf::from("/opt/hosting/sites"),
            wp_network: default_wp_network(),
            wp_image: default_wp_image(),
            wp_cli_image: default_wp_cli_image(),
            db_servers: HashMap::new(),
            caddy_container: default_caddy_container(),
            deploy_network: default_wp_network(),
            isolate: false,
            deploy_env_dir: default_deploy_env_dir(),
            deploy_keep_images: default_deploy_keep_images(),
            deploy_authorized_keys: default_deploy_authorized_keys(),
            offsite: None,
            openbao: None,
            deploy_oidc: None,
        })
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::default_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, toml::to_string_pretty(self)?)?;
        // Guarda URLs de bases con contraseña y las claves del almacenamiento de respaldos.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// Carpeta de backups. Una ruta relativa cuelga de `data_dir`, no del directorio
    /// desde el que se corre el comando: así el backup previo a un deploy, el de un
    /// timer y el de la TUI caen en el mismo lugar y `app health` los encuentra.
    pub fn backups_root(&self) -> PathBuf {
        if self.backup_dir.is_absolute() {
            self.backup_dir.clone()
        } else {
            self.data_dir.join(&self.backup_dir)
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("hostingctl.sqlite3")
    }

    pub fn db_url(&self, server_name: &str) -> Option<String> {
        let env_name = format!("HOSTINGCTL_DB_{}_URL", env_key(server_name));
        std::env::var(env_name)
            .ok()
            .or_else(|| self.db_servers.get(server_name).map(|s| s.url.clone()))
    }
}

/// Usuario y contraseña de una URL de conexión, decodificados: `Url` los devuelve
/// tal como están escritos (`p%40ss`), y una contraseña con `@`, `#`, `/` o `%`
/// tiene que ir codificada en la URL.
pub fn url_credentials(url: &Url) -> (String, Option<String>) {
    let decode = |raw: &str| {
        percent_encoding::percent_decode_str(raw)
            .decode_utf8_lossy()
            .into_owned()
    };
    (decode(url.username()), url.password().map(decode))
}

fn default_sqlcmd_path() -> String {
    "/opt/mssql-tools18/bin/sqlcmd".to_string()
}

fn default_backup_dir() -> PathBuf {
    PathBuf::from("./backups")
}

fn default_wp_sites_dir() -> PathBuf {
    PathBuf::from("/opt/hosting/sites")
}

fn default_wp_network() -> String {
    "hosting".to_string()
}

fn default_wp_image() -> String {
    "wordpress:php8.5-apache".to_string()
}

fn default_wp_cli_image() -> String {
    "wordpress:cli-php8.5".to_string()
}

fn default_caddy_container() -> String {
    "caddy".to_string()
}

fn default_deploy_env_dir() -> PathBuf {
    PathBuf::from("/opt/hosting/env")
}

fn default_deploy_keep_images() -> usize {
    3
}

fn default_deploy_authorized_keys() -> PathBuf {
    PathBuf::from("/root/.ssh/authorized_keys")
}

fn env_key(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_credentials_are_percent_decoded() {
        let url = Url::parse("mysql://ro%40ot:p%40ss%23w%2Fo%25rd@127.0.0.1:3306").unwrap();
        let (user, password) = url_credentials(&url);
        assert_eq!(user, "ro@ot");
        assert_eq!(password.as_deref(), Some("p@ss#w/o%rd"));
        let plain = Url::parse("mysql://root@127.0.0.1").unwrap();
        assert_eq!(url_credentials(&plain), ("root".to_string(), None));
    }

    #[test]
    fn relative_backup_dir_hangs_from_data_dir() {
        let mut cfg = Config::default().unwrap();
        cfg.data_dir = PathBuf::from("/var/lib/hostingctl");
        cfg.backup_dir = PathBuf::from("./backups");
        assert_eq!(
            cfg.backups_root(),
            PathBuf::from("/var/lib/hostingctl/./backups")
        );
        cfg.backup_dir = PathBuf::from("/opt/backups/hostingctl");
        assert_eq!(cfg.backups_root(), PathBuf::from("/opt/backups/hostingctl"));
    }
}
