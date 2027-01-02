use chrono::{DateTime, Utc};
use color_eyre::eyre::{Result, bail, eyre};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainAlias {
    pub id: String,
    pub app_id: String,
    pub domain: String,
    pub created_at: DateTime<Utc>,
}

/// Cómo desplegar una app como contenedor propio de hostingctl (blue/green).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployTarget {
    pub app_id: String,
    /// Repositorio de la imagen sin tag ni digest, p. ej. `ghcr.io/nubitio/vinka`.
    pub image: String,
    /// Puerto en el que escucha la app dentro del contenedor.
    pub port: u16,
    /// Ruta HTTP que debe responder 2xx antes de recibir tráfico.
    pub health_path: Option<String>,
    pub health_timeout_secs: u64,
    /// Volúmenes `origen:destino[:ro]` pasados a `docker run -v`.
    pub volumes: Vec<String>,
    /// Límite de memoria para `docker run --memory`, p. ej. `512m`.
    pub memory: Option<String>,
    /// Límite de CPU para `docker run --cpus`, p. ej. `2` o `0.5`.
    pub cpus: Option<String>,
    /// Respaldar las bases de la app antes de pasarle tráfico a la versión nueva.
    pub backup_db: bool,
    /// Redes Docker adicionales (p. ej. la del stack con la base de datos) a las
    /// que se unen todos los contenedores de la app.
    pub networks: Vec<String>,
    /// Nombres extra de la web en esas redes (p. ej. el nombre del servicio en
    /// el compose, `php`, que usan los workers para llegar a ella).
    pub aliases: Vec<String>,
    pub created_at: DateTime<Utc>,
}

/// Contenedor que acompaña a la web y usa la misma imagen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoleKind {
    /// Corre una vez con la imagen nueva antes de arrancar la web (p. ej.
    /// migraciones); si falla, el deploy se cancela.
    Task,
    /// Proceso permanente (colas, scheduler, respaldos); se recrea con la imagen
    /// nueva después del cambio de tráfico.
    Worker,
}

impl RoleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RoleKind::Task => "task",
            RoleKind::Worker => "worker",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "task" => Ok(RoleKind::Task),
            "worker" => Ok(RoleKind::Worker),
            other => bail!("tipo de rol desconocido `{other}`; usa task o worker"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployRole {
    pub app_id: String,
    /// Slug del rol; el contenedor se llama `<cliente>_<app>_<rol>`.
    pub name: String,
    pub kind: RoleKind,
    /// Comando completo: el primer elemento reemplaza el entrypoint de la imagen.
    pub command: Vec<String>,
    pub volumes: Vec<String>,
    pub memory: Option<String>,
    /// Límite de CPU (`docker run --cpus`).
    pub cpus: Option<String>,
    /// HEALTHCHECK propio del worker; sin él se desactiva el de la imagen.
    pub health_cmd: Option<String>,
    /// Contenedor ajeno (p. ej. de Portainer) que este worker reemplaza: se
    /// detiene, sin borrarlo, cuando arranca el worker nuevo.
    pub replaces: Option<String>,
    /// Tiempo máximo de una tarea, o de apagado ordenado de un worker.
    pub timeout_secs: u64,
    /// Recibir también las variables de `<app>.env`; si no, solo las del rol.
    pub app_env: bool,
    /// Imagen hermana del mismo repositorio (`<imagen><sufijo>`, p. ej. `-cron`)
    /// con el mismo tag que la web; sin él, el rol usa la imagen de la web.
    pub image_suffix: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Deploy {
    pub id: String,
    pub app_id: String,
    pub image_ref: String,
    pub container: String,
    pub status: String,
    pub actor: String,
    pub message: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployKey {
    pub id: String,
    pub name: String,
    pub public_key: String,
    /// Apps (`cliente/app`) que esta clave puede desplegar.
    pub apps: Vec<String>,
    /// `deploy` (deploy/rollback/history de sus apps) u `ops` (operación de
    /// todo el servidor sin ver secretos, para agentes).
    #[serde(default = "default_key_scope")]
    pub scope: String,
    pub created_at: DateTime<Utc>,
}

fn default_key_scope() -> String {
    "deploy".to_string()
}

/// Un servicio de datos de una app (`crate::services`).
#[derive(Debug, Clone)]
pub struct AppService {
    pub kind: String,
    pub container: String,
    /// Variable de la app que la plataforma llenó con la conexión.
    pub env_key: Option<String>,
    pub last_backup_at: Option<String>,
    pub last_backup_bytes: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Client {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub email: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct App {
    pub id: String,
    pub client_slug: String,
    pub slug: String,
    pub domain: String,
    pub upstream: String,
    #[serde(default)]
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Un proyecto de compose registrado: hostingctl gestiona su `.env` y sus
/// secretos, nunca su yml.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stack {
    pub id: String,
    pub name: String,
    pub dir: std::path::PathBuf,
    /// Nombre del proyecto de compose (label `com.docker.compose.project`).
    pub project: String,
    /// Archivos de compose en orden (`-f` repetido); vacío: el de compose por
    /// defecto en `dir`. En la base van en la columna `compose_file`, uno por línea.
    pub compose_files: Vec<std::path::PathBuf>,
    /// Archivo de interpolación; sin él, `<dir>/.env`.
    pub env_file: Option<std::path::PathBuf>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbServer {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshUser {
    pub id: String,
    pub client_slug: String,
    pub app_slug: Option<String>,
    pub username: String,
    pub shell: String,
    pub home_dir: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshKey {
    pub id: String,
    pub user_id: String,
    pub label: String,
    pub public_key: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseGrant {
    pub id: String,
    pub server_name: String,
    pub client_slug: String,
    pub app_slug: Option<String>,
    pub env: String,
    pub db_name: String,
    pub username: String,
    pub host: String,
    pub created_at: DateTime<Utc>,
}

pub struct Store {
    conn: Connection,
}

/// Cada entrada es una migración numerada desde 1.
/// Para agregar schema nuevo:
///   1. push una nueva entrada a este array
///   2. el binario aplicará automáticamente solo las migraciones pendientes
///
/// NO modificar migraciones existentes.
const MIGRATIONS: &[&str] = &[
    // v1 — schema inicial
    r#"
    CREATE TABLE IF NOT EXISTS clients (
        id TEXT PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        email TEXT,
        created_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS apps (
        id TEXT PRIMARY KEY,
        client_id TEXT NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
        slug TEXT NOT NULL,
        domain TEXT NOT NULL UNIQUE,
        upstream TEXT NOT NULL,
        created_at TEXT NOT NULL,
        UNIQUE(client_id, slug)
    );

    CREATE TABLE IF NOT EXISTS db_servers (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        kind TEXT NOT NULL,
        host TEXT NOT NULL,
        port INTEGER NOT NULL,
        created_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS database_grants (
        id TEXT PRIMARY KEY,
        server_id TEXT NOT NULL REFERENCES db_servers(id) ON DELETE CASCADE,
        client_id TEXT NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
        app_id TEXT REFERENCES apps(id) ON DELETE SET NULL,
        env TEXT NOT NULL DEFAULT 'prod',
        db_name TEXT NOT NULL,
        username TEXT NOT NULL,
        host TEXT NOT NULL,
        created_at TEXT NOT NULL,
        UNIQUE(server_id, db_name, username, host)
    );
    "#,
    // v2 — usuarios y claves SSH
    r#"
    CREATE TABLE IF NOT EXISTS ssh_users (
        id TEXT PRIMARY KEY,
        client_id TEXT NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
        username TEXT NOT NULL UNIQUE,
        shell TEXT NOT NULL DEFAULT '/bin/bash',
        home_dir TEXT NOT NULL,
        created_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS ssh_keys (
        id TEXT PRIMARY KEY,
        user_id TEXT NOT NULL REFERENCES ssh_users(id) ON DELETE CASCADE,
        label TEXT NOT NULL,
        public_key TEXT NOT NULL,
        created_at TEXT NOT NULL,
        UNIQUE(user_id, label)
    );
    "#,
    // v3 — asociación opcional SSH user → app
    r#"ALTER TABLE ssh_users ADD COLUMN app_id TEXT REFERENCES apps(id) ON DELETE SET NULL;"#,
    // v4 — dominios alias por app
    r#"
    CREATE TABLE IF NOT EXISTS domain_aliases (
        id TEXT PRIMARY KEY,
        app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
        domain TEXT NOT NULL UNIQUE,
        created_at TEXT NOT NULL
    );
    "#,
    // v5 — notas opcionales en clientes y apps
    r#"
    ALTER TABLE clients ADD COLUMN notes TEXT;
    ALTER TABLE apps ADD COLUMN notes TEXT;
    "#,
    // v6 — deploys blue/green, historial y claves de deploy por app
    r#"
    CREATE TABLE IF NOT EXISTS deploy_targets (
        app_id TEXT PRIMARY KEY REFERENCES apps(id) ON DELETE CASCADE,
        image TEXT NOT NULL,
        port INTEGER NOT NULL,
        health_path TEXT,
        health_timeout_secs INTEGER NOT NULL DEFAULT 120,
        volumes TEXT NOT NULL DEFAULT '[]',
        memory TEXT,
        backup_db INTEGER NOT NULL DEFAULT 0,
        created_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS deploys (
        id TEXT PRIMARY KEY,
        app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
        image_ref TEXT NOT NULL,
        container TEXT NOT NULL,
        status TEXT NOT NULL,
        actor TEXT NOT NULL,
        message TEXT,
        started_at TEXT NOT NULL,
        finished_at TEXT
    );
    CREATE INDEX IF NOT EXISTS deploys_app_started ON deploys(app_id, started_at);

    CREATE TABLE IF NOT EXISTS deploy_keys (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        public_key TEXT NOT NULL,
        created_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS deploy_key_apps (
        key_id TEXT NOT NULL REFERENCES deploy_keys(id) ON DELETE CASCADE,
        app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
        PRIMARY KEY (key_id, app_id)
    );
    "#,
    // v7 — apps de varios contenedores: redes extra y roles (tareas y workers)
    r#"
    ALTER TABLE deploy_targets ADD COLUMN networks TEXT NOT NULL DEFAULT '[]';

    CREATE TABLE IF NOT EXISTS deploy_roles (
        app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        kind TEXT NOT NULL,
        command TEXT NOT NULL DEFAULT '[]',
        volumes TEXT NOT NULL DEFAULT '[]',
        memory TEXT,
        health_cmd TEXT,
        replaces TEXT,
        timeout_secs INTEGER NOT NULL DEFAULT 600,
        app_env INTEGER NOT NULL DEFAULT 1,
        created_at TEXT NOT NULL,
        PRIMARY KEY (app_id, name)
    );
    "#,
    // v8 — alias de la web en las redes del stack
    r#"
    ALTER TABLE deploy_targets ADD COLUMN aliases TEXT NOT NULL DEFAULT '[]';
    "#,
    // v9 — rol con imagen hermana (`<imagen><sufijo>`, mismo tag)
    r#"
    ALTER TABLE deploy_roles ADD COLUMN image_suffix TEXT;
    "#,
    // v10 — diario del agente: resultado de cada comando de nubit-control,
    // pendiente de reportar hasta que Control lo acepte
    r#"
    CREATE TABLE IF NOT EXISTS agent_commands (
        command_id TEXT PRIMARY KEY,
        idempotency_key TEXT NOT NULL,
        command_type TEXT NOT NULL,
        lease_token TEXT NOT NULL,
        status TEXT NOT NULL,
        output TEXT,
        error TEXT,
        finished_at TEXT NOT NULL,
        reported_at TEXT,
        report_note TEXT
    );
    CREATE INDEX IF NOT EXISTS agent_commands_idempotency ON agent_commands(idempotency_key, status);
    CREATE INDEX IF NOT EXISTS agent_commands_pending ON agent_commands(reported_at, finished_at);
    "#,
    // v11 — límite de CPU de la web y de cada rol
    r#"
    ALTER TABLE deploy_targets ADD COLUMN cpus TEXT;
    ALTER TABLE deploy_roles ADD COLUMN cpus TEXT;
    "#,
    // v12 — stacks de compose (base de datos, Redis, Mercure...) cuyas variables
    // y secretos gestiona hostingctl sin ser dueño del yml
    r#"
    CREATE TABLE IF NOT EXISTS stacks (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        dir TEXT NOT NULL,
        project TEXT NOT NULL,
        compose_file TEXT,
        env_file TEXT,
        created_at TEXT NOT NULL
    );
    "#,
    // v13 — claves SSH de operación (`ops`) además de las de deploy
    r#"
    ALTER TABLE deploy_keys ADD COLUMN scope TEXT NOT NULL DEFAULT 'deploy';
    "#,
    // v14 — deploys desde GitHub Actions por OIDC: qué repo, rama, entorno y
    // workflow pueden desplegar qué app (o correr qué script), y los `jti` ya
    // usados, para que un token no sirva dos veces
    r#"
    CREATE TABLE IF NOT EXISTS deploy_oidc_grants (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        repository TEXT NOT NULL,
        repository_id TEXT NOT NULL,
        git_ref TEXT NOT NULL,
        environment TEXT,
        workflow TEXT NOT NULL,
        app_id TEXT REFERENCES apps(id) ON DELETE CASCADE,
        hook TEXT,
        created_at TEXT NOT NULL,
        CHECK ((app_id IS NULL) <> (hook IS NULL))
    );

    CREATE TABLE IF NOT EXISTS deploy_oidc_jti (
        jti TEXT PRIMARY KEY,
        expires_at INTEGER NOT NULL
    );
    "#,
    // v15 — qué apps puede ver y operar el portal de nubit-control, y qué
    // variables puede cambiar
    r#"
    CREATE TABLE IF NOT EXISTS app_portal_grants (
        app_id TEXT PRIMARY KEY REFERENCES apps(id) ON DELETE CASCADE,
        env_keys TEXT NOT NULL,
        created_at TEXT NOT NULL
    );
    "#,
    // Clientes externos: sus apps corren aisladas y se operan desde el portal.
    r#"
    CREATE TABLE IF NOT EXISTS tenant_clients (
        client_id TEXT PRIMARY KEY REFERENCES clients(id) ON DELETE CASCADE,
        created_at TEXT NOT NULL
    );
    "#,
    // Servicios de datos de una app: se respaldan y se descargan desde el portal.
    r#"
    CREATE TABLE IF NOT EXISTS app_services (
        app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        container TEXT NOT NULL,
        env_key TEXT,
        last_backup_at TEXT,
        last_backup_bytes INTEGER,
        PRIMARY KEY (app_id, kind)
    );
    "#,
    // Consumo de las apps del portal.
    r#"
    CREATE TABLE IF NOT EXISTS app_usage (
        app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
        process TEXT NOT NULL,
        at TEXT NOT NULL,
        memory INTEGER NOT NULL,
        memory_limit INTEGER NOT NULL,
        cpu REAL NOT NULL
    );
    CREATE INDEX IF NOT EXISTS app_usage_by_app ON app_usage (app_id, at);
    "#,
    // Dónde quedó cada respaldo, para poder restaurarlo.
    r#"
    CREATE TABLE IF NOT EXISTS app_backups (
        app_id TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        path TEXT NOT NULL,
        at TEXT NOT NULL,
        bytes INTEGER NOT NULL,
        PRIMARY KEY (app_id, kind, path)
    );
    "#,
    // Para ofrecer deshacer la última restauración.
    r#"ALTER TABLE app_services ADD COLUMN restored_at TEXT;"#,
    // Alias que el dueño agregó desde el portal, los únicos que puede quitar.
    r#"ALTER TABLE domain_aliases ADD COLUMN by_portal INTEGER NOT NULL DEFAULT 0;"#,
    // Clientes cuyas apps administra el operador desde el admin de nubit-control.
    r#"
    CREATE TABLE IF NOT EXISTS admin_clients (
        client_id TEXT PRIMARY KEY REFERENCES clients(id) ON DELETE CASCADE,
        created_at TEXT NOT NULL
    );
    "#,
];

impl Store {
    pub fn open(path: &std::path::Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        // El agente y la CLI comparten la base: esperar el lock en vez de fallar.
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Conexión para módulos con tablas propias (el diario del agente).
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    fn migrate(&self) -> Result<()> {
        self.conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;

        for (i, migration) in MIGRATIONS.iter().enumerate() {
            let target = (i + 1) as i64;
            if version < target {
                self.conn.execute_batch(migration)?;
                self.conn
                    .execute_batch(&format!("PRAGMA user_version = {target}"))?;
            }
        }
        Ok(())
    }

    pub fn add_client(&self, slug: &str, name: &str, email: Option<&str>) -> Result<Client> {
        validate_slug(slug)?;
        let client = Client {
            id: Uuid::new_v4().to_string(),
            slug: slug.to_string(),
            name: name.to_string(),
            email: email.map(str::to_string),
            notes: None,
            created_at: Utc::now(),
        };
        self.conn.execute(
            "INSERT INTO clients (id, slug, name, email, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                client.id,
                client.slug,
                client.name,
                client.email,
                client.created_at.to_rfc3339()
            ],
        )?;
        Ok(client)
    }

    pub fn list_clients(&self) -> Result<Vec<Client>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, slug, name, email, notes, created_at FROM clients ORDER BY slug",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Client {
                id: row.get(0)?,
                slug: row.get(1)?,
                name: row.get(2)?,
                email: row.get(3)?,
                notes: row.get(4)?,
                created_at: parse_dt(row.get::<_, String>(5)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn client_id(&self, slug: &str) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT id FROM clients WHERE slug = ?1", [slug], |r| {
                r.get(0)
            })?)
    }

    pub fn app_id(&self, client_slug: &str, app_slug: &str) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT a.id FROM apps a JOIN clients c ON c.id = a.client_id WHERE c.slug = ?1 AND a.slug = ?2",
            params![client_slug, app_slug],
            |r| r.get(0),
        )?)
    }

    pub fn add_app(
        &self,
        client_slug: &str,
        slug: &str,
        domain: &str,
        upstream: &str,
    ) -> Result<App> {
        validate_slug(client_slug)?;
        validate_slug(slug)?;
        let domain = normalize_domain(domain)?;
        validate_upstream(upstream)?;
        if domain_taken(self, &domain, None)? {
            bail!("el dominio `{domain}` ya está en uso por otra app o alias");
        }
        let client_id = self.client_id(client_slug)?;
        let app = App {
            id: Uuid::new_v4().to_string(),
            client_slug: client_slug.to_string(),
            slug: slug.to_string(),
            domain,
            upstream: upstream.to_string(),
            notes: None,
            created_at: Utc::now(),
        };
        self.conn.execute(
            "INSERT INTO apps (id, client_id, slug, domain, upstream, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![app.id, client_id, app.slug, app.domain, app.upstream, app.created_at.to_rfc3339()],
        )?;
        Ok(app)
    }

    pub fn list_apps(&self) -> Result<Vec<App>> {
        let mut stmt = self.conn.prepare(
            "SELECT a.id, c.slug, a.slug, a.domain, a.upstream, a.notes, a.created_at FROM apps a JOIN clients c ON c.id = a.client_id ORDER BY c.slug, a.slug",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(App {
                id: row.get(0)?,
                client_slug: row.get(1)?,
                slug: row.get(2)?,
                domain: row.get(3)?,
                upstream: row.get(4)?,
                notes: row.get(5)?,
                created_at: parse_dt(row.get::<_, String>(6)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn add_db_server(&self, name: &str, kind: &str, host: &str, port: u16) -> Result<DbServer> {
        validate_slug(name)?;
        let server = DbServer {
            id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            host: host.to_string(),
            port,
        };
        self.conn.execute(
            "INSERT INTO db_servers (id, name, kind, host, port, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![server.id, server.name, server.kind, server.host, server.port, Utc::now().to_rfc3339()],
        )?;
        Ok(server)
    }

    pub fn db_server(&self, name: &str) -> Result<DbServer> {
        Ok(self.conn.query_row(
            "SELECT id, name, kind, host, port FROM db_servers WHERE name = ?1",
            [name],
            |row| {
                Ok(DbServer {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    kind: row.get(2)?,
                    host: row.get(3)?,
                    port: row.get(4)?,
                })
            },
        )?)
    }

    pub fn list_db_servers(&self) -> Result<Vec<DbServer>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, kind, host, port FROM db_servers ORDER BY name")?;
        let rows = stmt.query_map([], |row| {
            Ok(DbServer {
                id: row.get(0)?,
                name: row.get(1)?,
                kind: row.get(2)?,
                host: row.get(3)?,
                port: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_database_grants(&self) -> Result<Vec<DatabaseGrant>> {
        let mut stmt = self.conn.prepare(
            "SELECT g.id, s.name, c.slug, a.slug, g.env, g.db_name, g.username, g.host, g.created_at
             FROM database_grants g
             JOIN db_servers s ON s.id = g.server_id
             JOIN clients c ON c.id = g.client_id
             LEFT JOIN apps a ON a.id = g.app_id
             ORDER BY s.name, c.slug, a.slug, g.env, g.db_name, g.username",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DatabaseGrant {
                id: row.get(0)?,
                server_name: row.get(1)?,
                client_slug: row.get(2)?,
                app_slug: row.get(3)?,
                env: row.get(4)?,
                db_name: row.get(5)?,
                username: row.get(6)?,
                host: row.get(7)?,
                created_at: parse_dt(row.get::<_, String>(8)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn import_client(&self, client: &Client) -> Result<()> {
        validate_slug(&client.slug)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO clients (id, slug, name, email, notes, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![client.id, client.slug, client.name, client.email, client.notes, client.created_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn import_app(&self, app: &App) -> Result<()> {
        validate_slug(&app.client_slug)?;
        validate_slug(&app.slug)?;
        let domain = normalize_domain(&app.domain)?;
        validate_upstream(&app.upstream)?;
        let client_id = self.client_id(&app.client_slug)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO apps (id, client_id, slug, domain, upstream, notes, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![app.id, client_id, app.slug, domain, app.upstream, app.notes, app.created_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn import_ssh_user(&self, user: &SshUser) -> Result<()> {
        let client_id = self.client_id(&user.client_slug)?;
        let app_id = match &user.app_slug {
            Some(a) => Some(self.app_id(&user.client_slug, a)?),
            None => None,
        };
        self.conn.execute(
            "INSERT OR IGNORE INTO ssh_users (id, client_id, app_id, username, shell, home_dir, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![user.id, client_id, app_id, user.username, user.shell, user.home_dir, user.created_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn import_ssh_key(&self, key: &SshKey) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO ssh_keys (id, user_id, label, public_key, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![key.id, key.user_id, key.label, key.public_key, key.created_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn import_domain_alias(&self, alias: &DomainAlias) -> Result<()> {
        let domain = normalize_domain(&alias.domain)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO domain_aliases (id, app_id, domain, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![alias.id, alias.app_id, domain, alias.created_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn import_db_server(&self, server: &DbServer) -> Result<()> {
        validate_slug(&server.name)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO db_servers (id, name, kind, host, port, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![server.id, server.name, server.kind, server.host, server.port, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn import_database_grant(&self, grant: &DatabaseGrant) -> Result<()> {
        let server = self.db_server(&grant.server_name)?;
        self.record_grant(
            &server.id,
            &grant.client_slug,
            grant.app_slug.as_deref(),
            &grant.env,
            &grant.db_name,
            &grant.username,
            &grant.host,
        )
    }

    /// Antes de crear una base o un usuario, comprueba que nadie más los tenga registrados en
    /// este server. Los nombres de convención pueden coincidir entre clientes (`foo-bar`/`web`
    /// y `foo`/`bar-web` dan ambos `foo_bar_web_prod`) y el `CREATE ... IF NOT EXISTS` le
    /// entregaría al segundo la base del primero.
    pub fn ensure_db_names_free(
        &self,
        server_name: &str,
        client_slug: &str,
        app_slug: Option<&str>,
        db_name: &str,
        username: &str,
    ) -> Result<()> {
        for grant in self.list_database_grants()? {
            if grant.server_name != server_name {
                continue;
            }
            let what = if grant.db_name == db_name {
                format!("la base `{db_name}`")
            } else if grant.username == username {
                format!("el usuario `{username}`")
            } else {
                continue;
            };
            let other_app = match (app_slug, grant.app_slug.as_deref()) {
                (Some(mine), Some(theirs)) => mine != theirs,
                _ => false,
            };
            if grant.client_slug != client_slug || other_app {
                bail!(
                    "{what} en `{server_name}` ya pertenece a {}/{}; usa --database/--username con otro nombre",
                    grant.client_slug,
                    grant.app_slug.as_deref().unwrap_or("-"),
                );
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_grant(
        &self,
        server_id: &str,
        client_slug: &str,
        app_slug: Option<&str>,
        env: &str,
        db_name: &str,
        username: &str,
        host: &str,
    ) -> Result<()> {
        let client_id = self.client_id(client_slug)?;
        let app_id = match app_slug {
            Some(app) => Some(self.app_id(client_slug, app)?),
            None => None,
        };
        self.conn.execute(
            "INSERT OR IGNORE INTO database_grants (id, server_id, client_id, app_id, env, db_name, username, host, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![Uuid::new_v4().to_string(), server_id, client_id, app_id, env, db_name, username, host, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn update_client(
        &self,
        id: &str,
        slug: &str,
        name: &str,
        email: Option<&str>,
        notes: Option<&str>,
    ) -> Result<()> {
        validate_slug(slug)?;
        let changed = self.conn.execute(
            "UPDATE clients SET slug = ?1, name = ?2, email = ?3, notes = ?4 WHERE id = ?5",
            params![slug, name, email, notes, id],
        )?;
        if changed == 0 {
            bail!("cliente no encontrado: {}", id);
        }
        Ok(())
    }

    pub fn update_app(
        &self,
        id: &str,
        client_slug: &str,
        slug: &str,
        domain: &str,
        upstream: &str,
        notes: Option<&str>,
    ) -> Result<()> {
        validate_slug(client_slug)?;
        validate_slug(slug)?;
        let domain = normalize_domain(domain)?;
        validate_upstream(upstream)?;
        if domain_taken(self, &domain, Some(id))? {
            bail!("el dominio `{domain}` ya está en uso por otra app o alias");
        }
        let client_id = self.client_id(client_slug)?;
        let changed = self.conn.execute(
            "UPDATE apps SET client_id = ?1, slug = ?2, domain = ?3, upstream = ?4, notes = ?5 WHERE id = ?6",
            params![client_id, slug, domain, upstream, notes, id],
        )?;
        if changed == 0 {
            bail!("app no encontrada: {}", id);
        }
        Ok(())
    }

    pub fn add_ssh_user(
        &self,
        username: &str,
        client_slug: &str,
        shell: &str,
        home_dir: &str,
        app_slug: Option<&str>,
    ) -> Result<SshUser> {
        validate_slug(username)?;
        let client_id = self.client_id(client_slug)?;
        let app_id = match app_slug {
            Some(a) => Some(self.app_id(client_slug, a)?),
            None => None,
        };
        let user = SshUser {
            id: Uuid::new_v4().to_string(),
            client_slug: client_slug.to_string(),
            app_slug: app_slug.map(str::to_string),
            username: username.to_string(),
            shell: shell.to_string(),
            home_dir: home_dir.to_string(),
            created_at: Utc::now(),
        };
        self.conn.execute(
            "INSERT INTO ssh_users (id, client_id, app_id, username, shell, home_dir, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![user.id, client_id, app_id, user.username, user.shell, user.home_dir, user.created_at.to_rfc3339()],
        )?;
        Ok(user)
    }

    pub fn list_ssh_users(&self) -> Result<Vec<SshUser>> {
        let mut stmt = self.conn.prepare(
            "SELECT u.id, c.slug, a.slug, u.username, u.shell, u.home_dir, u.created_at
             FROM ssh_users u
             JOIN clients c ON c.id = u.client_id
             LEFT JOIN apps a ON a.id = u.app_id
             ORDER BY c.slug, u.username",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SshUser {
                id: row.get(0)?,
                client_slug: row.get(1)?,
                app_slug: row.get(2)?,
                username: row.get(3)?,
                shell: row.get(4)?,
                home_dir: row.get(5)?,
                created_at: parse_dt(row.get::<_, String>(6)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn update_ssh_user(
        &self,
        id: &str,
        client_slug: &str,
        shell: &str,
        app_slug: Option<&str>,
    ) -> Result<()> {
        let client_id = self.client_id(client_slug)?;
        let app_id = match app_slug {
            Some(a) => Some(self.app_id(client_slug, a)?),
            None => None,
        };
        let changed = self.conn.execute(
            "UPDATE ssh_users SET client_id = ?1, shell = ?2, app_id = ?3 WHERE id = ?4",
            params![client_id, shell, app_id, id],
        )?;
        if changed == 0 {
            bail!("usuario SSH no encontrado: {}", id);
        }
        Ok(())
    }

    pub fn reassign_database_grant(
        &self,
        id: &str,
        client_slug: &str,
        app_slug: Option<&str>,
        env: Option<&str>,
    ) -> Result<()> {
        validate_slug(client_slug)?;
        if let Some(env) = env {
            validate_slug(env)?;
        }
        let client_id = self.client_id(client_slug)?;
        let app_id = match app_slug {
            Some(app) => Some(self.app_id(client_slug, app)?),
            None => None,
        };
        let changed = self.conn.execute(
            "UPDATE database_grants SET client_id = ?1, app_id = ?2, env = COALESCE(?3, env) WHERE id = ?4",
            params![client_id, app_id, env, id],
        )?;
        if changed == 0 {
            bail!("grant DB no encontrado: {}", id);
        }
        Ok(())
    }

    pub fn delete_ssh_user(&self, id: &str) -> Result<()> {
        let changed = self
            .conn
            .execute("DELETE FROM ssh_users WHERE id = ?1", [id])?;
        if changed == 0 {
            bail!("usuario SSH no encontrado: {}", id);
        }
        Ok(())
    }

    pub fn add_ssh_key(&self, user_id: &str, label: &str, public_key: &str) -> Result<SshKey> {
        let key = SshKey {
            id: Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            label: label.to_string(),
            public_key: public_key.to_string(),
            created_at: Utc::now(),
        };
        self.conn.execute(
            "INSERT INTO ssh_keys (id, user_id, label, public_key, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![key.id, key.user_id, key.label, key.public_key, key.created_at.to_rfc3339()],
        )?;
        Ok(key)
    }

    pub fn list_ssh_keys(&self) -> Result<Vec<SshKey>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, user_id, label, public_key, created_at FROM ssh_keys ORDER BY user_id, created_at",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SshKey {
                id: row.get(0)?,
                user_id: row.get(1)?,
                label: row.get(2)?,
                public_key: row.get(3)?,
                created_at: parse_dt(row.get::<_, String>(4)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn keys_for_user(&self, user_id: &str) -> Result<Vec<SshKey>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, user_id, label, public_key, created_at FROM ssh_keys WHERE user_id = ?1 ORDER BY created_at",
        )?;
        let rows = stmt.query_map([user_id], |row| {
            Ok(SshKey {
                id: row.get(0)?,
                user_id: row.get(1)?,
                label: row.get(2)?,
                public_key: row.get(3)?,
                created_at: parse_dt(row.get::<_, String>(4)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete_ssh_key(&self, id: &str) -> Result<()> {
        let changed = self
            .conn
            .execute("DELETE FROM ssh_keys WHERE id = ?1", [id])?;
        if changed == 0 {
            bail!("clave SSH no encontrada: {}", id);
        }
        Ok(())
    }

    pub fn add_domain_alias(&self, app_id: &str, domain: &str) -> Result<DomainAlias> {
        let domain = normalize_domain(domain)?;
        if domain_taken(self, &domain, None)? {
            bail!("el dominio `{domain}` ya está en uso por otra app o alias");
        }
        let alias = DomainAlias {
            id: Uuid::new_v4().to_string(),
            app_id: app_id.to_string(),
            domain,
            created_at: Utc::now(),
        };
        self.conn.execute(
            "INSERT INTO domain_aliases (id, app_id, domain, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![
                alias.id,
                alias.app_id,
                alias.domain,
                alias.created_at.to_rfc3339()
            ],
        )?;
        Ok(alias)
    }

    pub fn list_domain_aliases(&self) -> Result<Vec<DomainAlias>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, app_id, domain, created_at FROM domain_aliases ORDER BY app_id, domain",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DomainAlias {
                id: row.get(0)?,
                app_id: row.get(1)?,
                domain: row.get(2)?,
                created_at: parse_dt(row.get::<_, String>(3)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn portal_domains(&self, app_id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT domain FROM domain_aliases WHERE app_id = ?1 AND by_portal = 1 ORDER BY domain",
        )?;
        let rows = stmt.query_map([app_id], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn add_portal_domain(&self, app_id: &str, domain: &str) -> Result<()> {
        let alias = self.add_domain_alias(app_id, domain)?;
        self.conn.execute(
            "UPDATE domain_aliases SET by_portal = 1 WHERE id = ?1",
            [alias.id],
        )?;
        Ok(())
    }

    pub fn remove_portal_domain(&self, app_id: &str, domain: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM domain_aliases WHERE app_id = ?1 AND domain = ?2 AND by_portal = 1",
            params![app_id, domain],
        )?;
        Ok(())
    }

    pub fn delete_domain_alias(&self, id: &str) -> Result<()> {
        let changed = self
            .conn
            .execute("DELETE FROM domain_aliases WHERE id = ?1", [id])?;
        if changed == 0 {
            bail!("alias no encontrado: {}", id);
        }
        Ok(())
    }

    pub fn delete_client(&self, id: &str) -> Result<()> {
        let changed = self
            .conn
            .execute("DELETE FROM clients WHERE id = ?1", [id])?;
        if changed == 0 {
            bail!("cliente no encontrado: {}", id);
        }
        Ok(())
    }

    pub fn delete_app(&self, id: &str) -> Result<()> {
        let changed = self.conn.execute("DELETE FROM apps WHERE id = ?1", [id])?;
        if changed == 0 {
            bail!("app no encontrada: {}", id);
        }
        Ok(())
    }
}

impl Store {
    pub fn upsert_deploy_target(&self, target: &DeployTarget) -> Result<()> {
        self.conn.execute(
            "INSERT INTO deploy_targets (app_id, image, port, health_path, health_timeout_secs, volumes, memory, backup_db, created_at, networks, aliases, cpus)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(app_id) DO UPDATE SET image = excluded.image, port = excluded.port,
                health_path = excluded.health_path, health_timeout_secs = excluded.health_timeout_secs,
                volumes = excluded.volumes, memory = excluded.memory, backup_db = excluded.backup_db,
                networks = excluded.networks, aliases = excluded.aliases, cpus = excluded.cpus",
            params![
                target.app_id,
                target.image,
                target.port,
                target.health_path,
                target.health_timeout_secs as i64,
                serde_json::to_string(&target.volumes)?,
                target.memory,
                target.backup_db,
                target.created_at.to_rfc3339(),
                serde_json::to_string(&target.networks)?,
                serde_json::to_string(&target.aliases)?,
                target.cpus,
            ],
        )?;
        Ok(())
    }

    pub fn deploy_target(&self, app_id: &str) -> Result<Option<DeployTarget>> {
        let mut stmt = self.conn.prepare(
            "SELECT app_id, image, port, health_path, health_timeout_secs, volumes, memory, backup_db, created_at, networks, aliases, cpus
             FROM deploy_targets WHERE app_id = ?1",
        )?;
        let mut rows = stmt.query_map([app_id], |row| {
            let volumes: String = row.get(5)?;
            let networks: String = row.get(9)?;
            let aliases: String = row.get(10)?;
            Ok(DeployTarget {
                app_id: row.get(0)?,
                image: row.get(1)?,
                port: row.get(2)?,
                health_path: row.get(3)?,
                health_timeout_secs: row.get::<_, i64>(4)?.max(1) as u64,
                volumes: json_column(5, &volumes)?,
                memory: row.get(6)?,
                cpus: row.get(11)?,
                backup_db: row.get(7)?,
                networks: json_column(9, &networks)?,
                aliases: json_column(10, &aliases)?,
                created_at: parse_dt(row.get::<_, String>(8)?)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    pub fn put_deploy_role(&self, role: &DeployRole) -> Result<()> {
        validate_slug(&role.name)?;
        if matches!(role.name.as_str(), "blue" | "green") {
            bail!("`{}` está reservado para los colores de la web", role.name);
        }
        if role.command.is_empty() {
            bail!("el rol necesita un comando");
        }
        self.conn.execute(
            "INSERT INTO deploy_roles (app_id, name, kind, command, volumes, memory, health_cmd, replaces, timeout_secs, created_at, app_env, image_suffix, cpus)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(app_id, name) DO UPDATE SET kind = excluded.kind, command = excluded.command,
                volumes = excluded.volumes, memory = excluded.memory, health_cmd = excluded.health_cmd,
                replaces = excluded.replaces, timeout_secs = excluded.timeout_secs, app_env = excluded.app_env,
                image_suffix = excluded.image_suffix, cpus = excluded.cpus",
            params![
                role.app_id,
                role.name,
                role.kind.as_str(),
                serde_json::to_string(&role.command)?,
                serde_json::to_string(&role.volumes)?,
                role.memory,
                role.health_cmd,
                role.replaces,
                role.timeout_secs as i64,
                role.created_at.to_rfc3339(),
                role.app_env,
                role.image_suffix,
                role.cpus,
            ],
        )?;
        Ok(())
    }

    pub fn delete_deploy_role(&self, app_id: &str, name: &str) -> Result<()> {
        let changed = self.conn.execute(
            "DELETE FROM deploy_roles WHERE app_id = ?1 AND name = ?2",
            params![app_id, name],
        )?;
        if changed == 0 {
            bail!("rol no encontrado: {name}");
        }
        Ok(())
    }

    /// Roles de la app en orden de nombre: las tareas corren en ese orden.
    pub fn list_deploy_roles(&self, app_id: &str) -> Result<Vec<DeployRole>> {
        let mut stmt = self.conn.prepare(
            "SELECT app_id, name, kind, command, volumes, memory, health_cmd, replaces, timeout_secs, created_at, app_env, image_suffix, cpus
             FROM deploy_roles WHERE app_id = ?1 ORDER BY name",
        )?;
        let rows = stmt.query_map([app_id], |row| {
            let kind: String = row.get(2)?;
            let command: String = row.get(3)?;
            let volumes: String = row.get(4)?;
            Ok(DeployRole {
                app_id: row.get(0)?,
                name: row.get(1)?,
                kind: RoleKind::parse(&kind).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        e.into(),
                    )
                })?,
                command: json_column(3, &command)?,
                volumes: json_column(4, &volumes)?,
                memory: row.get(5)?,
                cpus: row.get(12)?,
                health_cmd: row.get(6)?,
                replaces: row.get(7)?,
                timeout_secs: row.get::<_, i64>(8)?.max(1) as u64,
                created_at: parse_dt(row.get::<_, String>(9)?)?,
                app_env: row.get(10)?,
                image_suffix: row.get(11)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn start_deploy(
        &self,
        app_id: &str,
        image_ref: &str,
        container: &str,
        actor: &str,
    ) -> Result<Deploy> {
        let deploy = Deploy {
            id: Uuid::new_v4().to_string(),
            app_id: app_id.to_string(),
            image_ref: image_ref.to_string(),
            container: container.to_string(),
            status: "running".to_string(),
            actor: actor.to_string(),
            message: None,
            started_at: Utc::now(),
            finished_at: None,
        };
        self.conn.execute(
            "INSERT INTO deploys (id, app_id, image_ref, container, status, actor, started_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                deploy.id,
                deploy.app_id,
                deploy.image_ref,
                deploy.container,
                deploy.status,
                deploy.actor,
                deploy.started_at.to_rfc3339()
            ],
        )?;
        Ok(deploy)
    }

    pub fn finish_deploy(&self, id: &str, status: &str, message: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE deploys SET status = ?1, message = ?2, finished_at = ?3 WHERE id = ?4",
            params![status, message, Utc::now().to_rfc3339(), id],
        )?;
        Ok(())
    }

    /// Deploys de la app, del más reciente al más antiguo.
    pub fn list_deploys(&self, app_id: &str, limit: usize) -> Result<Vec<Deploy>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, app_id, image_ref, container, status, actor, message, started_at, finished_at
             FROM deploys WHERE app_id = ?1 ORDER BY started_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![app_id, limit as i64], |row| {
            Ok(Deploy {
                id: row.get(0)?,
                app_id: row.get(1)?,
                image_ref: row.get(2)?,
                container: row.get(3)?,
                status: row.get(4)?,
                actor: row.get(5)?,
                message: row.get(6)?,
                started_at: parse_dt(row.get::<_, String>(7)?)?,
                finished_at: row.get::<_, Option<String>>(8)?.map(parse_dt).transpose()?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Crea o reemplaza una clave de deploy y las apps que puede desplegar.
    pub fn put_deploy_key(&self, name: &str, public_key: &str, app_ids: &[String]) -> Result<()> {
        self.put_key(name, public_key, "deploy", app_ids)
    }

    /// Clave de operación: sin apps; lo que puede hacer lo decide `ops-ssh`.
    pub fn put_ops_key(&self, name: &str, public_key: &str) -> Result<()> {
        self.put_key(name, public_key, "ops", &[])
    }

    pub fn key_scope(&self, name: &str) -> Result<Option<String>> {
        match self.conn.query_row(
            "SELECT scope FROM deploy_keys WHERE name = ?1",
            [name],
            |r| r.get(0),
        ) {
            Ok(scope) => Ok(Some(scope)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn put_key(&self, name: &str, public_key: &str, scope: &str, app_ids: &[String]) -> Result<()> {
        validate_slug(name)?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM deploy_keys WHERE name = ?1", [name])?;
        let id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO deploy_keys (id, name, public_key, scope, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, public_key, scope, Utc::now().to_rfc3339()],
        )?;
        for app_id in app_ids {
            tx.execute(
                "INSERT OR IGNORE INTO deploy_key_apps (key_id, app_id) VALUES (?1, ?2)",
                params![id, app_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_deploy_key(&self, name: &str) -> Result<()> {
        let changed = self
            .conn
            .execute("DELETE FROM deploy_keys WHERE name = ?1", [name])?;
        if changed == 0 {
            bail!("clave de deploy no encontrada: {}", name);
        }
        Ok(())
    }

    pub fn list_deploy_keys(&self) -> Result<Vec<DeployKey>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, public_key, scope, created_at FROM deploy_keys ORDER BY name",
        )?;
        let keys = stmt
            .query_map([], |row| {
                Ok(DeployKey {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    public_key: row.get(2)?,
                    apps: Vec::new(),
                    scope: row.get(3)?,
                    created_at: parse_dt(row.get::<_, String>(4)?)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut apps_stmt = self.conn.prepare(
            "SELECT c.slug || '/' || a.slug FROM deploy_key_apps k
             JOIN apps a ON a.id = k.app_id JOIN clients c ON c.id = a.client_id
             WHERE k.key_id = ?1 ORDER BY 1",
        )?;
        keys.into_iter()
            .map(|mut key| {
                key.apps = apps_stmt
                    .query_map([&key.id], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(key)
            })
            .collect()
    }

    pub fn deploy_key_allows(&self, key_name: &str, app_id: &str) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM deploy_key_apps k JOIN deploy_keys d ON d.id = k.key_id
             WHERE d.name = ?1 AND k.app_id = ?2 AND d.scope = 'deploy'",
            params![key_name, app_id],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn set_app_upstream(&self, app_id: &str, upstream: &str) -> Result<()> {
        validate_upstream(upstream)?;
        let changed = self.conn.execute(
            "UPDATE apps SET upstream = ?1 WHERE id = ?2",
            params![upstream, app_id],
        )?;
        if changed == 0 {
            bail!("app no encontrada: {}", app_id);
        }
        Ok(())
    }
}

impl Store {
    pub fn add_stack(
        &self,
        name: &str,
        dir: &std::path::Path,
        project: &str,
        compose_files: &[std::path::PathBuf],
        env_file: Option<&std::path::Path>,
    ) -> Result<Stack> {
        if compose_files
            .iter()
            .any(|f| f.to_string_lossy().contains('\n'))
        {
            color_eyre::eyre::bail!(
                "un archivo de compose no puede tener saltos de línea en su ruta"
            );
        }
        validate_slug(name)?;
        let stack = Stack {
            id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            dir: dir.to_path_buf(),
            project: project.to_string(),
            compose_files: compose_files.to_vec(),
            env_file: env_file.map(|p| p.to_path_buf()),
            created_at: Utc::now(),
        };
        let path = |p: &Option<std::path::PathBuf>| p.as_ref().map(|p| p.display().to_string());
        self.conn
            .execute(
                "INSERT INTO stacks (id, name, dir, project, compose_file, env_file, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    stack.id,
                    stack.name,
                    stack.dir.display().to_string(),
                    stack.project,
                    join_paths(&stack.compose_files),
                    path(&stack.env_file),
                    stack.created_at.to_rfc3339()
                ],
            )
            .map_err(|e| match e {
                rusqlite::Error::SqliteFailure(f, _)
                    if f.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    color_eyre::eyre::eyre!("ya existe un stack llamado {name}")
                }
                other => other.into(),
            })?;
        Ok(stack)
    }

    pub fn list_stacks(&self) -> Result<Vec<Stack>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, dir, project, compose_file, env_file, created_at
             FROM stacks ORDER BY name",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let compose: Option<String> = row.get(4)?;
                let env: Option<String> = row.get(5)?;
                Ok(Stack {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    dir: std::path::PathBuf::from(row.get::<_, String>(2)?),
                    project: row.get(3)?,
                    compose_files: split_paths(compose.as_deref()),
                    env_file: env.map(std::path::PathBuf::from),
                    created_at: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn stack(&self, name: &str) -> Result<Stack> {
        self.list_stacks()?
            .into_iter()
            .find(|s| s.name == name)
            .ok_or_else(|| {
                color_eyre::eyre::eyre!("stack no encontrado: {name} (hostingctl stack list)")
            })
    }

    pub fn delete_stack(&self, name: &str) -> Result<()> {
        let changed = self
            .conn
            .execute("DELETE FROM stacks WHERE name = ?1", [name])?;
        if changed == 0 {
            bail!("stack no encontrado: {name}");
        }
        Ok(())
    }
}

/// Valida una dirección de sitio y deja el host en minúsculas: va tal cual al
/// Caddyfile, así que un espacio, `{` o un salto de línea romperían (o
/// inyectarían) la config de todos los sitios. Forma: `[http(s)://]host[:puerto][/ruta]`,
/// con `*.` al inicio para comodines. Los dominios con tildes van en punycode (`xn--`).
pub fn normalize_domain(value: &str) -> Result<String> {
    let invalid = || {
        eyre!(
            "dominio inválido `{value}`; usa [https://]host[:puerto][/ruta] con a-z, 0-9, - y . (tildes en punycode xn--)"
        )
    };
    let raw = value.trim();
    let lower = raw.to_ascii_lowercase();
    let (scheme, rest) = if lower.starts_with("https://") {
        ("https://", &raw["https://".len()..])
    } else if lower.starts_with("http://") {
        ("http://", &raw["http://".len()..])
    } else {
        ("", raw)
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port
        && (port.is_empty() || port.len() > 5 || !port.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(invalid());
    }
    let host = host.to_ascii_lowercase();
    let labels = host.strip_prefix("*.").unwrap_or(&host);
    let host_ok = !labels.is_empty()
        && host.len() <= 253
        && labels.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        });
    let path_ok = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | '~' | '%'));
    if !host_ok || !path_ok {
        return Err(invalid());
    }
    let port = port.map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!("{scheme}{host}{port}{path}"))
}

/// Destino de `reverse_proxy`: `host:puerto`, `[ipv6]:puerto` o una URL
/// `http(s)://host[:puerto]`. Como el dominio, va sin escapar al Caddyfile.
pub fn validate_upstream(value: &str) -> Result<()> {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .unwrap_or(value);
    let ok = !rest.is_empty()
        && value.len() <= 255
        && !rest.contains('/')
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'));
    if !ok {
        bail!("upstream inválido `{value}`; usa host:puerto o http(s)://host[:puerto]");
    }
    Ok(())
}

/// Caddy no acepta dos sitios con la misma dirección: un dominio no puede ser a la
/// vez el de una app y alias de otra (ni repetirse con otras mayúsculas).
fn domain_taken(store: &Store, domain: &str, except_app: Option<&str>) -> Result<bool> {
    let apps: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM apps WHERE lower(domain) = ?1 AND id IS NOT ?2",
        params![domain, except_app],
        |r| r.get(0),
    )?;
    let aliases: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM domain_aliases WHERE lower(domain) = ?1",
        params![domain],
        |r| r.get(0),
    )?;
    Ok(apps + aliases > 0)
}

pub fn validate_slug(value: &str) -> Result<()> {
    let ok = !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !ok {
        bail!("slug inválido `{}`; usa solo a-z, 0-9, - y _", value);
    }
    Ok(())
}

pub fn ensure_identifier(value: &str) -> Result<()> {
    let ok = !value.is_empty()
        && value.len() <= 64
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok {
        bail!(
            "identificador inválido `{}`; usa solo letras, números y _",
            value
        );
    }
    Ok(())
}

pub struct ProvisionedDb {
    pub database: String,
    pub username: String,
    pub host: String,
    pub password: String,
}

pub fn convention_names(client: &str, app: &str, env: &str) -> Result<(String, String)> {
    validate_slug(client)?;
    validate_slug(app)?;
    validate_slug(env)?;
    Ok((
        format!(
            "{}_{}_{}",
            client.replace('-', "_"),
            app.replace('-', "_"),
            env.replace('-', "_")
        ),
        format!(
            "{}_{}_user",
            client.replace('-', "_"),
            app.replace('-', "_")
        ),
    ))
}

fn json_column(index: usize, raw: &str) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn parse_dt(raw: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

/// Archivos de compose de un stack en la columna `compose_file`: uno por línea.
fn join_paths(files: &[std::path::PathBuf]) -> Option<String> {
    (!files.is_empty()).then(|| {
        files
            .iter()
            .map(|f| f.display().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn split_paths(column: Option<&str>) -> Vec<std::path::PathBuf> {
    column
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(std::path::PathBuf::from)
        .collect()
}

/// Permiso de un workflow de GitHub para desplegar por OIDC (`deploy oidc-add`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcGrant {
    pub name: String,
    /// `dueño/repo`, como el claim `repository`.
    pub repository: String,
    /// Id numérico del repo (claim `repository_id`): un repo borrado y vuelto a
    /// crear con el mismo nombre no hereda el permiso.
    pub repository_id: String,
    /// Claim `ref`, p. ej. `refs/heads/main`.
    pub git_ref: String,
    /// Entorno de GitHub exigido (claim `environment`); `None` acepta cualquiera.
    pub environment: Option<String>,
    /// Claim `job_workflow_ref`: el workflow que corre el job.
    pub workflow: String,
    pub target: OidcTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OidcTarget {
    /// App de hostingctl, como `cliente/app`, con su id.
    App { app_id: String, label: String },
    /// Script del servidor que recibe `deploy <commit> <actor>`.
    Hook(std::path::PathBuf),
}

impl Store {
    /// Habilita (o cambia) el portal para una app.
    pub fn put_app_service(
        &self,
        app_id: &str,
        kind: &str,
        container: &str,
        env_key: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_services (app_id, kind, container, env_key) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(app_id, kind) DO UPDATE SET container = excluded.container,
             env_key = excluded.env_key, last_backup_at = NULL, last_backup_bytes = NULL",
            params![app_id, kind, container, env_key],
        )?;
        Ok(())
    }

    pub fn app_services(&self, app_id: &str) -> Result<Vec<AppService>> {
        let mut stmt = self.conn.prepare(
            "SELECT kind, container, env_key, last_backup_at, last_backup_bytes
             FROM app_services WHERE app_id = ?1 ORDER BY kind",
        )?;
        let rows = stmt.query_map([app_id], |r| {
            Ok(AppService {
                kind: r.get(0)?,
                container: r.get(1)?,
                env_key: r.get(2)?,
                last_backup_at: r.get(3)?,
                last_backup_bytes: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn app_service(&self, app_id: &str, kind: &str) -> Result<Option<AppService>> {
        Ok(self
            .app_services(app_id)?
            .into_iter()
            .find(|s| s.kind == kind))
    }

    pub fn set_app_service_backup(&self, app_id: &str, kind: &str, bytes: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE app_services SET last_backup_at = ?3, last_backup_bytes = ?4
             WHERE app_id = ?1 AND kind = ?2",
            params![app_id, kind, Utc::now().to_rfc3339(), bytes as i64],
        )?;
        Ok(())
    }

    pub fn set_app_service_restored(&self, app_id: &str, kind: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE app_services SET restored_at = ?3 WHERE app_id = ?1 AND kind = ?2",
            params![app_id, kind, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn app_service_restored(&self, app_id: &str, kind: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row(
            "SELECT restored_at FROM app_services WHERE app_id = ?1 AND kind = ?2",
            params![app_id, kind],
            |r| r.get(0),
        )?)
    }

    /// Anota un respaldo (uno por archivo: repetirlo el mismo día lo reemplaza).
    pub fn put_app_backup(&self, app_id: &str, kind: &str, path: &Path, bytes: u64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO app_backups (app_id, kind, path, at, bytes) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                app_id,
                kind,
                path.display().to_string(),
                Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                bytes as i64
            ],
        )?;
        Ok(())
    }

    /// `(fecha, archivo, bytes)`, del más nuevo al más viejo.
    pub fn app_backups(&self, app_id: &str, kind: &str) -> Result<Vec<(String, PathBuf, u64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT at, path, bytes FROM app_backups WHERE app_id = ?1 AND kind = ?2 ORDER BY at DESC",
        )?;
        let rows = stmt.query_map(params![app_id, kind], |r| {
            Ok((
                r.get(0)?,
                PathBuf::from(r.get::<_, String>(1)?),
                r.get::<_, i64>(2)? as u64,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn app_backup(&self, app_id: &str, kind: &str, at: &str) -> Result<Option<PathBuf>> {
        Ok(self
            .app_backups(app_id, kind)?
            .into_iter()
            .find(|(when, _, _)| when == at)
            .map(|(_, path, _)| path))
    }

    pub fn delete_app_backup(&self, app_id: &str, kind: &str, path: &Path) -> Result<()> {
        self.conn.execute(
            "DELETE FROM app_backups WHERE app_id = ?1 AND kind = ?2 AND path = ?3",
            params![app_id, kind, path.display().to_string()],
        )?;
        Ok(())
    }

    pub fn delete_app_service(&self, app_id: &str, kind: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM app_services WHERE app_id = ?1 AND kind = ?2",
            params![app_id, kind],
        )? > 0)
    }

    pub fn put_usage(
        &self,
        app_id: &str,
        process: &str,
        at: DateTime<Utc>,
        sample: &crate::usage::Sample,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_usage (app_id, process, at, memory, memory_limit, cpu)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                app_id,
                process,
                at.to_rfc3339(),
                sample.memory as i64,
                sample.limit as i64,
                sample.cpu
            ],
        )?;
        Ok(())
    }

    pub fn prune_usage(&self, before: DateTime<Utc>) -> Result<()> {
        self.conn
            .execute("DELETE FROM app_usage WHERE at < ?1", [before.to_rfc3339()])?;
        Ok(())
    }

    /// Procesos cuyas muestras desde `since` (tres o más) pasan todas de
    /// `ratio` de su límite de memoria.
    pub fn memory_above(
        &self,
        app_id: &str,
        since: DateTime<Utc>,
        ratio: f64,
    ) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT process FROM app_usage
             WHERE app_id = ?1 AND at >= ?2 AND memory_limit > 0
             GROUP BY process
             HAVING COUNT(*) >= 3 AND MIN(memory * 1.0 / memory_limit) >= ?3
             ORDER BY process",
        )?;
        let rows = stmt.query_map(params![app_id, since.to_rfc3339(), ratio], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Por proceso: su última muestra y la memoria máxima desde `since`.
    pub fn usage_since(
        &self,
        app_id: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, crate::usage::Sample, u64)>> {
        // En SQLite las columnas sueltas junto a MAX(at) son las de esa fila.
        let mut stmt = self.conn.prepare(
            "SELECT process, MAX(at), memory, memory_limit, cpu,
                    (SELECT MAX(p.memory) FROM app_usage p
                     WHERE p.app_id = u.app_id AND p.process = u.process AND p.at >= ?2)
             FROM app_usage u WHERE app_id = ?1 AND at >= ?2
             GROUP BY process ORDER BY process",
        )?;
        let rows = stmt.query_map(params![app_id, since.to_rfc3339()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                crate::usage::Sample {
                    memory: r.get::<_, i64>(2)? as u64,
                    limit: r.get::<_, i64>(3)? as u64,
                    cpu: r.get(4)?,
                },
                r.get::<_, i64>(5)? as u64,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn set_client_tenant(&self, client_id: &str, tenant: bool) -> Result<()> {
        if tenant {
            self.conn.execute(
                "INSERT OR IGNORE INTO tenant_clients (client_id, created_at) VALUES (?1, ?2)",
                params![client_id, Utc::now().to_rfc3339()],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM tenant_clients WHERE client_id = ?1",
                [client_id],
            )?;
        }
        Ok(())
    }

    pub fn client_is_tenant(&self, slug: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tenant_clients t
             JOIN clients c ON c.id = t.client_id WHERE c.slug = ?1)",
            [slug],
            |r| r.get(0),
        )?)
    }

    pub fn set_client_admin(&self, client_id: &str, admin: bool) -> Result<()> {
        if admin {
            self.conn.execute(
                "INSERT OR IGNORE INTO admin_clients (client_id, created_at) VALUES (?1, ?2)",
                params![client_id, Utc::now().to_rfc3339()],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM admin_clients WHERE client_id = ?1",
                [client_id],
            )?;
        }
        Ok(())
    }

    pub fn client_is_admin(&self, slug: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM admin_clients a
             JOIN clients c ON c.id = a.client_id WHERE c.slug = ?1)",
            [slug],
            |r| r.get(0),
        )?)
    }

    pub fn put_portal_grant(&self, app_id: &str, env_keys: &[String]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_portal_grants (app_id, env_keys, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(app_id) DO UPDATE SET env_keys = excluded.env_keys",
            params![
                app_id,
                serde_json::to_string(env_keys)?,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// Las variables que el portal puede cambiar; `None` si la app no está habilitada.
    pub fn portal_grant(&self, app_id: &str) -> Result<Option<Vec<String>>> {
        let mut stmt = self
            .conn
            .prepare("SELECT env_keys FROM app_portal_grants WHERE app_id = ?1")?;
        let mut rows = stmt.query([app_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(serde_json::from_str(&row.get::<_, String>(0)?)?)),
            None => Ok(None),
        }
    }

    pub fn delete_portal_grant(&self, app_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM app_portal_grants WHERE app_id = ?1", [app_id])?
            > 0)
    }

    pub fn put_oidc_grant(&self, grant: &OidcGrant) -> Result<()> {
        validate_slug(&grant.name)?;
        let (app_id, hook) = match &grant.target {
            OidcTarget::App { app_id, .. } => (Some(app_id.clone()), None),
            OidcTarget::Hook(path) => (None, Some(path.to_string_lossy().into_owned())),
        };
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM deploy_oidc_grants WHERE name = ?1",
            [&grant.name],
        )?;
        tx.execute(
            "INSERT INTO deploy_oidc_grants
               (id, name, repository, repository_id, git_ref, environment, workflow, app_id, hook, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                Uuid::new_v4().to_string(),
                grant.name,
                grant.repository,
                grant.repository_id,
                grant.git_ref,
                grant.environment,
                grant.workflow,
                app_id,
                hook,
                Utc::now().to_rfc3339()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_oidc_grants(&self) -> Result<Vec<OidcGrant>> {
        let mut stmt = self.conn.prepare(
            "SELECT g.name, g.repository, g.repository_id, g.git_ref, g.environment, g.workflow,
                    g.app_id, c.slug || '/' || a.slug, g.hook
               FROM deploy_oidc_grants g
               LEFT JOIN apps a ON a.id = g.app_id
               LEFT JOIN clients c ON c.id = a.client_id
              ORDER BY g.name",
        )?;
        let rows = stmt.query_map([], |r| {
            let app_id: Option<String> = r.get(6)?;
            let label: Option<String> = r.get(7)?;
            let hook: Option<String> = r.get(8)?;
            let target = match (app_id, hook) {
                (Some(app_id), _) => OidcTarget::App {
                    app_id,
                    label: label.unwrap_or_default(),
                },
                (None, hook) => {
                    OidcTarget::Hook(std::path::PathBuf::from(hook.unwrap_or_default()))
                }
            };
            Ok(OidcGrant {
                name: r.get(0)?,
                repository: r.get(1)?,
                repository_id: r.get(2)?,
                git_ref: r.get(3)?,
                environment: r.get(4)?,
                workflow: r.get(5)?,
                target,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_oidc_grant(&self, name: &str) -> Result<()> {
        let n = self
            .conn
            .execute("DELETE FROM deploy_oidc_grants WHERE name = ?1", [name])?;
        if n == 0 {
            bail!("no existe el permiso OIDC `{name}`");
        }
        Ok(())
    }

    /// Registra el `jti` de un token. Falso si ya se había usado: el token no
    /// vale una segunda vez aunque siga vigente.
    pub fn claim_oidc_jti(&self, jti: &str, expires_at: i64, now: i64) -> Result<bool> {
        self.conn
            .execute("DELETE FROM deploy_oidc_jti WHERE expires_at < ?1", [now])?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO deploy_oidc_jti (jti, expires_at) VALUES (?1, ?2)",
            params![jti, expires_at],
        )?;
        Ok(inserted == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_slug_accepts_safe_values() {
        assert!(validate_slug("porteroseguro").is_ok());
        assert!(validate_slug("cliente-123").is_ok());
        assert!(validate_slug("cliente_123").is_ok());
    }

    #[test]
    fn validate_slug_rejects_unsafe_values() {
        assert!(validate_slug("").is_err());
        assert!(validate_slug("PorteroSeguro").is_err());
        assert!(validate_slug("portero seguro").is_err());
        assert!(validate_slug("../x").is_err());
    }

    #[test]
    fn migrations_set_user_version() {
        let tmp = tempfile();
        let store = Store::open(&tmp).unwrap();
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
    }

    #[test]
    fn a_client_is_marked_for_the_admin_and_unmarked() {
        let tmp = tempfile();
        let store = Store::open(&tmp).unwrap();
        let client = store.add_client("nubit", "Nubit", None).unwrap();
        store.add_client("acme", "Acme", None).unwrap();
        assert!(!store.client_is_admin("nubit").unwrap());
        store.set_client_admin(&client.id, true).unwrap();
        store.set_client_admin(&client.id, true).unwrap();
        assert!(store.client_is_admin("nubit").unwrap());
        assert!(!store.client_is_admin("acme").unwrap());
        assert!(!store.client_is_tenant("nubit").unwrap());
        store.set_client_admin(&client.id, false).unwrap();
        assert!(!store.client_is_admin("nubit").unwrap());
    }

    #[test]
    fn stacks_keep_several_compose_files_in_order() {
        let tmp = tempfile();
        let store = Store::open(&tmp).unwrap();
        let dir = std::path::Path::new("/opt/stacks/vinka");
        let files = vec![dir.join("compose.yml"), dir.join("limits.yml")];
        store
            .add_stack("vinka", dir, "vinka", &files, None)
            .unwrap();
        store.add_stack("solo", dir, "solo", &[], None).unwrap();
        assert_eq!(store.stack("vinka").unwrap().compose_files, files);
        assert!(store.stack("solo").unwrap().compose_files.is_empty());
        let bad = [std::path::PathBuf::from("/a\nb.yml")];
        assert!(store.add_stack("malo", dir, "malo", &bad, None).is_err());
    }

    #[test]
    fn migrations_are_idempotent() {
        let tmp = tempfile();
        Store::open(&tmp).unwrap();
        // opening again must not fail
        Store::open(&tmp).unwrap();
    }

    #[test]
    fn reassign_database_grant_moves_client_and_app_metadata() {
        let tmp = tempfile();
        let store = Store::open(&tmp).unwrap();
        let original = store.add_client("original", "Original", None).unwrap();
        let target = store.add_client("target", "Target", None).unwrap();
        store
            .add_app("target", "web", "target.test", "target:8080")
            .unwrap();
        let server = store
            .add_db_server("mariadb", "mariadb", "127.0.0.1", 3306)
            .unwrap();
        store
            .record_grant(
                &server.id,
                &original.slug,
                None,
                "prod",
                "wrong_db",
                "wrong_user",
                "%",
            )
            .unwrap();
        let grant = store.list_database_grants().unwrap().remove(0);

        store
            .reassign_database_grant(&grant.id, &target.slug, Some("web"), Some("staging"))
            .unwrap();

        let grant = store.list_database_grants().unwrap().remove(0);
        assert_eq!(grant.client_slug, "target");
        assert_eq!(grant.app_slug.as_deref(), Some("web"));
        assert_eq!(grant.env, "staging");
    }

    #[test]
    fn domains_are_validated_and_lowercased() {
        for (input, expected) in [
            ("Example.COM", "example.com"),
            ("  www.example.com ", "www.example.com"),
            ("nubit.io/vinka", "nubit.io/vinka"),
            ("app.illari.pe/", "app.illari.pe/"),
            ("*.efact.app/", "*.efact.app/"),
            (
                "HTTP://Example.com:8080/Ruta",
                "http://example.com:8080/Ruta",
            ),
            ("xn--caf-dma.pe", "xn--caf-dma.pe"),
        ] {
            assert_eq!(normalize_domain(input).unwrap(), expected, "{input}");
        }
        for bad in [
            "",
            "a.com b.com",
            "a.com {\n respond 1\n}",
            "a.com\nevil.com",
            "a.com#x",
            "-a.com",
            "a..com",
            "café.pe",
            "a.com:",
            "a.com:99999x",
            "*.",
        ] {
            assert!(normalize_domain(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn upstreams_are_validated() {
        for ok in [
            "web:80",
            "nubit_vinka_live:80",
            "https://api.example.com",
            "[::1]:8080",
        ] {
            validate_upstream(ok).unwrap();
        }
        for bad in ["", "web:80 evil:80", "web:80\n}", "http://x/path", "a{b}"] {
            assert!(validate_upstream(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_domain_is_unique_across_apps_and_aliases_ignoring_case() {
        let store = Store::open(&tempfile()).unwrap();
        store.add_client("c", "C", None).unwrap();
        let web = store
            .add_app("c", "web", "Web.Example.com", "web:80")
            .unwrap();
        assert_eq!(web.domain, "web.example.com");
        assert!(
            store
                .add_app("c", "dup", "WEB.example.com", "dup:80")
                .is_err()
        );
        store
            .add_domain_alias(&web.id, "WWW.web.example.com")
            .unwrap();
        assert!(
            store
                .add_domain_alias(&web.id, "www.web.example.com")
                .is_err()
        );
        assert!(
            store
                .add_app("c", "other", "www.web.example.com", "o:80")
                .is_err()
        );
        // Editar la app conservando su propio dominio sigue funcionando.
        store
            .update_app(&web.id, "c", "web", "web.example.com", "web:8080", None)
            .unwrap();
    }

    #[test]
    fn colliding_convention_names_of_another_client_are_refused() {
        let store = Store::open(&tempfile()).unwrap();
        store.add_client("foo-bar", "A", None).unwrap();
        store.add_client("foo", "B", None).unwrap();
        store.add_app("foo-bar", "web", "a.test", "a:80").unwrap();
        store.add_app("foo", "bar-web", "b.test", "b:80").unwrap();
        let server = store
            .add_db_server("maria", "mariadb", "127.0.0.1", 3306)
            .unwrap();
        let (db, user) = convention_names("foo-bar", "web", "prod").unwrap();
        store
            .record_grant(&server.id, "foo-bar", Some("web"), "prod", &db, &user, "%")
            .unwrap();

        let (db2, user2) = convention_names("foo", "bar-web", "prod").unwrap();
        assert_eq!(db, db2);
        let err = store
            .ensure_db_names_free("maria", "foo", Some("bar-web"), &db2, &user2)
            .unwrap_err();
        assert!(err.to_string().contains("foo-bar/web"), "{err}");

        // El dueño puede volver a provisionar (otro env reusa el usuario de la app).
        store
            .ensure_db_names_free("maria", "foo-bar", Some("web"), &db, &user)
            .unwrap();
        store
            .ensure_db_names_free(
                "maria",
                "foo-bar",
                Some("web"),
                "foo_bar_web_staging",
                &user,
            )
            .unwrap();
        // En otro server los nombres están libres.
        store
            .ensure_db_names_free("otro", "foo", Some("bar-web"), &db2, &user2)
            .unwrap();
    }

    #[test]
    fn ops_keys_cannot_deploy_and_report_their_scope() {
        let store = Store::open(&tempfile()).unwrap();
        store.add_client("nubit", "Nubit", None).unwrap();
        let app = store
            .add_app("nubit", "web", "web.example.com", "web:80")
            .unwrap();
        store.put_ops_key("claude", "ssh-ed25519 AAAAops").unwrap();
        assert_eq!(store.key_scope("claude").unwrap().as_deref(), Some("ops"));
        assert_eq!(store.key_scope("nadie").unwrap(), None);
        assert!(!store.deploy_key_allows("claude", &app.id).unwrap());
        store
            .put_deploy_key("gha", "ssh-ed25519 AAAAgha", std::slice::from_ref(&app.id))
            .unwrap();
        assert_eq!(store.key_scope("gha").unwrap().as_deref(), Some("deploy"));
        let keys = store.list_deploy_keys().unwrap();
        assert_eq!(
            keys.iter().find(|k| k.name == "claude").unwrap().scope,
            "ops"
        );
    }

    #[test]
    fn oidc_grants_round_trip_and_die_with_their_app() {
        let path = tempfile();
        let store = Store::open(&path).unwrap();
        store.add_client("nubit", "Nubit", None).unwrap();
        let web = store
            .add_app("nubit", "web", "web.example.com", "web:80")
            .unwrap();
        let grant = OidcGrant {
            name: "web".into(),
            repository: "nubitio/web".into(),
            repository_id: "1".into(),
            git_ref: "refs/heads/main".into(),
            environment: Some("production".into()),
            workflow: "nubitio/.github/.github/workflows/d.yml@refs/heads/main".into(),
            target: OidcTarget::App {
                app_id: web.id.clone(),
                label: "nubit/web".into(),
            },
        };
        store.put_oidc_grant(&grant).unwrap();
        let hook = OidcGrant {
            name: "dimexa".into(),
            environment: None,
            target: OidcTarget::Hook("/usr/local/bin/dimexa-deploy".into()),
            ..grant.clone()
        };
        store.put_oidc_grant(&hook).unwrap();
        assert_eq!(store.list_oidc_grants().unwrap(), vec![hook.clone(), grant]);

        store.delete_app(&web.id).unwrap();
        assert_eq!(store.list_oidc_grants().unwrap(), vec![hook]);
        store.delete_oidc_grant("dimexa").unwrap();
        assert!(store.delete_oidc_grant("dimexa").is_err());
    }

    #[test]
    fn an_oidc_token_id_is_accepted_once_until_it_expires() {
        let store = Store::open(&tempfile()).unwrap();
        assert!(store.claim_oidc_jti("a", 100, 50).unwrap());
        assert!(!store.claim_oidc_jti("a", 100, 60).unwrap());
        // Vencido, se purga; GitHub no repite jti, pero no crece sin fin.
        assert!(store.claim_oidc_jti("b", 300, 200).unwrap());
        let left: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM deploy_oidc_jti", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1);
    }

    #[test]
    fn deploy_keys_only_allow_granted_apps() {
        let path = tempfile();
        let store = Store::open(&path).unwrap();
        store.add_client("nubit", "Nubit", None).unwrap();
        let web = store
            .add_app("nubit", "web", "web.example.com", "web:80")
            .unwrap();
        let api = store
            .add_app("nubit", "api", "api.example.com", "api:80")
            .unwrap();

        store
            .put_deploy_key("gha-web", "ssh-ed25519 AAAA", std::slice::from_ref(&web.id))
            .unwrap();

        assert!(store.deploy_key_allows("gha-web", &web.id).unwrap());
        assert!(!store.deploy_key_allows("gha-web", &api.id).unwrap());
        assert!(!store.deploy_key_allows("other", &web.id).unwrap());
        assert_eq!(store.list_deploy_keys().unwrap()[0].apps, vec!["nubit/web"]);

        // Reemplazar la clave reemplaza también sus permisos.
        store
            .put_deploy_key("gha-web", "ssh-ed25519 BBBB", std::slice::from_ref(&api.id))
            .unwrap();
        assert!(!store.deploy_key_allows("gha-web", &web.id).unwrap());
        assert!(store.deploy_key_allows("gha-web", &api.id).unwrap());
    }

    #[test]
    fn deploy_target_round_trips_and_history_is_newest_first() {
        let path = tempfile();
        let store = Store::open(&path).unwrap();
        store.add_client("nubit", "Nubit", None).unwrap();
        let app = store
            .add_app("nubit", "web", "web.example.com", "web:80")
            .unwrap();
        store
            .upsert_deploy_target(&DeployTarget {
                app_id: app.id.clone(),
                image: "ghcr.io/nubitio/web".into(),
                port: 8080,
                health_path: Some("/health".into()),
                health_timeout_secs: 60,
                volumes: vec!["/srv/web:/data".into()],
                memory: Some("512m".into()),
                cpus: Some("2".into()),
                backup_db: true,
                networks: vec!["web_default".into()],
                aliases: vec!["php".into()],
                created_at: Utc::now(),
            })
            .unwrap();
        let target = store.deploy_target(&app.id).unwrap().unwrap();
        assert_eq!(target.port, 8080);
        assert_eq!(target.volumes, vec!["/srv/web:/data"]);
        assert_eq!(target.networks, vec!["web_default"]);
        assert_eq!(target.aliases, vec!["php"]);
        assert_eq!(target.cpus.as_deref(), Some("2"));
        assert!(target.backup_db);

        let role = |name: &str, kind| DeployRole {
            app_id: app.id.clone(),
            name: name.into(),
            kind,
            command: vec![
                "php".into(),
                "bin/console".into(),
                "messenger:consume".into(),
            ],
            volumes: vec![],
            memory: Some("256m".into()),
            cpus: None,
            health_cmd: None,
            replaces: Some("web-worker-1".into()),
            timeout_secs: 30,
            app_env: name != "migrate",
            image_suffix: None,
            created_at: Utc::now(),
        };
        store
            .put_deploy_role(&role("worker", RoleKind::Worker))
            .unwrap();
        store
            .put_deploy_role(&role("migrate", RoleKind::Task))
            .unwrap();
        assert!(
            store
                .put_deploy_role(&role("blue", RoleKind::Worker))
                .is_err()
        );
        let mut no_command = role("cron", RoleKind::Worker);
        no_command.command.clear();
        assert!(store.put_deploy_role(&no_command).is_err());
        let roles = store.list_deploy_roles(&app.id).unwrap();
        assert_eq!(roles.len(), 2);
        assert_eq!(roles[0].name, "migrate");
        assert_eq!(roles[0].kind, RoleKind::Task);
        assert!(!roles[0].app_env);
        assert!(roles[1].app_env);
        assert_eq!(roles[1].command[2], "messenger:consume");
        assert_eq!(roles[1].replaces.as_deref(), Some("web-worker-1"));
        store.delete_deploy_role(&app.id, "migrate").unwrap();
        assert!(store.delete_deploy_role(&app.id, "migrate").is_err());
        assert_eq!(store.list_deploy_roles(&app.id).unwrap().len(), 1);

        let first = store
            .start_deploy(&app.id, "img:1", "c_blue", "me")
            .unwrap();
        store.finish_deploy(&first.id, "succeeded", None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        store
            .start_deploy(&app.id, "img:2", "c_green", "me")
            .unwrap();
        let history = store.list_deploys(&app.id, 10).unwrap();
        assert_eq!(history[0].image_ref, "img:2");
        assert_eq!(history[1].status, "succeeded");
    }

    fn tempfile() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("hostingctl-test-{}.sqlite3", uuid::Uuid::new_v4()))
    }
}
