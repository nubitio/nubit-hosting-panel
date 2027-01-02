//! Lo que el admin de nubit-control (el operador, no un cliente) puede hacer con
//! las apps de este servidor: ver sus variables y cambiarlas sin que ningún
//! secreto pase por Control.
//!
//! Decide el servidor: solo las apps de un cliente marcado con `client admin
//! <slug>`. Un secreto se guarda en OpenBao con la identidad de quien lo
//! administra; desde Control solo llega su referencia (`openbao:<ruta>#<campo>`),
//! y solo a una ruta de la propia app. Un valor en texto se acepta si no parece
//! un secreto.

use color_eyre::eyre::{Result, bail, eyre};
use serde_json::{Value, json};

use crate::{
    config::Config,
    deploy, envfile,
    portal::{self, EnvChanges},
    secrets,
    store::{App, Store},
};

/// La app `cliente/app`, solo si el admin de Control puede operarla. Una app
/// sin permiso y una que no existe responden igual.
pub fn allowed(store: &Store, reference: &str) -> Result<App> {
    let denied = || eyre!("`{reference}` no se administra desde Control en este servidor");
    let (client, slug) = reference.split_once('/').ok_or_else(denied)?;
    if !store.client_is_admin(client)? {
        return Err(denied());
    }
    store
        .list_apps()?
        .into_iter()
        .find(|a| a.client_slug == client && a.slug == slug)
        .ok_or_else(denied)
}

/// Las apps que el admin de Control puede abrir.
pub fn list(store: &Store) -> Result<Value> {
    let mut apps = Vec::new();
    for app in store.list_apps()? {
        if store.client_is_admin(&app.client_slug)? {
            apps.push(json!({
                "app": format!("{}/{}", app.client_slug, app.slug),
                "domain": app.domain,
            }));
        }
    }
    Ok(json!({ "apps": apps }))
}

/// Las variables del archivo de la app: el valor solo si no es un secreto, y de
/// una referencia, a dónde apunta (la ruta no es secreta).
pub fn env(cfg: &Config, store: &Store, reference: &str) -> Result<Value> {
    let app = allowed(store, reference)?;
    let file = envfile::load(&deploy::app_env_file(cfg, &app))?;
    let provided = provided(store, &app)?;
    let env: Vec<Value> = file
        .keys()
        .into_iter()
        .map(|key| variable(key, file.get(key), provided.iter().any(|p| p == key)))
        .collect();
    Ok(json!({
        "app": reference,
        "domain": app.domain,
        "env": env,
    }))
}

/// Variables que llena hostingctl (la base de un servicio de la app).
fn provided(store: &Store, app: &App) -> Result<Vec<String>> {
    Ok(store
        .app_services(&app.id)?
        .into_iter()
        .filter_map(|s| s.env_key)
        .collect())
}

fn variable(key: &str, value: Option<&str>, locked: bool) -> Value {
    let value = value.filter(|v| !v.is_empty());
    let reference = value.filter(|v| secrets::is_ref(v));
    let hidden = reference.is_some()
        || envfile::is_secret(key, value.unwrap_or_default())
        || value.is_some_and(envfile::value_looks_secret);
    json!({
        "key": key,
        "set": value.is_some(),
        // No `secret`: Control borra de los resultados toda clave con ese nombre.
        "hidden": hidden,
        "value": value.filter(|_| !hidden),
        "reference": reference.map(|v| v.trim().trim_start_matches(secrets::PREFIX)),
        "locked": locked,
    })
}

/// La ruta es de esta app: lleva `apps/<cliente>/<app>` como segmentos enteros
/// (`servers/ops/apps/nubit/inbox` o algo debajo). Así una app no recibe el
/// secreto de otra aunque el servidor pueda leer los dos.
pub fn own_path(app: &App, path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    segments
        .windows(3)
        .any(|w| w == ["apps", app.client_slug.as_str(), app.slug.as_str()])
}

/// Comprueba los cambios contra el archivo actual, sin tocar nada.
pub fn check_changes(
    app: &App,
    file: &envfile::EnvFile,
    provided: &[String],
    changes: &EnvChanges,
) -> Result<()> {
    if changes.set.is_empty() && changes.unset.is_empty() {
        bail!("no hay cambios");
    }
    for key in changes.set.keys().chain(&changes.unset) {
        envfile::validate_key(key)?;
        if provided.contains(key) {
            bail!("`{key}` la llena hostingctl: no se cambia desde Control");
        }
    }
    for (key, value) in &changes.set {
        envfile::validate_value(key, value)?;
        match secrets::SecretRef::parse(value) {
            Some(reference) => {
                let reference = reference?;
                if !own_path(app, &reference.path) {
                    bail!(
                        "{key}: la ruta debe ser de esta app (…/apps/{}/{})",
                        app.client_slug,
                        app.slug
                    );
                }
            }
            None => {
                if file.get(key).is_some_and(secrets::is_ref) {
                    bail!(
                        "{key} está en OpenBao: cambia el valor allá, apunta a otra referencia o quítala"
                    );
                }
                if !value.is_empty()
                    && (envfile::is_secret(key, value) || envfile::value_looks_secret(value))
                {
                    bail!("{key}: un secreto se guarda en OpenBao; aquí va solo su referencia");
                }
            }
        }
    }
    Ok(())
}

/// El permiso y los cambios contra el archivo actual, sin tocar nada.
pub fn check(cfg: &Config, store: &Store, reference: &str, changes: &EnvChanges) -> Result<App> {
    let app = allowed(store, reference)?;
    let file = envfile::load(&deploy::app_env_file(cfg, &app))?;
    check_changes(&app, &file, &provided(store, &app)?, changes)?;
    Ok(app)
}

/// Las referencias nuevas, para comprobar que el servidor las lee antes de
/// guardar nada.
fn new_refs(changes: &EnvChanges) -> Result<Vec<(String, secrets::SecretRef)>> {
    changes
        .set
        .iter()
        .filter_map(|(key, value)| {
            secrets::SecretRef::parse(value).map(|r| r.map(|r| (key.clone(), r)))
        })
        .collect()
}

/// Guarda los cambios y vuelve a desplegar la imagen actual. Una referencia que
/// el servidor no puede leer ahora mismo de OpenBao no se guarda; si la versión
/// nueva no arranca, el archivo vuelve a como estaba.
pub fn apply_env(
    cfg: &Config,
    store: &Store,
    reference: &str,
    changes: &EnvChanges,
    opts: &deploy::Options,
) -> Result<()> {
    let app = check(cfg, store, reference, changes)?;
    let mut resolver = secrets::Resolver::for_config(cfg)?;
    for (key, r) in new_refs(changes)? {
        let (_, origin) = resolver
            .resolve_ref(&r)
            .map_err(|e| eyre!("{key}: el servidor no puede leer {}: {e}", r.to_value()))?;
        // Una copia local no prueba que el secreto siga en OpenBao.
        if origin != secrets::Origin::OpenBao {
            bail!("{key}: OpenBao no responde; no se guarda una referencia sin comprobarla");
        }
    }
    portal::save_and_redeploy(cfg, store, &app, changes, opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App {
            id: "1".into(),
            client_slug: "nubit".into(),
            slug: "inbox".into(),
            domain: "inbox.test".into(),
            upstream: "nubit_inbox_live:80".into(),
            notes: None,
            created_at: chrono::Utc::now(),
        }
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

    fn file() -> envfile::EnvFile {
        envfile::EnvFile::parse(
            "APP_ENV=prod\nOPENAI_API_KEY=openbao:servers/inbox/apps/nubit/inbox#OPENAI_API_KEY\nDATABASE_URL=postgres://x\n",
        )
        .unwrap()
    }

    fn check(c: &EnvChanges) -> Result<()> {
        check_changes(&app(), &file(), &["DATABASE_URL".to_string()], c)
    }

    #[test]
    fn a_path_is_the_apps_own_only_by_whole_segments() {
        let app = app();
        assert!(own_path(&app, "servers/inbox/apps/nubit/inbox"));
        assert!(own_path(&app, "servers/inbox/apps/nubit/inbox/2027-01"));
        assert!(!own_path(&app, "servers/inbox/apps/nubit/inbox-landing"));
        assert!(!own_path(&app, "servers/inbox/apps/nubit/illari"));
        assert!(!own_path(&app, "servers/inbox/apps/acme/inbox"));
        assert!(!own_path(&app, "servers/inbox/stacks/nubit-inbox"));
        assert!(!own_path(&app, "nubit/inbox"));
    }

    #[test]
    fn a_reference_must_point_at_the_apps_own_path() {
        let own = "openbao:servers/inbox/apps/nubit/inbox#ELEVENLABS_API_KEY";
        assert!(check(&changes(&[("ELEVENLABS_API_KEY", own)], &[])).is_ok());
        let other = "openbao:servers/inbox/apps/nubit/illari#APP_SECRET";
        assert!(check(&changes(&[("ELEVENLABS_API_KEY", other)], &[])).is_err());
        let broken = "openbao:servers/inbox/apps/nubit/inbox";
        assert!(check(&changes(&[("ELEVENLABS_API_KEY", broken)], &[])).is_err());
    }

    #[test]
    fn a_secret_never_arrives_as_text() {
        assert!(check(&changes(&[("SIGNUP_ENABLED", "true")], &[])).is_ok());
        assert!(check(&changes(&[("ELEVENLABS_API_KEY", "sk_123")], &[])).is_err());
        let url = changes(&[("REDIS_URL", "redis://user:pass@redis:6379")], &[]);
        assert!(check(&url).is_err());
        // Vaciar un nombre que parece secreto no trae ningún secreto.
        assert!(check(&changes(&[("GEMINI_API_KEY", "")], &[])).is_ok());
    }

    #[test]
    fn a_credential_under_an_innocent_name_is_neither_shown_nor_accepted() {
        let header = format!("Authorization=Bearer%20{}", "0123456789abcdef".repeat(4));
        let listed = variable("OTEL_EXPORTER_OTLP_HEADERS", Some(&header), false);
        assert_eq!(listed["hidden"], true);
        assert_eq!(listed["value"], Value::Null);
        assert_eq!(listed["set"], true);
        assert!(check(&changes(&[("OTEL_EXPORTER_OTLP_HEADERS", &header)], &[])).is_err());
        let endpoint = changes(
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "https://ingest.example.test")],
            &[],
        );
        assert!(check(&endpoint).is_ok());
    }

    #[test]
    fn a_reference_is_not_replaced_by_text() {
        assert!(check(&changes(&[("OPENAI_API_KEY", "")], &[])).is_err());
        assert!(check(&changes(&[("OPENAI_API_KEY", "x")], &[])).is_err());
        let moved = "openbao:servers/inbox/apps/nubit/inbox/2027-01#OPENAI_API_KEY";
        assert!(check(&changes(&[("OPENAI_API_KEY", moved)], &[])).is_ok());
        assert!(check(&changes(&[], &["OPENAI_API_KEY"])).is_ok());
    }

    #[test]
    fn what_hostingctl_fills_and_empty_requests_are_refused() {
        assert!(check(&changes(&[("DATABASE_URL", "postgres://y")], &[])).is_err());
        assert!(check(&changes(&[], &["DATABASE_URL"])).is_err());
        assert!(check(&changes(&[], &[])).is_err());
        assert!(check(&changes(&[("BAD KEY", "x")], &[])).is_err());
        assert!(check(&changes(&[("APP_ENV", "a\nB=1")], &[])).is_err());
    }

    #[test]
    fn a_variable_shows_where_a_reference_points_but_no_secret() {
        let reference = variable(
            "OPENAI_API_KEY",
            Some("openbao:servers/inbox/apps/nubit/inbox#OPENAI_API_KEY"),
            false,
        );
        assert_eq!(reference["value"], Value::Null);
        assert_eq!(reference["hidden"], true);
        assert_eq!(
            reference["reference"],
            "servers/inbox/apps/nubit/inbox#OPENAI_API_KEY"
        );
        let secret = variable("VAPID_PRIVATE_KEY", Some("abc"), false);
        assert_eq!(secret["value"], Value::Null);
        assert_eq!(secret["reference"], Value::Null);
        let plain = variable("APP_ENV", Some("prod"), false);
        assert_eq!(plain["value"], "prod");
        assert_eq!(plain["hidden"], false);
        assert_eq!(variable("APP_ENV", Some(""), false)["set"], false);
        assert_eq!(variable("DATABASE_URL", Some("x"), true)["locked"], true);
    }

    #[test]
    fn only_new_references_are_checked_against_openbao() {
        let c = changes(
            &[
                ("A", "openbao:servers/inbox/apps/nubit/inbox#A"),
                ("B", "text"),
            ],
            &["C"],
        );
        let refs = new_refs(&c).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].0, "A");
        assert_eq!(refs[0].1.field, "A");
    }
}
