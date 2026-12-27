//! Deploys pedidos por GitHub Actions a través de nubit-control (ADR-019 de Control).
//!
//! El job de GitHub le entrega a Control su token OIDC y lo que quiere
//! desplegar; Control lo encola como comando `app.deploy` para el agente de este
//! servidor. Control es solo el buzón: aquí se vuelve a verificar el token con
//! las llaves de GitHub y se exige un permiso local (`deploy oidc-add`) para ese
//! repo, rama, entorno y workflow. Recién entonces corre `hostingctl deploy run`
//! (o el script del permiso) en un proceso aparte, para que el agente siga
//! atendiendo mientras dura el deploy.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use color_eyre::eyre::{Result, bail, eyre};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    oidc::{self, GithubClaims, Requested, Verifier},
    store::{OidcTarget, Store},
};

/// Tipo del comando de Control.
pub const KIND: &str = "app.deploy";
/// Un deploy que pasa de esto se mata.
const DEPLOY_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Lo que se guarda y se reporta del log: el final, que es lo que explica un fallo.
const MAX_LOG: usize = 64 * 1024;
/// Variable con la que el proceso hijo recibe quién desplegó, para el historial.
pub const ACTOR_ENV: &str = "HOSTINGCTL_DEPLOY_ACTOR";

/// Payload de `app.deploy`, tal como lo encola Control.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Payload {
    oidc_token: String,
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    app: Option<String>,
    /// Nombre de un permiso con script (`deploy oidc-add --hook`).
    #[serde(default)]
    hook: Option<String>,
    /// Imagen completa para una app: `<repo>:<tag>` o `<repo>@sha256:...`.
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    registry_user: Option<String>,
    /// Token de un solo uso para descargar la imagen (el `GITHUB_TOKEN` del job).
    #[serde(default)]
    registry_token: Option<String>,
    #[serde(default)]
    skip_tasks: bool,
    /// Lo que Control guarda del job para mostrarle el resultado; aquí no se usa.
    #[serde(default)]
    #[allow(dead_code)]
    github: Option<Value>,
}

/// Lo que se va a ejecutar una vez aceptado el pedido.
#[derive(Debug, PartialEq, Eq)]
struct Job {
    program: PathBuf,
    args: Vec<String>,
    stdin: Option<String>,
    what: String,
}

/// Un deploy aceptado y en curso.
pub struct Started {
    pub what: String,
    pub actor: String,
    running: Running,
}

/// Cómo terminó un deploy: código de salida y el final de su log.
#[derive(Debug, PartialEq, Eq)]
pub struct Finished {
    pub exit_code: i32,
    pub log: String,
}

impl Finished {
    pub fn output(&self) -> Value {
        json!({ "exitCode": self.exit_code, "log": self.log })
    }
}

impl Started {
    /// `Some` cuando el deploy terminó.
    pub fn poll(&self) -> Option<Finished> {
        let code = self.running.exit.try_recv().ok()?;
        Some(Finished {
            exit_code: code,
            log: self.running.log_tail(),
        })
    }
}

/// Corre `hostingctl <args>` en segundo plano, como un deploy: para las acciones
/// del portal, que Control pide sin token de GitHub (`crate::portal`).
pub fn start_local(
    exe: &Path,
    args: Vec<String>,
    stdin: Option<String>,
    actor: String,
    what: String,
) -> Result<Started> {
    let job = Job {
        program: exe.to_path_buf(),
        args,
        stdin,
        what,
    };
    let running = spawn(&job, &actor)?;
    Ok(Started {
        what: job.what,
        actor,
        running,
    })
}

/// Verifica el token y el permiso, y arranca el deploy. Un error es un pedido
/// rechazado: no se ejecutó nada.
pub fn start(
    store: &Store,
    verifier: &Verifier,
    exe: &Path,
    payload: &Value,
    now: i64,
) -> Result<Started> {
    let payload: Payload = serde_json::from_value(payload.clone())
        .map_err(|e| eyre!("payload de app.deploy no válido: {e}"))?;
    let claims = verifier.verify(payload.oidc_token.trim(), now)?;
    let requested = requested(&payload)?;
    let grants = store.list_oidc_grants()?;
    let grant = oidc::authorize(&claims, &grants, &requested)?;
    let job = build_job(exe, &grant.target, &payload, &claims)?;
    // Al final: un pedido rechazado por otra causa se puede corregir y reintentar.
    if !store.claim_oidc_jti(&claims.jti, claims.exp, now)? {
        bail!("este token ya se usó en este servidor; pide uno nuevo");
    }
    let actor = claims.actor_label();
    let running = spawn(&job, &actor)?;
    Ok(Started {
        what: job.what,
        actor,
        running,
    })
}

fn requested(payload: &Payload) -> Result<Requested> {
    match (&payload.client, &payload.app, &payload.hook) {
        (Some(client), Some(app), None) => {
            for s in [client, app] {
                if !is_slug(s) {
                    bail!("`{s}` no es un slug de hostingctl");
                }
            }
            Ok(Requested::App {
                client: client.clone(),
                app: app.clone(),
            })
        }
        (None, None, Some(hook)) if is_slug(hook) => Ok(Requested::Hook { name: hook.clone() }),
        _ => bail!("pide una app (`client` y `app`) o un script (`hook`)"),
    }
}

fn is_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn build_job(
    exe: &Path,
    target: &OidcTarget,
    payload: &Payload,
    claims: &GithubClaims,
) -> Result<Job> {
    let registry = match (&payload.registry_user, &payload.registry_token) {
        (_, Some(token)) if !token.is_empty() => {
            let user = payload
                .registry_user
                .clone()
                .unwrap_or_else(|| claims.actor.clone());
            if !is_github_login(&user) {
                bail!("registryUser no válido");
            }
            Some((user, token.clone()))
        }
        (Some(_), _) => bail!("registryUser requiere registryToken"),
        _ => None,
    };
    match target {
        OidcTarget::App { label, .. } => {
            let image = payload
                .image
                .as_deref()
                .ok_or_else(|| eyre!("falta la imagen a desplegar"))?;
            let (client, app) = label.split_once('/').unwrap_or_default();
            let mut args = vec![
                "deploy".to_string(),
                "run".into(),
                client.into(),
                app.into(),
                image.into(),
            ];
            if payload.skip_tasks {
                args.push("--skip-tasks".into());
            }
            let stdin = registry.map(|(user, token)| {
                args.extend(["--registry-user".into(), user, "--token-stdin".into()]);
                token
            });
            Ok(Job {
                program: exe.to_path_buf(),
                args,
                stdin,
                what: format!("deploy de {label} con {image}"),
            })
        }
        OidcTarget::Hook(path) => {
            if payload.image.is_some() || payload.skip_tasks {
                bail!("un script no recibe imagen ni skipTasks");
            }
            if !is_github_login(&claims.actor) {
                bail!("actor de GitHub no válido");
            }
            // El commit y el actor salen del token firmado, no del pedido.
            Ok(Job {
                program: path.clone(),
                args: vec!["deploy".into(), claims.sha.clone(), claims.actor.clone()],
                stdin: registry.map(|(_, token)| token),
                what: format!(
                    "script {} en {}",
                    path.display(),
                    &claims.sha[..claims.sha.len().min(7)]
                ),
            })
        }
    }
}

fn is_github_login(s: &str) -> bool {
    let name = s.strip_suffix("[bot]").unwrap_or(s);
    !name.is_empty()
        && name.len() <= 39
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

struct Running {
    log: Arc<Mutex<Vec<u8>>>,
    exit: mpsc::Receiver<i32>,
}

impl Running {
    fn log_tail(&self) -> String {
        let log = self.log.lock().map(|l| l.clone()).unwrap_or_default();
        String::from_utf8_lossy(&log).into_owned()
    }
}

fn spawn(job: &Job, actor: &str) -> Result<Running> {
    let (out_reader, out_writer) = std::io::pipe()?;
    let err_writer = out_writer.try_clone()?;
    let mut child = Command::new(&job.program)
        .args(&job.args)
        .env(ACTOR_ENV, actor)
        .stdin(if job.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(out_writer)
        .stderr(err_writer)
        .spawn()?;
    if let Some(secret) = &job.stdin
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(secret.as_bytes())?;
    }
    let child: Arc<Mutex<Child>> = Arc::new(Mutex::new(child));
    let log = Arc::new(Mutex::new(Vec::new()));
    let (exit_tx, exit_rx) = mpsc::channel::<i32>();
    let done = Arc::new(AtomicBool::new(false));

    let watched = Arc::clone(&child);
    let watchdog_done = Arc::clone(&done);
    let started = Instant::now();
    thread::spawn(move || {
        while !watchdog_done.load(Ordering::SeqCst) {
            if started.elapsed() > DEPLOY_TIMEOUT {
                if let Ok(mut c) = watched.lock() {
                    let _ = c.kill();
                }
                return;
            }
            thread::sleep(Duration::from_secs(5));
        }
    });

    let sink = Arc::clone(&log);
    thread::spawn(move || {
        let mut out = out_reader;
        let mut buf = [0u8; 8192];
        loop {
            match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut log) = sink.lock() {
                        log.extend_from_slice(&buf[..n]);
                        if log.len() > MAX_LOG {
                            let cut = log.len() - MAX_LOG;
                            log.drain(..cut);
                        }
                    }
                }
            }
        }
        let code = loop {
            let status = child
                .lock()
                .ok()
                .and_then(|mut c| c.try_wait().ok().flatten());
            if let Some(status) = status {
                break status.code().unwrap_or(-1);
            }
            thread::sleep(Duration::from_millis(200));
        };
        done.store(true, Ordering::SeqCst);
        let _ = exit_tx.send(code);
    });

    Ok(Running { log, exit: exit_rx })
}

/// Si el proceso es un deploy pedido por GitHub Actions o por el portal, quién
/// lo pidió.
pub fn actor_from_env() -> Option<String> {
    std::env::var(ACTOR_ENV)
        .ok()
        .filter(|a| (a.starts_with("oidc:") || a.starts_with("portal:")) && a.len() <= 200)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims() -> GithubClaims {
        serde_json::from_value(json!({
            "jti": "j", "exp": 0, "iat": 0,
            "repository": "nubitio/web", "repository_id": "1", "ref": "refs/heads/main",
            "sha": "0123456789abcdef0123456789abcdef01234567", "environment": "production",
            "job_workflow_ref": oidc::DEFAULT_WORKFLOW, "event_name": "push", "actor": "johan",
            "run_id": "9", "runner_environment": "github-hosted"
        }))
        .unwrap()
    }

    fn payload(value: Value) -> Payload {
        serde_json::from_value(value).unwrap()
    }

    fn app_target() -> OidcTarget {
        OidcTarget::App {
            app_id: "a".into(),
            label: "nubit/web".into(),
        }
    }

    #[test]
    fn an_app_deploy_runs_deploy_run_with_the_token_on_stdin() {
        let job = build_job(
            Path::new("/usr/local/bin/hostingctl"),
            &app_target(),
            &payload(json!({
                "oidcToken": "t", "client": "nubit", "app": "web",
                "image": "ghcr.io/nubitio/web:v1.2.3", "registryUser": "johan", "registryToken": "tok",
                "skipTasks": false, "github": {"runId": "9"}
            })),
            &claims(),
        )
        .unwrap();
        assert_eq!(
            job.args,
            [
                "deploy",
                "run",
                "nubit",
                "web",
                "ghcr.io/nubitio/web:v1.2.3",
                "--registry-user",
                "johan",
                "--token-stdin"
            ]
        );
        assert_eq!(job.stdin.as_deref(), Some("tok"));
    }

    #[test]
    fn a_hook_gets_commit_and_actor_from_the_signed_token() {
        let job = build_job(
            Path::new("/x"),
            &OidcTarget::Hook("/usr/local/bin/dimexa-deploy".into()),
            &payload(json!({"oidcToken": "t", "hook": "dimexa", "registryToken": "tok"})),
            &claims(),
        )
        .unwrap();
        assert_eq!(job.program, PathBuf::from("/usr/local/bin/dimexa-deploy"));
        assert_eq!(
            job.args,
            [
                "deploy",
                "0123456789abcdef0123456789abcdef01234567",
                "johan"
            ]
        );
        assert!(
            build_job(
                Path::new("/x"),
                &OidcTarget::Hook("/h".into()),
                &payload(json!({"oidcToken": "t", "hook": "dimexa", "image": "x"})),
                &claims()
            )
            .is_err()
        );
    }

    #[test]
    fn requests_name_an_app_or_a_hook_with_valid_slugs() {
        let p = |v: Value| payload(v);
        assert!(
            requested(&p(
                json!({"oidcToken": "t", "client": "nubit", "app": "web"})
            ))
            .is_ok()
        );
        assert!(requested(&p(json!({"oidcToken": "t", "hook": "dimexa"}))).is_ok());
        assert!(
            requested(&p(
                json!({"oidcToken": "t", "client": "nubit", "app": "w", "hook": "d"})
            ))
            .is_err()
        );
        assert!(
            requested(&p(
                json!({"oidcToken": "t", "client": "../x", "app": "web"})
            ))
            .is_err()
        );
        assert!(serde_json::from_value::<Payload>(json!({"oidcToken": "t", "cmd": "rm"})).is_err());
    }

    #[test]
    fn a_rejected_request_runs_nothing() {
        let store = Store::open(
            &std::env::temp_dir().join(format!("hostingctl-ci-{}.db", uuid::Uuid::new_v4())),
        )
        .unwrap();
        let verifier = Verifier::new("https://deploy.example");
        let err = start(
            &store,
            &verifier,
            Path::new("/bin/false"),
            &json!({"oidcToken": "not.a.token", "client": "nubit", "app": "web"}),
            0,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("token"), "{err}");
    }

    #[test]
    fn the_child_output_and_exit_code_are_kept() {
        let job = Job {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "read t; echo got:$t; echo err >&2; exit 3".into(),
            ],
            stdin: Some("secret\n".into()),
            what: "test".into(),
        };
        let started = Started {
            what: job.what.clone(),
            actor: "oidc:test".into(),
            running: spawn(&job, "oidc:test").unwrap(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let finished = loop {
            if let Some(f) = started.poll() {
                break f;
            }
            assert!(Instant::now() < deadline, "the child never finished");
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(finished.exit_code, 3);
        assert!(finished.log.contains("got:secret"), "{}", finished.log);
        assert!(finished.log.contains("err"), "{}", finished.log);
        assert_eq!(finished.output()["exitCode"], 3);
    }
}
