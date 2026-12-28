//! Deploys blue/green de apps en contenedores propios de hostingctl.
//!
//! Cada app tiene dos nombres de contenedor posibles, `<cliente>_<app>_blue` y
//! `<cliente>_<app>_green`. Un deploy arranca la imagen nueva en el color libre,
//! espera su health check, apunta Caddy al contenedor nuevo y recién entonces
//! detiene el anterior. Si algo falla antes del cambio de Caddy, el contenedor
//! nuevo se elimina y la versión anterior sigue sirviendo.
//!
//! Una app puede tener además roles con la misma imagen: tareas (p. ej.
//! migraciones) que corren una vez antes de arrancar la web, y workers
//! (`<cliente>_<app>_<rol>`) que se recrean con la imagen nueva después del
//! cambio de tráfico. La base de datos y otros servicios con estado no los
//! maneja el deploy: los contenedores se unen a sus redes (`networks`).

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use clap::{Parser, Subcommand};
use color_eyre::eyre::{Context, Result, bail, eyre};

use crate::{
    backup, caddy,
    config::Config,
    docker,
    store::{App, DeployKey, DeployRole, DeployTarget, RoleKind, Store},
    tenant,
};

/// Label que marca un contenedor como propio de hostingctl; su valor es el id de la app.
const OWNER_LABEL: &str = "io.nubit.hostingctl.app";
/// Label con el rol del contenedor (`web` o el nombre del rol).
const ROLE_LABEL: &str = "io.nubit.hostingctl.role";
/// Tiempo que el contenedor debe seguir corriendo cuando no hay health check.
const STABLE_WITHOUT_HEALTHCHECK: Duration = Duration::from_secs(5);
/// Margen para que terminen las peticiones en curso antes de detener la versión anterior.
const DRAIN: Duration = Duration::from_secs(3);

pub struct RegistryAuth {
    pub username: String,
    pub token: String,
}

pub struct Options {
    /// Quién lanzó el deploy, para el historial.
    pub actor: String,
    /// Credencial de un solo uso para descargar la imagen; nunca se guarda.
    pub registry: Option<RegistryAuth>,
    /// No correr las tareas (p. ej. migraciones): para volver a una versión
    /// anterior cuyas migraciones no deben correr sobre una base ya migrada.
    pub skip_tasks: bool,
}

// ---------------------------------------------------------------------------
// Deploy y rollback
// ---------------------------------------------------------------------------

pub fn run(
    cfg: &Config,
    store: &Store,
    app_id: &str,
    image_ref: &str,
    opts: &Options,
) -> Result<()> {
    run_as(cfg, store, app_id, image_ref, opts, "deploy")
}

/// `kind`: deploy, rollback o redeploy; solo cambia el evento que se publica.
fn run_as(
    cfg: &Config,
    store: &Store,
    app_id: &str,
    image_ref: &str,
    opts: &Options,
    kind: &str,
) -> Result<()> {
    let started = std::time::Instant::now();
    let target = load_target(store, app_id)?;
    validate_image_ref(&target.image, image_ref)?;

    let _lock = DeployLock::acquire(&cfg.data_dir.join("locks"), app_id)?;
    // Releer la app con el lock tomado: otro deploy pudo cambiar su upstream.
    let app = load_app(store, app_id)?;
    // La app de un cliente va en su red en vez de la compartida.
    let (mut cfg, mut target) = (cfg.clone(), target);
    if tenant::is_tenant(store, &app)? {
        tenant::ensure_network(&cfg, &app)?;
        target.networks.retain(|n| *n != cfg.deploy_network);
        cfg.deploy_network = tenant::network(&app);
        cfg.isolate = true;
    }
    let cfg = &cfg;
    let plan = plan_containers(&app, docker::active_color(&container_base(&app)));
    // El historial muestra qué deploys no corrieron las migraciones.
    let actor = if opts.skip_tasks {
        format!("{} (sin tareas)", opts.actor)
    } else {
        opts.actor.clone()
    };
    let record = store.start_deploy(&app.id, image_ref, &plan.next, &actor)?;
    println!(
        "deploy {}/{} -> {} ({})",
        app.client_slug, app.slug, image_ref, plan.next
    );

    let roles = store.list_deploy_roles(&app.id)?;
    let mut switched = false;
    let publish = |status: &str, error: Option<&str>| {
        crate::events::emit(&deploy_event(
            &app,
            kind,
            status,
            image_ref,
            &actor,
            started.elapsed().as_secs(),
            error,
        ))
    };
    match execute(
        cfg,
        store,
        &app,
        &target,
        &roles,
        &plan,
        image_ref,
        opts,
        &mut switched,
    ) {
        Ok(()) => {
            store.finish_deploy(&record.id, "succeeded", None)?;
            publish("succeeded", None);
            println!("✓ deploy listo: {} sirve {}", plan.next, image_ref);
            let suffixes: Vec<String> = roles
                .iter()
                .filter_map(|r| r.image_suffix.clone())
                .collect();
            match prune_images(
                store,
                &app.id,
                &target.image,
                &suffixes,
                cfg.deploy_keep_images,
            ) {
                Ok(removed) if !removed.is_empty() => {
                    println!("imágenes antiguas eliminadas: {}", removed.join(", "))
                }
                Ok(_) => {}
                Err(err) => eprintln!("aviso: no se pudieron limpiar imágenes antiguas: {err:#}"),
            }
            Ok(())
        }
        Err(err) => {
            // Con el tráfico ya cambiado la web sirve la imagen nueva: `partial` la
            // cuenta como la actual, para que redeploy y rollback no vuelvan a la anterior.
            let status = if switched { "partial" } else { "failed" };
            store.finish_deploy(&record.id, status, Some(&format!("{err:#}")))?;
            publish(status, Some(&format!("{err:#}")));
            if switched {
                Err(err.wrap_err(format!(
                    "deploy incompleto: la web ya sirve {image_ref} desde {}, pero falló un worker",
                    plan.next
                )))
            } else {
                Err(err.wrap_err(format!("deploy fallido; {} sigue sirviendo", app.upstream)))
            }
        }
    }
}

/// Vuelve a la imagen exitosa anterior a la que está sirviendo ahora.
pub fn rollback(cfg: &Config, store: &Store, app_id: &str, opts: &Options) -> Result<()> {
    let target = load_target(store, app_id)?;
    let history = store.list_deploys(app_id, 100)?;
    let previous = rollback_candidate(&history, &target.image)
        .ok_or_else(|| eyre!("no hay un deploy exitoso anterior al que volver"))?;
    println!("rollback a {}", previous);
    run_as(cfg, store, app_id, &previous, opts, "rollback")
}

/// Evento de fin de deploy para SigNoz (vía journal). `partial` es un error: la
/// web ya sirve la imagen nueva pero un worker no arrancó, y nada más lo avisa.
/// `failed` es un aviso: la versión anterior sigue sirviendo y CI queda en rojo.
fn deploy_event(
    app: &App,
    kind: &str,
    status: &str,
    image_ref: &str,
    actor: &str,
    duration_secs: u64,
    error: Option<&str>,
) -> crate::events::Event {
    use crate::events::{Event, Priority, short};
    let priority = match status {
        "succeeded" => Priority::Info,
        "partial" => Priority::Error,
        _ => Priority::Warning,
    };
    let name = format!("{}/{}", app.client_slug, app.slug);
    let mut message =
        format!("hostingctl {kind} {name} {status}: {image_ref} ({duration_secs}s, {actor})");
    if let Some(error) = error {
        message.push_str(&format!(" — {}", short(error)));
    }
    let mut event = Event::new("deploy", priority, message)
        .field("KIND", kind)
        .field("APP", name)
        .field("STATUS", status)
        .field("IMAGE", image_ref)
        .field("ACTOR", actor)
        .field("DURATION_S", duration_secs.to_string());
    if let Some(error) = error {
        event = event.field("ERROR", short(error));
    }
    event
}

/// Estados de un deploy cuya imagen quedó sirviendo la web. `partial`: la web
/// cambió pero falló un worker.
fn serves_web(status: &str) -> bool {
    matches!(status, "succeeded" | "partial")
}

/// Imagen del último deploy que dejó la web sirviendo: la que sirve la app hoy.
pub fn current_image(store: &Store, app_id: &str) -> Result<String> {
    let target = load_target(store, app_id)?;
    store
        .list_deploys(app_id, 100)?
        .into_iter()
        .find(|d| serves_web(&d.status) && validate_image_ref(&target.image, &d.image_ref).is_ok())
        .map(|d| d.image_ref)
        .ok_or_else(|| eyre!("la app no tiene un deploy exitoso que repetir"))
}

/// Vuelve a desplegar la imagen actual, p. ej. para que los contenedores tomen
/// variables de entorno nuevas (Docker las lee solo al crear el contenedor).
pub fn redeploy(cfg: &Config, store: &Store, app_id: &str, opts: &Options) -> Result<()> {
    let image = current_image(store, app_id)?;
    println!("redeploy de {image} para aplicar las variables");
    run_as(cfg, store, app_id, &image, opts, "redeploy")
}

/// Solo cuenta deploys de la imagen configurada hoy: si el repositorio cambió,
/// los anteriores ya no son un rollback válido. La actual puede ser un deploy
/// `partial`; el destino, solo uno que terminó completo.
fn rollback_candidate(history: &[crate::store::Deploy], image: &str) -> Option<String> {
    let mut serving = history
        .iter()
        .filter(|d| serves_web(&d.status) && validate_image_ref(image, &d.image_ref).is_ok());
    let current = serving.next()?;
    serving
        .find(|d| d.status == "succeeded" && d.image_ref != current.image_ref)
        .map(|d| d.image_ref.clone())
}

#[allow(clippy::too_many_arguments)]
fn execute(
    cfg: &Config,
    store: &Store,
    app: &App,
    target: &DeployTarget,
    roles: &[DeployRole],
    plan: &Plan,
    image_ref: &str,
    opts: &Options,
    switched: &mut bool,
) -> Result<()> {
    println!("→ descargando imagen");
    ensure_image(cfg, image_ref, &target.image, opts.registry.as_ref())?;
    // Las imágenes hermanas se resuelven y descargan antes de tocar nada: si
    // falta una, el deploy falla con la versión actual intacta.
    let mut role_refs = std::collections::HashMap::new();
    for role in roles {
        let reference = role_image_ref(&target.image, image_ref, role.image_suffix.as_deref())
            .wrap_err_with(|| format!("rol {}", role.name))?;
        if reference != image_ref {
            ensure_image(cfg, &reference, &target.image, opts.registry.as_ref())
                .wrap_err_with(|| format!("imagen del rol {}", role.name))?;
        }
        role_refs.insert(role.name.clone(), reference);
    }

    if target.backup_db {
        println!("→ respaldando bases de la app");
        backup_app_databases(cfg, store, app)?;
    }

    for role in roles.iter().filter(|r| r.kind == RoleKind::Task) {
        if opts.skip_tasks {
            println!("→ tarea {} omitida (--skip-tasks)", role.name);
            continue;
        }
        println!("→ tarea {}", role.name);
        run_task(cfg, app, target, role, &role_refs[&role.name])
            .wrap_err_with(|| format!("la tarea {} falló", role.name))?;
    }

    println!("→ iniciando {}", plan.next);
    if let Err(err) = start_and_check(cfg, app, target, &plan.next, image_ref) {
        let _ = remove_container(&plan.next);
        return Err(err);
    }

    println!("→ pasando el tráfico a {}", plan.next);
    if let Err(err) = take_live_alias(cfg, app, &plan.next) {
        let _ = remove_container(&plan.next);
        return Err(err);
    }
    // Caddy apunta siempre al alias: solo se recarga la primera vez (o si la
    // app venía de otro upstream), así un deploy no corta handshakes TLS.
    let live = format!("{}:{}", live_alias(app), target.port);
    if app.upstream != live {
        println!("  Caddy pasa a {live} (una sola vez)");
        if let Err(err) = switch_upstream(cfg, store, app, &live) {
            let _ = remove_container(&plan.next);
            return Err(err);
        }
    }
    *switched = true;

    // Desde aquí la versión nueva ya recibe tráfico: no se vuelve atrás.
    match &plan.current {
        Current::Ours(old) if container_label(old, OWNER_LABEL).is_some() => {
            thread::sleep(DRAIN);
            println!("→ deteniendo {old}");
            if let Err(err) = docker_quiet(&["stop", "-t", "30", old]) {
                eprintln!("aviso: no se pudo detener {old}: {err:#}");
            }
        }
        Current::Foreign(old) => println!(
            "nota: {old} no lo gestiona hostingctl y sigue corriendo; detenlo (p. ej. su stack de Portainer) cuando confirmes el deploy"
        ),
        Current::Ours(_) | Current::None => {}
    }

    let mut failed = Vec::new();
    for role in roles.iter().filter(|r| r.kind == RoleKind::Worker) {
        println!("→ worker {}", role.name);
        if let Err(err) = replace_worker(cfg, app, target, role, &role_refs[&role.name]) {
            eprintln!("error: worker {}: {err:#}", role.name);
            failed.push(role.name.clone());
        }
    }
    if !failed.is_empty() {
        bail!("workers sin arrancar: {}", failed.join(", "));
    }
    Ok(())
}

fn container_base(app: &App) -> String {
    format!("{}_{}", app.client_slug, app.slug)
}

/// Nombre estable de la web activa en la red de Caddy.
fn live_alias(app: &App) -> String {
    format!("{}_live", container_base(app))
}

/// Reconecta la web nueva a la red de Caddy con el alias estable. Hasta que se
/// detiene la anterior, el alias resuelve a las dos (ambas ya pasaron el
/// health check); una conexión rechazada por la que se apaga pasa a la otra.
fn take_live_alias(cfg: &Config, app: &App, name: &str) -> Result<()> {
    docker_quiet(&["network", "disconnect", &cfg.deploy_network, name])?;
    docker_quiet(&[
        "network",
        "connect",
        "--alias",
        &live_alias(app),
        &cfg.deploy_network,
        name,
    ])
    .wrap_err("no se pudo conectar la web nueva con el alias estable")
}

pub fn role_container(app: &App, role: &str) -> String {
    format!("{}_{role}", container_base(app))
}

/// Corre la tarea en primer plano con su salida visible (también por SSH) y
/// la elimina al terminar.
fn run_task(
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    role: &DeployRole,
    image_ref: &str,
) -> Result<()> {
    let name = role_container(app, &role.name);
    let secret_env = secret_env(&role_env_files(cfg, app, role))?;
    remove_container(&name)?;
    ensure_networks(cfg, target)?;
    let args = role_args(cfg, app, target, role, &name, image_ref);
    let mut child = Command::new("docker")
        .args(&args)
        .envs(secret_env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .spawn()
        .wrap_err("no se pudo ejecutar docker")?;
    let deadline = Instant::now() + Duration::from_secs(role.timeout_secs);
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            let _ = remove_container(&name);
            bail!("terminó con {status}");
        }
        if Instant::now() >= deadline {
            let _ = remove_container(&name);
            let _ = child.kill();
            let _ = child.wait();
            bail!("no terminó en {}s", role.timeout_secs);
        }
        thread::sleep(Duration::from_millis(250));
    }
}

/// Detiene el worker anterior (y el contenedor ajeno que reemplaza) antes de
/// arrancar el nuevo: dos schedulers a la vez repetirían trabajos.
fn replace_worker(
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    role: &DeployRole,
    image_ref: &str,
) -> Result<()> {
    let name = role_container(app, &role.name);
    // Antes de detener nada: si OpenBao rechaza, el worker anterior sigue.
    let secret_env = secret_env(&role_env_files(cfg, app, role))?;
    let grace = role.timeout_secs.to_string();
    if container_label(&name, OWNER_LABEL).is_some() {
        let _ = docker_quiet(&["stop", "-t", &grace, &name]);
    }
    remove_container(&name)?;
    if let Some(old) = &role.replaces
        && container_label(old, OWNER_LABEL).as_deref() == Some("")
        && docker_output(&["inspect", "--format", "{{.State.Running}}", old])
            .is_ok_and(|running| running == "true")
    {
        println!("  deteniendo {old} (lo reemplaza {name})");
        docker_quiet(&["stop", "-t", &grace, old])
            .wrap_err_with(|| format!("no se pudo detener {old}"))?;
    }
    ensure_networks(cfg, target)?;
    let args = role_args(cfg, app, target, role, &name, image_ref);
    docker_run(&args, &secret_env).wrap_err("docker run falló")?;
    let since = Instant::now();
    while since.elapsed() < STABLE_WITHOUT_HEALTHCHECK {
        let status = docker_output(&["inspect", "--format", "{{.State.Status}}", &name])?;
        if status != "running" {
            let logs = container_logs(&name);
            // Detenerlo evita un ciclo de reinicios; queda para revisar sus logs.
            let _ = docker_quiet(&["stop", "-t", "5", &name]);
            bail!(
                "el contenedor no se mantuvo arriba ({status}); queda detenido. Últimos logs:\n{logs}"
            );
        }
        thread::sleep(Duration::from_millis(500));
    }
    println!("  {name} corriendo");
    Ok(())
}

/// Elimina el contenedor solo si es de esta app; uno ajeno con el mismo nombre no se toca.
pub fn remove_owned_container(name: &str, app_id: &str) -> Result<()> {
    match container_label(name, OWNER_LABEL) {
        Some(owner) if owner == app_id => {
            let _ = docker_quiet(&["stop", "-t", "30", name]);
            remove_container(name)?;
            println!("contenedor {name} eliminado");
        }
        Some(_) => println!("nota: {name} no es de esta app; no se tocó"),
        None => {}
    }
    Ok(())
}

/// Valor del label, `Some("")` si el contenedor existe sin él, `None` si no existe.
fn container_label(name: &str, label: &str) -> Option<String> {
    docker_output(&[
        "inspect",
        "--format",
        &format!("{{{{index .Config.Labels \"{label}\"}}}}"),
        name,
    ])
    .ok()
}

fn ensure_networks(cfg: &Config, target: &DeployTarget) -> Result<()> {
    docker::ensure_network(&cfg.deploy_network)?;
    for network in &target.networks {
        docker_quiet(&["network", "inspect", network])
            .wrap_err_with(|| format!("la red {network} no existe"))?;
    }
    Ok(())
}

fn start_and_check(
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    name: &str,
    image_ref: &str,
) -> Result<()> {
    let secret_env = secret_env(&[app_env_file(cfg, app)])?;
    remove_container(name)?;
    ensure_networks(cfg, target)?;
    let args = run_args(cfg, app, target, name, image_ref);
    docker_run(&args, &secret_env).wrap_err("docker run falló")?;
    println!("→ esperando health check");
    wait_healthy(cfg, target, name)
}

fn switch_upstream(cfg: &Config, store: &Store, app: &App, upstream: &str) -> Result<()> {
    store.set_app_upstream(&app.id, upstream)?;
    let applied = caddy::apply(
        cfg,
        &store.list_apps()?,
        &store.list_domain_aliases()?,
        true,
    );
    if let Err(err) = applied {
        store.set_app_upstream(&app.id, &app.upstream)?;
        // `caddy::apply` solo restaura el archivo si falla la validación; si falló
        // el reload, volver a escribir la config anterior.
        let _ = caddy::apply(
            cfg,
            &store.list_apps()?,
            &store.list_domain_aliases()?,
            true,
        );
        return Err(err);
    }
    Ok(())
}

fn load_target(store: &Store, app_id: &str) -> Result<DeployTarget> {
    store
        .deploy_target(app_id)?
        .ok_or_else(|| eyre!("la app no tiene deploy configurado; usa `hostingctl deploy setup`"))
}

fn load_app(store: &Store, app_id: &str) -> Result<App> {
    store
        .list_apps()?
        .into_iter()
        .find(|a| a.id == app_id)
        .ok_or_else(|| eyre!("app no encontrada: {app_id}"))
}

fn backup_app_databases(cfg: &Config, store: &Store, app: &App) -> Result<()> {
    let grants: Vec<_> = store
        .list_database_grants()?
        .into_iter()
        .filter(|g| {
            g.client_slug == app.client_slug && g.app_slug.as_deref() == Some(app.slug.as_str())
        })
        .collect();
    if grants.is_empty() {
        bail!("backup_db está activo pero la app no tiene bases asociadas");
    }
    let mut seen = std::collections::HashSet::new();
    for grant in grants {
        if !seen.insert((grant.server_name.clone(), grant.db_name.clone())) {
            continue;
        }
        let server = store.db_server(&grant.server_name)?;
        let path = backup::backup(cfg, &server, &grant.db_name, &cfg.backups_root())
            .wrap_err_with(|| format!("backup de {} falló", grant.db_name))?;
        println!("  {} -> {}", grant.db_name, path.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Plan de contenedores
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Current {
    /// Ningún contenedor Docker detrás de la app (primer deploy o upstream externo).
    None,
    /// Uno de los colores de hostingctl: se detiene tras el cambio.
    Ours(String),
    /// Un contenedor ajeno (p. ej. de Portainer): no se toca.
    Foreign(String),
}

#[derive(Debug)]
struct Plan {
    next: String,
    current: Current,
}

/// `active` es el color que corre hoy (ver `docker::active_color`); cuenta
/// cuando Caddy ya apunta al alias estable.
fn plan_containers(app: &App, active: Option<String>) -> Plan {
    let base = container_base(app);
    let blue = format!("{base}_blue");
    let green = format!("{base}_green");
    let serving = match docker::container_name_from_upstream(&app.upstream) {
        Some(c) if c == live_alias(app) => active,
        other => other,
    };
    match serving {
        Some(c) if c == blue => Plan {
            next: green,
            current: Current::Ours(blue),
        },
        Some(c) if c == green => Plan {
            next: blue,
            current: Current::Ours(green),
        },
        Some(c) => Plan {
            next: blue,
            current: Current::Foreign(c),
        },
        None => Plan {
            next: blue,
            current: Current::None,
        },
    }
}

pub fn app_env_file(cfg: &Config, app: &App) -> PathBuf {
    cfg.deploy_env_dir
        .join(&app.client_slug)
        .join(format!("{}.env", app.slug))
}

/// Variables solo para un rol, sumadas a las de la app (p. ej. la contraseña del
/// dueño de la base, que la web no debe ver).
pub fn role_env_file(cfg: &Config, app: &App, role: &str) -> PathBuf {
    cfg.deploy_env_dir
        .join(&app.client_slug)
        .join(format!("{}.{role}.env", app.slug))
}

pub fn role_env_files(cfg: &Config, app: &App, role: &DeployRole) -> Vec<PathBuf> {
    let own = role_env_file(cfg, app, &role.name);
    if role.app_env {
        vec![app_env_file(cfg, app), own]
    } else {
        vec![own]
    }
}

/// Argumentos comunes de `docker run`: nombre, labels, logs, memoria, env y volúmenes.
fn base_args(
    app: &App,
    role: &str,
    name: &str,
    memory: Option<&str>,
    cpus: Option<&str>,
    env_files: &[PathBuf],
    volumes: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = [
        "--name",
        name,
        "--log-opt",
        "max-size=10m",
        "--log-opt",
        "max-file=3",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push("--label".into());
    args.push(format!("{OWNER_LABEL}={}", app.id));
    args.push("--label".into());
    args.push(format!("{ROLE_LABEL}={role}"));
    if let Some(memory) = memory {
        args.push("--memory".into());
        args.push(memory.to_string());
    }
    if let Some(cpus) = cpus {
        args.push("--cpus".into());
        args.push(cpus.to_string());
    }
    for env in env_files.iter().filter(|p| p.exists()) {
        args.push("--env-file".into());
        args.push(env.display().to_string());
    }
    // Las que están en OpenBao: `-e CLAVE` toma el valor del entorno de `docker`
    // (ver `docker_run`) y pisa la referencia del archivo.
    for key in crate::envfile::ref_keys(env_files) {
        args.push("-e".into());
        args.push(key);
    }
    for volume in volumes {
        args.push("-v".into());
        args.push(volume.clone());
    }
    args
}

fn run_args(
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    name: &str,
    image_ref: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["run".into(), "-d".into()];
    args.extend(base_args(
        app,
        "web",
        name,
        target.memory.as_deref(),
        target.cpus.as_deref(),
        &[app_env_file(cfg, app)],
        &target.volumes,
    ));
    args.extend(["--restart".into(), "unless-stopped".into()]);
    if cfg.isolate {
        args.extend(tenant::hardening(
            target.memory.is_some(),
            target.cpus.is_some(),
        ));
    }
    // La web entra a la red de Caddy y a las del stack (base de datos, etc.);
    // en estas últimas, con sus alias.
    args.push("--network".into());
    args.push(cfg.deploy_network.clone());
    // Una red del stack igual a la de Caddy (p. ej. para que los roles lleguen a
    // una base compartida) ya está arriba: la web no se une dos veces.
    for network in target.networks.iter().filter(|n| **n != cfg.deploy_network) {
        args.push("--network".into());
        if target.aliases.is_empty() {
            args.push(network.clone());
        } else {
            let aliases: String = target
                .aliases
                .iter()
                .map(|a| format!(",alias={a}"))
                .collect();
            args.push(format!("name={network}{aliases}"));
        }
    }
    args.push(image_ref.to_string());
    args
}

fn role_args(
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    role: &DeployRole,
    name: &str,
    image_ref: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["run".into()];
    match role.kind {
        RoleKind::Task => args.push("--rm".into()),
        RoleKind::Worker => args.extend(["-d".into(), "--restart".into(), "unless-stopped".into()]),
    }
    args.extend(base_args(
        app,
        &role.name,
        name,
        role.memory.as_deref(),
        role.cpus.as_deref(),
        &role_env_files(cfg, app, role),
        &role.volumes,
    ));
    if cfg.isolate {
        args.extend(tenant::hardening(
            role.memory.is_some(),
            role.cpus.is_some(),
        ));
    }
    // Los roles no reciben tráfico: no entran a la red de Caddy salvo que la app
    // no tenga otra.
    // Las de un cliente externo entran además a su red: ahí están sus servicios.
    let mut networks: Vec<&String> = target.networks.iter().collect();
    if cfg.isolate || networks.is_empty() {
        networks.push(&cfg.deploy_network);
    }
    for network in networks {
        args.push("--network".into());
        args.push(network.clone());
    }
    match &role.health_cmd {
        Some(cmd) => {
            args.push("--health-cmd".into());
            args.push(cmd.clone());
            args.extend(["--health-interval".into(), "5m".into()]);
        }
        None => args.push("--no-healthcheck".into()),
    }
    let (entrypoint, rest) = role
        .command
        .split_first()
        .expect("put_deploy_role exige un comando");
    args.push("--entrypoint".into());
    args.push(entrypoint.clone());
    args.push(image_ref.to_string());
    args.extend(rest.iter().cloned());
    args
}

/// Cada referencia más sus imágenes hermanas (las que tienen tag).
fn with_siblings(image: &str, refs: &[String], suffixes: &[String]) -> Vec<String> {
    let mut out = refs.to_vec();
    for reference in refs {
        for suffix in suffixes {
            if let Ok(sibling) = role_image_ref(image, reference, Some(suffix))
                && !out.contains(&sibling)
            {
                out.push(sibling);
            }
        }
    }
    out
}

/// Imagen de un rol: la de la web, o la hermana `<imagen><sufijo>` con el mismo
/// tag. Un digest no sirve para la hermana (sería otra imagen sin relación), así
/// que esas apps despliegan por tag.
pub fn role_image_ref(image: &str, image_ref: &str, suffix: Option<&str>) -> Result<String> {
    let Some(suffix) = suffix else {
        return Ok(image_ref.to_string());
    };
    match image_ref
        .strip_prefix(image)
        .and_then(|r| r.strip_prefix(':'))
    {
        Some(tag) if !tag.contains('@') => Ok(format!("{image}{suffix}:{tag}")),
        _ => bail!(
            "usa la imagen {image}{suffix} con el tag de la web: despliega con un tag, no con un digest"
        ),
    }
}

/// Sufijo de imagen hermana: separador y minúsculas, sin `/` (queda en el mismo
/// repositorio del registro, el que autoriza la clave de deploy).
pub fn validate_image_suffix(suffix: &str) -> Result<()> {
    let ok = suffix.len() >= 2
        && suffix.len() <= 32
        && suffix.starts_with(['-', '_', '.'])
        && !suffix.ends_with(['-', '_', '.'])
        && suffix
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!("sufijo de imagen inválido `{suffix}`; usa algo como -cron");
    }
    Ok(())
}

/// `origen:destino[:opciones]` sin espacios.
pub fn validate_volume(volume: &str) -> Result<()> {
    if !volume.contains(':') || volume.chars().any(char::is_whitespace) {
        bail!("volumen inválido `{volume}`; usa origen:destino[:ro]");
    }
    Ok(())
}

/// CPUs para `docker run --cpus`: un número positivo, p. ej. `2` o `0.5`.
pub fn validate_cpus(cpus: &str) -> Result<()> {
    let valid = !cpus.is_empty()
        && cpus.chars().all(|c| c.is_ascii_digit() || c == '.')
        && cpus.parse::<f64>().is_ok_and(|n| n > 0.0 && n.is_finite());
    if !valid {
        bail!("CPU inválida `{cpus}`; p. ej. 2 o 0.5");
    }
    Ok(())
}

pub fn validate_memory(memory: &str) -> Result<()> {
    if memory.is_empty() || !memory.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!("memoria inválida `{memory}`; p. ej. 512m o 1g");
    }
    Ok(())
}

/// Nombres de red y de contenedor siguen la misma regla de Docker.
pub fn validate_docker_name(kind: &str, name: &str) -> Result<()> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    if !first_ok || !chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) {
        bail!("{kind} inválido `{name}`");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Health check
// ---------------------------------------------------------------------------

fn wait_healthy(cfg: &Config, target: &DeployTarget, name: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(target.health_timeout_secs);
    let mut running_since: Option<Instant> = None;
    loop {
        let state = docker_output(&[
            "inspect",
            "--format",
            "{{.State.Status}}|{{if .State.Health}}{{.State.Health.Status}}{{end}}",
            name,
        ])?;
        let (status, health) = state.split_once('|').unwrap_or((state.as_str(), ""));

        if matches!(status, "exited" | "dead" | "restarting") {
            bail!(
                "el contenedor no se mantuvo arriba ({status}); últimos logs:\n{}",
                container_logs(name)
            );
        }
        if status == "running" {
            if let Some(path) = &target.health_path {
                if probe(cfg, name, target.port, path) {
                    println!("  {path} responde");
                    return Ok(());
                }
            } else if health == "healthy" {
                println!("  HEALTHCHECK de la imagen: healthy");
                return Ok(());
            } else if health == "unhealthy" {
                bail!(
                    "HEALTHCHECK de la imagen: unhealthy; últimos logs:\n{}",
                    container_logs(name)
                );
            } else if health.is_empty() {
                let since = *running_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= STABLE_WITHOUT_HEALTHCHECK {
                    println!(
                        "  sin health_path ni HEALTHCHECK: solo se verificó que sigue corriendo"
                    );
                    return Ok(());
                }
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "health check sin éxito tras {}s; últimos logs:\n{}",
                target.health_timeout_secs,
                container_logs(name)
            );
        }
        thread::sleep(Duration::from_secs(1));
    }
}

/// Prueba la app desde el contenedor de Caddy: misma red y mismo nombre que
/// usará el tráfico real. `wget` de busybox falla con cualquier status no 2xx/3xx.
fn probe(cfg: &Config, name: &str, port: u16, path: &str) -> bool {
    let url = format!("http://{name}:{port}{path}");
    Command::new("docker")
        .args([
            "exec",
            &cfg.caddy_container,
            "wget",
            "-q",
            "-O",
            "/dev/null",
            "-T",
            "3",
            &url,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn container_logs(name: &str) -> String {
    Command::new("docker")
        .args(["logs", "--tail", "30", name])
        .output()
        .map(|o| {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            text
        })
        .unwrap_or_else(|e| format!("(sin logs: {e})"))
}

// ---------------------------------------------------------------------------
// Imágenes y registro
// ---------------------------------------------------------------------------

fn ensure_image(
    cfg: &Config,
    image_ref: &str,
    image: &str,
    auth: Option<&RegistryAuth>,
) -> Result<()> {
    let present = image_exists(image_ref);
    // Un digest es inmutable: si ya está, no hace falta el registro.
    if present && image_ref.contains("@sha256:") {
        println!("  {image_ref} ya está en el servidor");
        return Ok(());
    }
    match pull(cfg, image_ref, &registry_host(image), auth) {
        Ok(()) => Ok(()),
        Err(err) if present => {
            eprintln!("aviso: pull falló, se usa la copia local de {image_ref}: {err:#}");
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn image_exists(image_ref: &str) -> bool {
    docker_quiet(&["image", "inspect", image_ref]).is_ok()
}

fn pull(cfg: &Config, image_ref: &str, host: &str, auth: Option<&RegistryAuth>) -> Result<()> {
    let Some(auth) = auth else {
        return docker_quiet(&["pull", "-q", image_ref]).wrap_err("docker pull falló");
    };
    // Config de Docker temporal y privada: la credencial solo existe durante este
    // pull y no pisa la sesión de otros dueños del mismo registro. Se escribe
    // directo en config.json en vez de usar `docker login`: login la guardaría en
    // el almacén del sistema (pass, secretservice, Keychain) si hay un helper
    // instalado, y Docker solo busca ese almacén cuando config.json no trae auths.
    let dir = TempDir::create(&cfg.data_dir.join("tmp"))?;
    write_private(&dir.0.join("config.json"), &docker_auth_config(host, auth))?;
    let config = dir.0.display().to_string();
    docker_quiet(&["--config", &config, "pull", "-q", image_ref]).wrap_err("docker pull falló")
}

fn docker_auth_config(host: &str, auth: &RegistryAuth) -> String {
    // Docker Hub guarda sus credenciales bajo esta clave histórica.
    let key = if host == "docker.io" {
        "https://index.docker.io/v1/"
    } else {
        host
    };
    let encoded = base64(format!("{}:{}", auth.username, auth.token).as_bytes());
    serde_json::json!({ "auths": { key: { "auth": encoded } } }).to_string()
}

fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(TABLE[((n >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents.as_bytes())?;
    Ok(())
}

/// Borra imágenes que esta app desplegó antes (según su historial, exitosos o
/// fallidos) y que ya no sirven para un rollback. Conserva las de los últimos
/// `keep` deploys exitosos y cualquiera que use un contenedor del servidor (de esta
/// u otra app, corriendo o detenido). Nunca toca imágenes que hostingctl no trajo,
/// p. ej. una descargada a mano para un deploy futuro. Quita la referencia exacta
/// del historial, no el id: si la imagen tiene otros tags, estos se conservan.
fn prune_images(
    store: &Store,
    app_id: &str,
    image: &str,
    suffixes: &[String],
    keep: usize,
) -> Result<Vec<String>> {
    let history = store.list_deploys(app_id, 200)?;
    let kept = with_siblings(image, &refs_to_keep(&history, image, keep), suffixes);
    // Otras apps pueden desplegar el mismo repositorio (p. ej. dev y prod): sus
    // imágenes de rollback tampoco se tocan.
    let mut keep_ids = rollback_image_ids(store, keep)?;
    keep_ids.extend(container_image_ids()?);

    let mut removed = Vec::new();
    let candidates = with_siblings(image, &prune_candidates(&history, image, &kept), suffixes);
    for reference in candidates {
        let Some(id) = image_id(&reference) else {
            continue; // ya no está en el servidor
        };
        if !keep_ids.contains(&id) && docker_quiet(&["image", "rm", &reference]).is_ok() {
            removed.push(reference);
        }
    }
    Ok(removed)
}

/// Ids de las imágenes que cada app guarda para rollback: las de sus últimos
/// `keep` deploys exitosos, con las hermanas de sus roles.
pub fn rollback_image_ids(store: &Store, keep: usize) -> Result<std::collections::HashSet<String>> {
    let mut ids = std::collections::HashSet::new();
    for app in store.list_apps()? {
        let Some(target) = store.deploy_target(&app.id)? else {
            continue;
        };
        let history = store.list_deploys(&app.id, 200)?;
        let suffixes: Vec<String> = store
            .list_deploy_roles(&app.id)?
            .into_iter()
            .filter_map(|r| r.image_suffix)
            .collect();
        let refs = with_siblings(
            &target.image,
            &refs_to_keep(&history, &target.image, keep),
            &suffixes,
        );
        ids.extend(refs.iter().filter_map(|r| image_id(r)));
    }
    Ok(ids)
}

/// Imágenes del historial de este repositorio que no están entre las conservadas.
fn prune_candidates(history: &[crate::store::Deploy], image: &str, kept: &[String]) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    for deploy in history {
        if validate_image_ref(image, &deploy.image_ref).is_ok()
            && !kept.contains(&deploy.image_ref)
            && !candidates.contains(&deploy.image_ref)
        {
            candidates.push(deploy.image_ref.clone());
        }
    }
    candidates
}

fn image_id(reference: &str) -> Option<String> {
    docker_output(&["image", "inspect", "--format", "{{.Id}}", reference]).ok()
}

/// Imágenes de los últimos `keep` deploys exitosos distintos de este repositorio.
fn refs_to_keep(history: &[crate::store::Deploy], image: &str, keep: usize) -> Vec<String> {
    let mut refs: Vec<String> = Vec::new();
    for deploy in history {
        if serves_web(&deploy.status)
            && validate_image_ref(image, &deploy.image_ref).is_ok()
            && !refs.contains(&deploy.image_ref)
        {
            refs.push(deploy.image_ref.clone());
            if refs.len() == keep.max(1) {
                break;
            }
        }
    }
    refs
}

fn container_image_ids() -> Result<Vec<String>> {
    let ids = docker_output(&["ps", "-aq", "--no-trunc"])?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["inspect", "--format", "{{.Image}}"];
    args.extend(ids.lines());
    Ok(docker_output(&args)?.lines().map(str::to_string).collect())
}

/// Host del registro de una imagen, como lo usa la config de Docker.
fn registry_host(image: &str) -> String {
    match image.split_once('/') {
        Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => {
            first.to_string()
        }
        _ => "docker.io".to_string(),
    }
}

/// Repositorio sin tag ni digest, p. ej. `ghcr.io/nubitio/vinka`.
pub fn validate_image_repo(image: &str) -> Result<()> {
    let (host, path) = match image.split_once('/') {
        Some((first, rest))
            if first.contains('.') || first.contains(':') || first == "localhost" =>
        {
            (Some(first), rest)
        }
        _ => (None, image),
    };
    let host_ok = host.is_none_or(|h| {
        h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
    });
    let path_ok = !path.is_empty()
        && path.split('/').all(|part| {
            !part.is_empty()
                && part.chars().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
                })
        });
    if !host_ok || !path_ok {
        bail!("imagen inválida `{image}`; usa el repositorio sin tag, p. ej. ghcr.io/org/app");
    }
    Ok(())
}

/// La referencia debe ser exactamente `<image>:<tag>`, `<image>@sha256:<hex>` o
/// ambas: una clave de deploy no puede hacer correr otra imagen.
pub fn validate_image_ref(image: &str, image_ref: &str) -> Result<()> {
    let invalid = || {
        eyre!(
            "referencia `{image_ref}` no válida; debe ser {image}:<tag> o {image}@sha256:<digest>"
        )
    };
    let rest = image_ref.strip_prefix(image).ok_or_else(invalid)?;
    let (tag, digest) = if let Some(digest) = rest.strip_prefix('@') {
        (None, Some(digest))
    } else if let Some(tagged) = rest.strip_prefix(':') {
        match tagged.split_once('@') {
            Some((tag, digest)) => (Some(tag), Some(digest)),
            None => (Some(tagged), None),
        }
    } else {
        return Err(invalid());
    };
    let tag_ok = tag.is_none_or(|t| {
        !t.is_empty()
            && t.len() <= 128
            && !t.starts_with(['.', '-'])
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    });
    let digest_ok = digest.is_none_or(|d| {
        d.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        })
    });
    if !tag_ok || !digest_ok {
        return Err(invalid());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Docker helpers
// ---------------------------------------------------------------------------

/// Los secretos de OpenBao de estos archivos, para el entorno de `docker run`.
fn secret_env(files: &[PathBuf]) -> Result<Vec<(String, String)>> {
    crate::secrets::resolve_env(&crate::envfile::merged_vars(files)?)
        .wrap_err("no se pudieron leer los secretos de OpenBao; no se cambió nada")
}

/// `docker run` con los secretos solo en su entorno (`-e CLAVE` los toma de ahí).
fn docker_run(args: &[String], secret_env: &[(String, String)]) -> Result<()> {
    let output = Command::new("docker")
        .args(args)
        .envs(secret_env.iter().map(|(k, v)| (k, v)))
        .output()?;
    if !output.status.success() {
        bail!(
            "docker run: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn docker_quiet(args: &[&str]) -> Result<()> {
    let output = Command::new("docker").args(args).output()?;
    if !output.status.success() {
        bail!(
            "docker {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn docker_output(args: &[&str]) -> Result<String> {
    let output = Command::new("docker").args(args).output()?;
    if !output.status.success() {
        bail!(
            "docker {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn remove_container(name: &str) -> Result<()> {
    let output = Command::new("docker").args(["rm", "-f", name]).output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() || stderr.contains("No such container") {
        Ok(())
    } else {
        Err(eyre!("docker rm {name}: {}", stderr.trim()))
    }
}

// ---------------------------------------------------------------------------
// Lock por app
// ---------------------------------------------------------------------------

/// Lock por app con `flock` (`File::try_lock`): lo suelta el kernel cuando el
/// proceso termina, aunque muera sin limpiar, y no depende de `kill -0`, que da
/// EPERM con procesos de otro usuario y hacía pasar un deploy vivo por huérfano.
/// El archivo se queda en disco: borrarlo dejaría a otro proceso bloqueando un
/// inodo que ya nadie ve. Guarda el pid solo para los mensajes.
pub(crate) struct DeployLock(#[allow(dead_code)] fs::File);

impl DeployLock {
    pub(crate) fn acquire(dir: &Path, app_id: &str) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join(format!("{app_id}.lock"));
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                let holder = fs::read_to_string(&path).unwrap_or_default();
                let holder = holder.trim();
                if holder.is_empty() {
                    bail!("ya hay un deploy en curso para esta app");
                }
                bail!("ya hay un deploy en curso para esta app (pid {holder})");
            }
            Err(fs::TryLockError::Error(err)) => {
                return Err(eyre!("no se pudo tomar el lock {}: {err}", path.display()));
            }
        }
        file.set_len(0)?;
        writeln!(file, "{}", std::process::id())?;
        Ok(Self(file))
    }
}

/// Pid de algún deploy en curso, si lo hay: un lock que otro proceso tiene tomado.
pub fn active_deploy_pid(dir: &Path) -> Option<u32> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
        .find_map(|path| {
            let file = fs::File::open(&path).ok()?;
            match file.try_lock_shared() {
                Ok(()) => None,
                Err(fs::TryLockError::WouldBlock) => Some(
                    fs::read_to_string(&path)
                        .ok()
                        .and_then(|raw| raw.trim().parse::<u32>().ok())
                        .unwrap_or(0),
                ),
                Err(fs::TryLockError::Error(_)) => None,
            }
        })
}

struct TempDir(PathBuf);

impl TempDir {
    fn create(parent: &Path) -> Result<Self> {
        let path = parent.join(format!("docker-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Claves de deploy (authorized_keys con comando forzado)
// ---------------------------------------------------------------------------

const KEYS_BEGIN: &str = "# BEGIN hostingctl deploy keys (gestionado por hostingctl; no editar)";
const KEYS_END: &str = "# END hostingctl deploy keys";
const KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// Devuelve `tipo base64` sin el comentario.
pub fn normalize_public_key(raw: &str) -> Result<String> {
    let raw = raw.trim();
    let mut parts = raw.split_whitespace();
    let (Some(kind), Some(blob)) = (parts.next(), parts.next()) else {
        bail!("clave pública inválida: se espera `tipo base64 [comentario]`");
    };
    let blob_ok = !blob.is_empty()
        && blob
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='));
    if raw.contains(['\n', '\r', '"']) || !KEY_TYPES.contains(&kind) || !blob_ok {
        bail!("clave pública inválida o con opciones; pasa solo la línea `.pub`");
    }
    Ok(format!("{kind} {blob}"))
}

fn render_authorized_keys(existing: &str, keys: &[DeployKey], binary: &str) -> Result<String> {
    let mut outside = Vec::new();
    let mut inside = false;
    for line in existing.lines() {
        if line == KEYS_BEGIN {
            inside = true;
        } else if line == KEYS_END {
            inside = false;
        } else if !inside {
            outside.push(line);
        }
    }

    // sshd usa la primera línea que coincide: si la misma clave ya está fuera de
    // la sección, entraría sin el comando forzado.
    for key in keys {
        let blob = key.public_key.split_whitespace().nth(1).unwrap_or_default();
        if outside
            .iter()
            .any(|line| line.split_whitespace().any(|word| word == blob))
        {
            bail!(
                "la clave `{}` ya está en authorized_keys sin restricciones; quítala de ahí primero",
                key.name
            );
        }
    }

    while outside.last().is_some_and(|l| l.trim().is_empty()) {
        outside.pop();
    }
    let mut out = outside.join("\n");
    if !keys.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(KEYS_BEGIN);
        out.push('\n');
        for key in keys {
            // `restrict` quita pty, reenvíos y agent forwarding; el comando
            // forzado ignora lo que pida el cliente salvo SSH_ORIGINAL_COMMAND.
            let entry = if key.scope == "ops" {
                "ops-ssh"
            } else {
                "deploy-ssh"
            };
            out.push_str(&format!(
                "restrict,command=\"{binary} {entry} --key {name}\" {key} hostingctl-{scope}-{name}\n",
                name = key.name,
                key = key.public_key,
                scope = key.scope,
            ));
        }
        out.push_str(KEYS_END);
    }
    out.push('\n');
    Ok(out)
}

pub fn sync_authorized_keys(cfg: &Config, store: &Store) -> Result<()> {
    let binary = std::env::current_exe()?.display().to_string();
    if binary.contains(['"', ' ', '\n']) {
        bail!("la ruta de hostingctl no puede tener espacios ni comillas: {binary}");
    }
    let path = &cfg.deploy_authorized_keys;
    let existing = fs::read_to_string(path).unwrap_or_default();
    let next = render_authorized_keys(&existing, &store.list_deploy_keys()?, &binary)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    fs::write(path, next).wrap_err_with(|| format!("escribiendo {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Entrada SSH (`command=` forzado en authorized_keys)
// ---------------------------------------------------------------------------

/// Lo único que una clave de deploy puede pedir por SSH.
#[derive(Parser, Debug)]
#[command(
    name = "deploy-ssh",
    no_binary_name = true,
    disable_help_subcommand = true
)]
struct RemoteCli {
    #[command(subcommand)]
    command: RemoteCommand,
}

#[derive(Subcommand, Debug)]
enum RemoteCommand {
    /// Desplegar una imagen: `deploy <cliente> <app> <imagen>`
    Deploy {
        client: String,
        app: String,
        image: String,
        /// No correr las tareas (migraciones) en este deploy
        #[arg(long)]
        skip_tasks: bool,
        #[command(flatten)]
        registry: RemoteRegistry,
    },
    /// Volver a la imagen exitosa anterior
    Rollback {
        client: String,
        app: String,
        /// No correr las tareas (migraciones) con la imagen anterior
        #[arg(long)]
        skip_tasks: bool,
        #[command(flatten)]
        registry: RemoteRegistry,
    },
    /// Últimos deploys de la app
    History {
        client: String,
        app: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
}

#[derive(clap::Args, Debug)]
struct RemoteRegistry {
    /// Usuario del registro; el token llega por stdin con --token-stdin
    #[arg(long)]
    registry_user: Option<String>,
    #[arg(long)]
    token_stdin: bool,
}

pub fn serve_ssh(cfg: &Config, store: &Store, key_name: &str) -> Result<()> {
    let raw = std::env::var("SSH_ORIGINAL_COMMAND").map_err(|_| {
        eyre!("uso: ssh <servidor> \"deploy <cliente> <app> <imagen> [--registry-user U --token-stdin]\"")
    })?;
    let cli = RemoteCli::try_parse_from(raw.split_whitespace()).map_err(|e| eyre!("{e}"))?;

    let (client, app, action) = match &cli.command {
        RemoteCommand::Deploy { client, app, .. } => (client, app, "deploy"),
        RemoteCommand::Rollback { client, app, .. } => (client, app, "rollback"),
        RemoteCommand::History { client, app, .. } => (client, app, "history"),
    };
    let app_id = store
        .app_id(client, app)
        .map_err(|_| eyre!("app no encontrada: {client}/{app}"))?;
    if !store.deploy_key_allows(key_name, &app_id)? {
        bail!("la clave `{key_name}` no tiene permiso para {action} en {client}/{app}");
    }
    let actor = format!("ssh:{key_name}");

    match cli.command {
        RemoteCommand::Deploy {
            image,
            skip_tasks,
            registry,
            ..
        } => {
            let opts = remote_options(actor, registry, skip_tasks)?;
            run(cfg, store, &app_id, &image, &opts)
        }
        RemoteCommand::Rollback {
            skip_tasks,
            registry,
            ..
        } => {
            let opts = remote_options(actor, registry, skip_tasks)?;
            rollback(cfg, store, &app_id, &opts)
        }
        RemoteCommand::History { limit, .. } => print_history(store, &app_id, limit),
    }
}

fn remote_options(actor: String, registry: RemoteRegistry, skip_tasks: bool) -> Result<Options> {
    Ok(Options {
        actor,
        registry: read_registry_auth(registry.registry_user, registry.token_stdin)?,
        skip_tasks,
    })
}

/// Lee el token del registro desde stdin, nunca de los argumentos (quedarían en
/// logs y en `ps`).
pub fn read_registry_auth(user: Option<String>, token_stdin: bool) -> Result<Option<RegistryAuth>> {
    if !token_stdin {
        if user.is_some() {
            bail!("--registry-user requiere --token-stdin");
        }
        return Ok(None);
    }
    let mut token = String::new();
    std::io::stdin().read_to_string(&mut token)?;
    let token = token.trim().to_string();
    if token.is_empty() {
        bail!("--token-stdin no recibió ningún token");
    }
    Ok(Some(RegistryAuth {
        username: user.unwrap_or_else(|| "token".to_string()),
        token,
    }))
}

pub fn print_history(store: &Store, app_id: &str, limit: usize) -> Result<()> {
    for d in store.list_deploys(app_id, limit)? {
        println!(
            "{}\t{}\t{}\t{}\t{}{}",
            d.started_at.format("%Y-%m-%d %H:%M:%S"),
            d.status,
            d.container,
            d.image_ref,
            d.actor,
            d.message
                .map(|m| format!("\t{}", m.lines().next().unwrap_or_default()))
                .unwrap_or_default()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn app(upstream: &str) -> App {
        App {
            id: "app-1".into(),
            client_slug: "nubit".into(),
            slug: "web".into(),
            domain: "web.example.com".into(),
            upstream: upstream.into(),
            notes: None,
            created_at: Utc::now(),
        }
    }

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn config(env_dir: &Path) -> Config {
        toml::from_str(&format!(
            "data_dir = \"/tmp/x\"\ncaddyfile_path = \"/tmp/Caddyfile\"\ncaddy_managed_path = \"/tmp/m.caddy\"\ndeploy_env_dir = \"{}\"\n",
            env_dir.display()
        ))
        .unwrap()
    }

    fn target(networks: &[&str]) -> DeployTarget {
        DeployTarget {
            app_id: "app-1".into(),
            image: "ghcr.io/nubitio/web".into(),
            port: 80,
            health_path: Some("/".into()),
            health_timeout_secs: 60,
            volumes: vec!["web_data:/data".into()],
            memory: Some("512m".into()),
            cpus: None,
            backup_db: false,
            networks: networks.iter().map(|n| n.to_string()).collect(),
            aliases: vec![],
            created_at: Utc::now(),
        }
    }

    fn role(name: &str, kind: RoleKind) -> DeployRole {
        DeployRole {
            app_id: "app-1".into(),
            name: name.into(),
            kind,
            command: vec![
                "php".into(),
                "bin/console".into(),
                "messenger:consume".into(),
                "async".into(),
            ],
            volumes: vec![],
            memory: Some("256m".into()),
            cpus: None,
            health_cmd: None,
            replaces: None,
            timeout_secs: 30,
            app_env: true,
            image_suffix: None,
            created_at: Utc::now(),
        }
    }

    /// Valor del flag repetido (`--network a --network b` -> [a, b]).
    fn flag_values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].as_str())
            .collect()
    }

    #[test]
    fn caddy_network_listed_for_the_roles_is_joined_once_by_the_web() {
        let dir = std::env::temp_dir().join(format!("hostingctl-net-{}", uuid::Uuid::new_v4()));
        let cfg = config(&dir);
        let mut t = target(&["lency_default", "hosting"]);
        t.aliases = vec!["web".into()];
        let args = run_args(&cfg, &app("x:80"), &t, "nubit_web_blue", "img:1");
        assert_eq!(
            flag_values(&args, "--network"),
            vec!["hosting", "name=lency_default,alias=web"]
        );
        let worker = role("worker", RoleKind::Worker);
        let args = role_args(&cfg, &app("x:80"), &t, &worker, "nubit_web_worker", "img:1");
        assert_eq!(
            flag_values(&args, "--network"),
            vec!["lency_default", "hosting"]
        );
    }

    #[test]
    fn web_joins_caddy_and_stack_networks_with_only_the_app_env() {
        let dir = std::env::temp_dir().join(format!("hostingctl-env-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("nubit")).unwrap();
        fs::write(dir.join("nubit/web.env"), "A=1\n").unwrap();
        fs::write(dir.join("nubit/web.migrate.env"), "DB_OWNER_PASSWORD=x\n").unwrap();
        let cfg = config(&dir);
        let args = run_args(
            &cfg,
            &app("x:80"),
            &target(&["web_default"]),
            "nubit_web_blue",
            "img:1",
        );
        assert_eq!(
            flag_values(&args, "--network"),
            vec!["hosting", "web_default"]
        );
        assert_eq!(
            flag_values(&args, "--env-file"),
            vec![dir.join("nubit/web.env").display().to_string()]
        );
        assert!(flag_values(&args, "--label").contains(&"io.nubit.hostingctl.role=web"));

        // Alias solo en las redes del stack, no en la de Caddy.
        let mut with_alias = target(&["web_default"]);
        with_alias.aliases = vec!["php".into(), "app".into()];
        let args = run_args(&cfg, &app("x:80"), &with_alias, "nubit_web_blue", "img:1");
        assert_eq!(
            flag_values(&args, "--network"),
            vec!["hosting", "name=web_default,alias=php,alias=app"]
        );
        assert_eq!(args.last().unwrap(), "img:1");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn openbao_references_go_as_bare_e_flags_and_a_role_literal_wins() {
        let dir = std::env::temp_dir().join(format!("hostingctl-env-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("nubit")).unwrap();
        fs::write(
            dir.join("nubit/web.env"),
            "A=1\nAPP_SECRET=openbao:servers/h/apps/nubit/web#APP_SECRET\nDB=openbao:servers/h/apps/nubit/web#DB\n",
        )
        .unwrap();
        fs::write(dir.join("nubit/web.worker.env"), "DB=literal\n").unwrap();
        let cfg = config(&dir);
        let args = run_args(&cfg, &app("x:80"), &target(&[]), "nubit_web_blue", "img:1");
        assert_eq!(flag_values(&args, "-e"), vec!["APP_SECRET", "DB"]);
        // Los -e van después de los --env-file: Docker les da prioridad igual,
        // pero así se lee en el orden en que se aplican.
        let last_env_file = args.iter().rposition(|a| a == "--env-file").unwrap();
        assert!(args.iter().position(|a| a == "-e").unwrap() > last_env_file);
        // Ningún valor resuelto en los argumentos (visibles en `ps`).
        assert!(
            !args
                .iter()
                .any(|a| a.contains('=') && a.starts_with("APP_SECRET"))
        );

        let mut worker = role("worker", RoleKind::Worker);
        worker.app_env = true;
        let args = role_args(
            &cfg,
            &app("x:80"),
            &target(&[]),
            &worker,
            "nubit_web_worker",
            "img:1",
        );
        assert_eq!(flag_values(&args, "-e"), vec!["APP_SECRET"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn task_runs_attached_with_its_own_env_and_command_after_the_image() {
        let dir = std::env::temp_dir().join(format!("hostingctl-env-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("nubit")).unwrap();
        fs::write(dir.join("nubit/web.env"), "A=1\n").unwrap();
        fs::write(dir.join("nubit/web.migrate.env"), "DB_OWNER_PASSWORD=x\n").unwrap();
        let cfg = config(&dir);
        let mut task = role("migrate", RoleKind::Task);
        task.command = vec!["php".into(), "bin/setup".into()];
        let args = role_args(
            &cfg,
            &app("x:80"),
            &target(&["web_default"]),
            &task,
            "nubit_web_migrate",
            "img:1",
        );
        assert!(args.contains(&"--rm".to_string()));
        assert!(!args.contains(&"-d".to_string()));
        assert_eq!(
            flag_values(&args, "--env-file"),
            vec![
                dir.join("nubit/web.env").display().to_string(),
                dir.join("nubit/web.migrate.env").display().to_string()
            ]
        );
        // Sin tráfico: no entra a la red de Caddy si la app tiene la suya.
        assert_eq!(flag_values(&args, "--network"), vec!["web_default"]);
        assert!(args.contains(&"--no-healthcheck".to_string()));
        assert_eq!(flag_values(&args, "--entrypoint"), vec!["php"]);
        let image = args.iter().position(|a| a == "img:1").unwrap();
        assert_eq!(&args[image + 1..], ["bin/setup"]);

        // Sin las variables de la app: solo las del rol.
        task.app_env = false;
        let args = role_args(
            &cfg,
            &app("x:80"),
            &target(&["web_default"]),
            &task,
            "nubit_web_migrate",
            "img:1",
        );
        assert_eq!(
            flag_values(&args, "--env-file"),
            vec![dir.join("nubit/web.migrate.env").display().to_string()]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worker_is_detached_restartable_and_keeps_its_healthcheck() {
        let cfg = config(Path::new("/nonexistent"));
        let mut worker = role("backup", RoleKind::Worker);
        worker.health_cmd = Some("test -f /backups/.last-success".into());
        let args = role_args(
            &cfg,
            &app("x:80"),
            &target(&[]),
            &worker,
            "nubit_web_backup",
            "img:1",
        );
        assert!(args.contains(&"-d".to_string()));
        assert_eq!(flag_values(&args, "--restart"), vec!["unless-stopped"]);
        assert_eq!(flag_values(&args, "--network"), vec!["hosting"]);
        assert_eq!(
            flag_values(&args, "--health-cmd"),
            vec!["test -f /backups/.last-success"]
        );
        assert!(flag_values(&args, "--env-file").is_empty());
        assert_eq!(flag_values(&args, "--memory"), vec!["256m"]);
    }

    #[test]
    fn docker_names_volumes_and_memory_are_validated() {
        assert!(validate_docker_name("red", "vinka_default").is_ok());
        assert!(validate_docker_name("red", "vinka-worker-1").is_ok());
        assert!(validate_docker_name("red", "-x").is_err());
        assert!(validate_docker_name("red", "a b").is_err());
        assert!(validate_docker_name("red", "").is_err());
        assert!(validate_volume("vinka_backups:/backups").is_ok());
        assert!(validate_volume("/backups").is_err());
        assert!(validate_memory("256m").is_ok());
        assert!(validate_memory("").is_err());
        assert!(validate_memory("1 g").is_err());
    }

    #[test]
    fn image_ref_must_belong_to_the_configured_image() {
        let image = "ghcr.io/nubitio/web";
        assert!(validate_image_ref(image, "ghcr.io/nubitio/web:3f2a1c").is_ok());
        assert!(validate_image_ref(image, &format!("ghcr.io/nubitio/web@{DIGEST}")).is_ok());
        assert!(validate_image_ref(image, &format!("ghcr.io/nubitio/web:v1.2@{DIGEST}")).is_ok());

        for bad in [
            "ghcr.io/nubitio/other:1",
            "ghcr.io/nubitio/web-evil:1",
            "ghcr.io/nubitio/web/evil:1",
            "ghcr.io/nubitio/web",
            "ghcr.io/nubitio/web:",
            "ghcr.io/nubitio/web:-x",
            "ghcr.io/nubitio/web:a b",
            "ghcr.io/nubitio/web@sha256:abc",
            "ghcr.io/nubitio/web:1 --privileged",
        ] {
            assert!(validate_image_ref(image, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn image_repo_rejects_tags_and_uppercase() {
        assert!(validate_image_repo("ghcr.io/nubitio/web").is_ok());
        assert!(validate_image_repo("localhost:5000/web").is_ok());
        assert!(validate_image_repo("nginx").is_ok());
        assert!(validate_image_repo("ghcr.io/nubitio/web:latest").is_err());
        assert!(validate_image_repo("ghcr.io/Nubitio/web").is_err());
        assert!(validate_image_repo("ghcr.io//web").is_err());
    }

    #[test]
    fn registry_auth_is_written_for_the_right_host() {
        let auth = RegistryAuth {
            username: "bot".into(),
            token: "s3cret".into(),
        };
        let ghcr: serde_json::Value =
            serde_json::from_str(&docker_auth_config("ghcr.io", &auth)).unwrap();
        assert_eq!(ghcr["auths"]["ghcr.io"]["auth"], "Ym90OnMzY3JldA==");
        let hub: serde_json::Value =
            serde_json::from_str(&docker_auth_config("docker.io", &auth)).unwrap();
        assert!(hub["auths"]["https://index.docker.io/v1/"]["auth"].is_string());
    }

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"\xff\xfe\xfd"), "//79");
    }

    #[test]
    fn registry_host_follows_docker_rules() {
        assert_eq!(registry_host("ghcr.io/nubitio/web"), "ghcr.io");
        assert_eq!(registry_host("localhost:5000/web"), "localhost:5000");
        assert_eq!(registry_host("library/nginx"), "docker.io");
        assert_eq!(registry_host("nginx"), "docker.io");
    }

    #[test]
    fn plan_alternates_colors_and_leaves_foreign_containers_alone() {
        let plan = plan_containers(&app("nubit_web_blue:8080"), None);
        assert_eq!(plan.next, "nubit_web_green");
        assert_eq!(plan.current, Current::Ours("nubit_web_blue".into()));

        let plan = plan_containers(&app("nubit_web_green:8080"), None);
        assert_eq!(plan.next, "nubit_web_blue");

        let plan = plan_containers(&app("tomcat_nubit:8080"), None);
        assert_eq!(plan.next, "nubit_web_blue");
        assert_eq!(plan.current, Current::Foreign("tomcat_nubit".into()));

        let plan = plan_containers(&app("https://api.example.com"), None);
        assert_eq!(plan.current, Current::None);

        // Caddy en el alias estable: manda el color que corre.
        let plan = plan_containers(&app("nubit_web_live:8080"), Some("nubit_web_green".into()));
        assert_eq!(plan.next, "nubit_web_blue");
        assert_eq!(plan.current, Current::Ours("nubit_web_green".into()));
        let plan = plan_containers(&app("nubit_web_live:8080"), None);
        assert_eq!(plan.next, "nubit_web_blue");
        assert_eq!(plan.current, Current::None);
        // Fuera del alias, el color que corre no cambia el plan.
        let plan = plan_containers(&app("nubit_web_blue:8080"), Some("nubit_web_green".into()));
        assert_eq!(plan.current, Current::Ours("nubit_web_blue".into()));
    }

    #[test]
    fn rollback_goes_to_the_previous_different_successful_image() {
        let deploy = |image: &str, status: &str| crate::store::Deploy {
            id: image.into(),
            app_id: "app-1".into(),
            image_ref: image.into(),
            container: "c".into(),
            status: status.into(),
            actor: "me".into(),
            message: None,
            started_at: Utc::now(),
            finished_at: None,
        };
        let history = vec![
            deploy("ghcr.io/o/web:4", "failed"),
            deploy("ghcr.io/o/web:3", "succeeded"),
            deploy("ghcr.io/o/web:3", "succeeded"),
            deploy("ghcr.io/o/web:2", "succeeded"),
            deploy("docker.io/old/web:1", "succeeded"),
        ];
        assert_eq!(
            rollback_candidate(&history, "ghcr.io/o/web").as_deref(),
            Some("ghcr.io/o/web:2")
        );
        assert_eq!(rollback_candidate(&history[..2], "ghcr.io/o/web"), None);
        // Con el repositorio cambiado no se vuelve a imágenes del anterior.
        assert_eq!(rollback_candidate(&history, "ghcr.io/o/new"), None);
    }

    #[test]
    fn deploy_events_rank_partial_as_error_and_carry_the_app() {
        use crate::events::Priority;
        let web = app("x:80");
        let ok = deploy_event(&web, "deploy", "succeeded", "img:2", "ci", 42, None);
        assert_eq!(ok.priority, Priority::Info);
        let entry = ok.journal_entry();
        assert!(entry.contains("HOSTINGCTL_STATUS=succeeded\n"), "{entry}");
        assert!(entry.contains("HOSTINGCTL_KIND=deploy\n"), "{entry}");
        assert!(entry.contains(&format!(
            "HOSTINGCTL_APP={}/{}\n",
            web.client_slug, web.slug
        )));

        let partial = deploy_event(
            &web,
            "redeploy",
            "partial",
            "img:2",
            "ci",
            9,
            Some("worker x\ndetalle"),
        );
        assert_eq!(partial.priority, Priority::Error);
        assert!(
            partial.message.ends_with("— worker x"),
            "{}",
            partial.message
        );
        assert!(
            partial
                .journal_entry()
                .contains("HOSTINGCTL_ERROR=worker x\n")
        );

        let failed = deploy_event(&web, "rollback", "failed", "img:1", "ci", 3, Some("boom"));
        assert_eq!(failed.priority, Priority::Warning);
    }

    #[test]
    fn a_partial_deploy_is_the_current_image_and_is_kept() {
        let deploy = |image: &str, status: &str| crate::store::Deploy {
            id: image.into(),
            app_id: "app-1".into(),
            image_ref: image.into(),
            container: "c".into(),
            status: status.into(),
            actor: "me".into(),
            message: None,
            started_at: Utc::now(),
            finished_at: None,
        };
        // La web pasó a :3 aunque falló un worker; :2 fue el último completo.
        let history = vec![
            deploy("ghcr.io/o/web:4", "failed"),
            deploy("ghcr.io/o/web:3", "partial"),
            deploy("ghcr.io/o/web:2", "succeeded"),
            deploy("ghcr.io/o/web:1", "partial"),
            deploy("ghcr.io/o/web:0", "succeeded"),
        ];
        assert_eq!(
            rollback_candidate(&history, "ghcr.io/o/web").as_deref(),
            Some("ghcr.io/o/web:2")
        );
        // Si lo último completo es la misma imagen, se salta el partial :1.
        let history2 = vec![
            deploy("ghcr.io/o/web:2", "succeeded"),
            deploy("ghcr.io/o/web:1", "partial"),
            deploy("ghcr.io/o/web:0", "succeeded"),
        ];
        assert_eq!(
            rollback_candidate(&history2, "ghcr.io/o/web").as_deref(),
            Some("ghcr.io/o/web:0")
        );
        // La limpieza de imágenes nunca borra la que está sirviendo.
        assert_eq!(
            refs_to_keep(&history, "ghcr.io/o/web", 1),
            vec!["ghcr.io/o/web:3"]
        );
    }

    #[test]
    fn prune_keeps_the_last_distinct_successful_images_of_the_repo() {
        let deploy = |image: &str, status: &str| crate::store::Deploy {
            id: image.into(),
            app_id: "app-1".into(),
            image_ref: image.into(),
            container: "c".into(),
            status: status.into(),
            actor: "me".into(),
            message: None,
            started_at: Utc::now(),
            finished_at: None,
        };
        let history = vec![
            deploy("ghcr.io/o/web:5", "succeeded"),
            deploy("ghcr.io/o/web:6", "failed"),
            deploy("ghcr.io/o/web:5", "succeeded"),
            deploy("docker.io/old/web:1", "succeeded"),
            deploy("ghcr.io/o/web:4", "succeeded"),
            deploy("ghcr.io/o/web:3", "succeeded"),
            deploy("ghcr.io/o/web:2", "succeeded"),
        ];
        assert_eq!(
            refs_to_keep(&history, "ghcr.io/o/web", 3),
            vec!["ghcr.io/o/web:5", "ghcr.io/o/web:4", "ghcr.io/o/web:3"]
        );
        // Nunca menos de una: la que está sirviendo.
        assert_eq!(
            refs_to_keep(&history, "ghcr.io/o/web", 0),
            vec!["ghcr.io/o/web:5"]
        );
    }

    #[test]
    fn lock_rejects_a_second_deploy_and_recovers_stale_locks() {
        let dir = std::env::temp_dir().join(format!("hostingctl-lock-{}", uuid::Uuid::new_v4()));
        let first = DeployLock::acquire(&dir, "app").unwrap();
        assert!(DeployLock::acquire(&dir, "app").is_err());
        drop(first);
        assert!(DeployLock::acquire(&dir, "app").is_ok());

        assert_eq!(active_deploy_pid(&dir), None);
        let _held = DeployLock::acquire(&dir, "other").unwrap();
        assert_eq!(active_deploy_pid(&dir), Some(std::process::id()));
        drop(_held);

        // Un archivo que quedó de un proceso muerto no bloquea: el kernel soltó su lock.
        fs::write(dir.join("app.lock"), "999999999\n").unwrap();
        assert!(DeployLock::acquire(&dir, "app").is_ok());
        // El pid de otro usuario (aquí, 1) ya no cuenta: solo el flock decide.
        fs::write(dir.join("app.lock"), "1\n").unwrap();
        let held = DeployLock::acquire(&dir, "app").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("app.lock")).unwrap().trim(),
            std::process::id().to_string()
        );
        let err = DeployLock::acquire(&dir, "app").err().unwrap().to_string();
        assert!(err.contains(&std::process::id().to_string()), "{err}");
        drop(held);
        let _ = fs::remove_dir_all(dir);
    }

    fn key(name: &str, public_key: &str) -> DeployKey {
        DeployKey {
            id: name.into(),
            name: name.into(),
            public_key: public_key.into(),
            apps: vec![],
            scope: "deploy".into(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn authorized_keys_keeps_other_lines_and_replaces_the_managed_section() {
        let existing = format!(
            "ssh-ed25519 AAAAadmin admin@laptop\n\n{KEYS_BEGIN}\nrestrict,command=\"old\" ssh-ed25519 AAAAold\n{KEYS_END}\n"
        );
        let out = render_authorized_keys(
            &existing,
            &[key("gha-web", "ssh-ed25519 AAAAweb")],
            "/usr/local/bin/hostingctl",
        )
        .unwrap();
        assert!(out.starts_with("ssh-ed25519 AAAAadmin admin@laptop\n\n"));
        assert!(out.contains(
            "restrict,command=\"/usr/local/bin/hostingctl deploy-ssh --key gha-web\" ssh-ed25519 AAAAweb hostingctl-deploy-gha-web\n"
        ));
        assert!(!out.contains("AAAAold"));
        assert_eq!(out.matches(KEYS_BEGIN).count(), 1);

        let cleared = render_authorized_keys(&out, &[], "/x").unwrap();
        assert_eq!(cleared, "ssh-ed25519 AAAAadmin admin@laptop\n");
    }

    #[test]
    fn ops_keys_get_their_own_forced_command() {
        let mut ops = key("claude", "ssh-ed25519 AAAAops");
        ops.scope = "ops".into();
        let out = render_authorized_keys("", &[ops], "/usr/local/bin/hostingctl").unwrap();
        assert!(
            out.contains(
                "restrict,command=\"/usr/local/bin/hostingctl ops-ssh --key claude\" ssh-ed25519 AAAAops hostingctl-ops-claude\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn authorized_keys_refuses_a_key_that_is_already_unrestricted() {
        let err = render_authorized_keys(
            "ssh-ed25519 AAAAweb someone\n",
            &[key("gha-web", "ssh-ed25519 AAAAweb")],
            "/x",
        );
        assert!(err.is_err());
    }

    #[test]
    fn public_keys_are_normalized_and_options_rejected() {
        assert_eq!(
            normalize_public_key("ssh-ed25519 AAAAC3Nz+/= gha@ci\n").unwrap(),
            "ssh-ed25519 AAAAC3Nz+/="
        );
        assert!(normalize_public_key("command=\"sh\" ssh-ed25519 AAAA").is_err());
        assert!(normalize_public_key("ssh-dss AAAA").is_err());
        assert!(normalize_public_key("ssh-ed25519").is_err());
    }

    #[test]
    fn remote_cli_accepts_only_known_commands() {
        let cli = RemoteCli::try_parse_from(
            "deploy nubit web ghcr.io/nubitio/web:1 --registry-user bot --token-stdin"
                .split_whitespace(),
        )
        .unwrap();
        assert!(matches!(cli.command, RemoteCommand::Deploy { .. }));
        assert!(RemoteCli::try_parse_from("rm -rf /".split_whitespace()).is_err());
        assert!(RemoteCli::try_parse_from("deploy nubit web".split_whitespace()).is_err());
    }

    #[test]
    fn remote_cli_can_skip_tasks_on_deploy_and_rollback() {
        let cli = RemoteCli::try_parse_from(
            "deploy nubit web ghcr.io/nubitio/web:1 --skip-tasks".split_whitespace(),
        )
        .unwrap();
        assert!(matches!(
            cli.command,
            RemoteCommand::Deploy {
                skip_tasks: true,
                ..
            }
        ));
        let cli = RemoteCli::try_parse_from("rollback nubit web".split_whitespace()).unwrap();
        assert!(matches!(
            cli.command,
            RemoteCommand::Rollback {
                skip_tasks: false,
                ..
            }
        ));
    }

    #[test]
    fn cpus_limit_reaches_the_web_and_the_roles() {
        let dir = std::env::temp_dir().join(format!("hostingctl-cpus-{}", uuid::Uuid::new_v4()));
        let cfg = config(&dir);
        let mut t = target(&[]);
        let args = run_args(&cfg, &app("x:80"), &t, "nubit_web_blue", "img:1");
        assert!(flag_values(&args, "--cpus").is_empty());
        t.cpus = Some("2".into());
        let args = run_args(&cfg, &app("x:80"), &t, "nubit_web_blue", "img:1");
        assert_eq!(flag_values(&args, "--cpus"), vec!["2"]);
        let mut worker = role("worker", RoleKind::Worker);
        worker.cpus = Some("0.5".into());
        let args = role_args(&cfg, &app("x:80"), &t, &worker, "nubit_web_worker", "img:1");
        assert_eq!(flag_values(&args, "--cpus"), vec!["0.5"]);
    }

    #[test]
    fn cpus_must_be_a_positive_number() {
        assert!(validate_cpus("2").is_ok());
        assert!(validate_cpus("0.5").is_ok());
        assert!(validate_cpus("").is_err());
        assert!(validate_cpus("0").is_err());
        assert!(validate_cpus("-1").is_err());
        assert!(validate_cpus("1e3").is_err());
        assert!(validate_cpus("inf").is_err());
        assert!(validate_cpus("2 --privileged").is_err());
    }

    #[test]
    fn sibling_image_follows_the_web_tag_and_refuses_digests() {
        let image = "ghcr.io/acme/shop";
        assert_eq!(
            role_image_ref(image, "ghcr.io/acme/shop:sha-1a2b3c4", Some("-cron")).unwrap(),
            "ghcr.io/acme/shop-cron:sha-1a2b3c4"
        );
        assert_eq!(
            role_image_ref(image, "ghcr.io/acme/shop:v1", None).unwrap(),
            "ghcr.io/acme/shop:v1"
        );
        // Un digest es de la web: la hermana no tiene ese mismo digest.
        assert!(role_image_ref(image, "ghcr.io/acme/shop@sha256:abc", Some("-cron")).is_err());
        assert!(role_image_ref(image, "ghcr.io/acme/shop:v1@sha256:abc", Some("-cron")).is_err());
        for bad in [
            "cron",
            "-",
            "-cron-",
            "/evil",
            "-Cron",
            "-a/b",
            "-cron:latest",
        ] {
            assert!(validate_image_suffix(bad).is_err(), "{bad}");
        }
        assert!(validate_image_suffix("-cron").is_ok());
        assert!(validate_image_suffix("_worker.v2").is_ok());
    }

    #[test]
    fn pruning_covers_sibling_images() {
        let refs = vec![
            "ghcr.io/acme/shop:sha-1".to_string(),
            "ghcr.io/acme/shop@sha256:ab".to_string(),
        ];
        let out = with_siblings("ghcr.io/acme/shop", &refs, &["-cron".to_string()]);
        assert_eq!(
            out,
            vec![
                "ghcr.io/acme/shop:sha-1",
                "ghcr.io/acme/shop@sha256:ab",
                "ghcr.io/acme/shop-cron:sha-1"
            ]
        );
    }
}
