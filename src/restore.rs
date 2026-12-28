//! Volver una base a un respaldo anterior. Se carga aparte y solo si entra
//! completo se intercambian los nombres: la base de antes queda guardada y se
//! puede volver a ella.

use std::{
    fs::File,
    io,
    process::{Command, Stdio},
};

use color_eyre::eyre::{Context, Result, bail, eyre};
use flate2::read::GzDecoder;

use crate::store::{App, Store};

/// El punto que deshace la última restauración.
pub const PREVIOUS: &str = "previous";
const RESTORING: &str = "_restoring";
const BEFORE: &str = "_before_restore";
/// Objetos del cliente que no son del usuario con el que se restaura: el
/// volcado no lleva dueños, así que cambiarían de manos.
const FOREIGN_OWNERS: &str = "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
     WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
     AND pg_get_userbyid(c.relowner) <> current_user";

/// Restaura `at` en el servicio y anota que se puede deshacer.
pub fn restore(store: &Store, app: &App, kind: &str, at: &str) -> Result<()> {
    swap(store, app, kind, at)?;
    store.set_app_service_restored(&app.id, kind)
}

fn swap(store: &Store, app: &App, kind: &str, at: &str) -> Result<()> {
    let service = store
        .app_service(&app.id, kind)?
        .ok_or_else(|| eyre!("la app no tiene ese servicio"))?;
    let server = Server {
        container: &service.container,
    };
    let database = server.database()?;
    let before = format!("{database}{BEFORE}");
    let restoring = format!("{database}{RESTORING}");
    if at == PREVIOUS {
        if !server.exists(&before)? {
            bail!("no hay una restauración que deshacer");
        }
        // Lo actual pasa a ser lo anterior: deshacer también se puede deshacer.
        return server.sql(
            "postgres",
            &[
                &close(&database),
                &terminate(&database),
                &terminate(&before),
                "BEGIN",
                &rename(&database, &restoring),
                &rename(&before, &database),
                &rename(&restoring, &before),
                "COMMIT",
                &open(&database),
            ],
        );
    }
    let path = store
        .app_backup(&app.id, kind, at)?
        .filter(|path| path.is_file())
        .ok_or_else(|| eyre!("ese respaldo ya no existe"))?;
    let foreign = server.query(&database, FOREIGN_OWNERS)?;
    if foreign != "0" {
        bail!("la base tiene objetos de otros usuarios: la restaura el operador");
    }
    server.sql("postgres", &[&drop_database(&restoring)])?;
    server.sql(
        "postgres",
        &[&format!("CREATE DATABASE {restoring} TEMPLATE template0")],
    )?;
    let loaded = server.load(&restoring, File::open(&path)?);
    if let Err(err) = loaded {
        server.sql("postgres", &[&drop_database(&restoring)])?;
        return Err(err.wrap_err("el respaldo no entró completo: la base sigue como estaba"));
    }
    server.sql("postgres", &[&drop_database(&before)])?;
    let swap = server.sql(
        "postgres",
        &[
            &close(&database),
            &terminate(&database),
            "BEGIN",
            &rename(&database, &before),
            &rename(&restoring, &database),
            "COMMIT",
        ],
    );
    if swap.is_err() {
        server.sql("postgres", &[&open(&database)])?;
    }
    swap
}

fn close(database: &str) -> String {
    format!("ALTER DATABASE {database} ALLOW_CONNECTIONS false")
}

fn open(database: &str) -> String {
    format!("ALTER DATABASE {database} ALLOW_CONNECTIONS true")
}

fn terminate(database: &str) -> String {
    format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{database}' AND pid <> pg_backend_pid()"
    )
}

fn rename(from: &str, to: &str) -> String {
    format!("ALTER DATABASE {from} RENAME TO {to}")
}

fn drop_database(database: &str) -> String {
    format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)")
}

struct Server<'a> {
    container: &'a str,
}

impl Server<'_> {
    fn psql(&self, database: &str) -> Command {
        let mut command = Command::new("docker");
        command.args([
            "exec",
            "-i",
            self.container,
            "sh",
            "-c",
            // `$1` es la base; lo demás (`-c …`) pasa tal cual a psql.
            "db=$1; shift; exec psql -X -q -At -v ON_ERROR_STOP=1 -U \"$POSTGRES_USER\" -d \"$db\" \"$@\"",
            "psql",
            database,
        ]);
        command
    }

    /// El nombre de la base de la app, apto para escribirlo en SQL.
    fn database(&self) -> Result<String> {
        let out = Command::new("docker")
            .args([
                "exec",
                self.container,
                "sh",
                "-c",
                "printf %s \"${POSTGRES_DB:-$POSTGRES_USER}\"",
            ])
            .output()?;
        let name = String::from_utf8_lossy(&out.stdout).into_owned();
        if !out.status.success() || !plain(&name) {
            bail!("no sé restaurar la base de {}", self.container);
        }
        Ok(name)
    }

    /// Una sentencia por `-c`: así `CREATE` y `DROP` no van en una transacción.
    fn sql(&self, database: &str, statements: &[&str]) -> Result<()> {
        let mut command = self.psql(database);
        for statement in statements {
            command.args(["-c", statement]);
        }
        let out = command.output().wrap_err("docker exec")?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    fn query(&self, database: &str, statement: &str) -> Result<String> {
        let out = self.psql(database).args(["-c", statement]).output()?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn exists(&self, database: &str) -> Result<bool> {
        let found = self.query(
            "postgres",
            &format!("SELECT count(*) FROM pg_database WHERE datname = '{database}'"),
        )?;
        Ok(found == "1")
    }

    fn load(&self, database: &str, dump: File) -> Result<()> {
        let mut child = self
            .psql(database)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .wrap_err("docker exec")?;
        let mut stdin = child.stdin.take().ok_or_else(|| eyre!("sin entrada"))?;
        let copied = io::copy(&mut GzDecoder::new(dump), &mut stdin);
        drop(stdin);
        if !child.wait()?.success() || copied.is_err() {
            bail!("psql no pudo cargar el volcado");
        }
        Ok(())
    }
}

/// Un identificador que no necesita comillas y deja sitio para los sufijos.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_database_names_reach_sql() {
        assert!(plain("app") && plain("compuexpress_prod"));
        assert!(!plain("App") && !plain("a;drop") && !plain("a b") && !plain("1x") && !plain(""));
    }
}
