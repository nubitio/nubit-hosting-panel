//! `hostingctl deploy serve`: recibe los deploys de GitHub Actions por HTTPS.
//!
//! Escucha solo en una dirección local; Caddy le pasa el tráfico de la URL de
//! deploy del servidor. Cada petición trae el token OIDC del job en
//! `Authorization: Bearer`; si [`oidc`] lo acepta, corre el deploy en un proceso
//! hijo (`hostingctl deploy run`, o el script del permiso) y devuelve su salida
//! a medida que avanza. La última línea es `hostingctl-exit: <código>`: el
//! código HTTP ya se envió cuando el deploy empieza, así que el workflow decide
//! con esa línea si el deploy salió bien.

use std::{
    io::{Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use color_eyre::eyre::{Result, bail, eyre};
use serde::Deserialize;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::{
    config::Config,
    oidc::{self, GithubClaims, Requested, Verifier},
    store::{OidcTarget, Store},
};

const MAX_BODY: u64 = 16 * 1024;
/// Deploys a la vez en todo el servidor; el resto recibe 429 y reintenta.
const MAX_RUNNING: usize = 4;
/// Un deploy que pasa de esto se mata (el job de GitHub ya habrá caducado).
const DEPLOY_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const EXIT_MARKER: &str = "hostingctl-exit:";
/// Variable con la que el proceso hijo recibe quién desplegó, para el historial.
pub const ACTOR_ENV: &str = "HOSTINGCTL_DEPLOY_ACTOR";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployRequest {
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
}

/// Lo que se va a ejecutar una vez aceptada la petición.
#[derive(Debug, PartialEq, Eq)]
struct Job {
    program: PathBuf,
    args: Vec<String>,
    stdin: Option<String>,
    what: String,
}

/// Error con el código HTTP que se le devuelve al workflow.
struct Rejection {
    status: u16,
    message: String,
}

fn reject(status: u16, message: impl Into<String>) -> Rejection {
    Rejection {
        status,
        message: message.into(),
    }
}

pub fn serve(cfg: &Config) -> Result<()> {
    let oidc_cfg = cfg.deploy_oidc.as_ref().ok_or_else(|| {
        eyre!("falta configurar los deploys por OIDC: `hostingctl deploy oidc-setup`")
    })?;
    let addr: SocketAddr = oidc_cfg
        .listen
        .parse()
        .map_err(|_| eyre!("dirección no válida: {}", oidc_cfg.listen))?;
    let server = Server::http(addr).map_err(|e| eyre!("no se pudo escuchar en {addr}: {e}"))?;
    eprintln!(
        "deploy serve: escuchando en {addr}, audience {}",
        oidc_cfg.audience
    );

    let verifier = Arc::new(Verifier::new(&oidc_cfg.audience));
    let running = Arc::new(AtomicUsize::new(0));
    let exe = std::env::current_exe()?;
    let db_path = cfg.db_path();

    for request in server.incoming_requests() {
        let verifier = Arc::clone(&verifier);
        let running = Arc::clone(&running);
        let exe = exe.clone();
        let db_path = db_path.clone();
        thread::spawn(move || handle(request, &verifier, &running, &exe, &db_path));
    }
    Ok(())
}

fn handle(mut request: Request, verifier: &Verifier, running: &AtomicUsize, exe: &Path, db: &Path) {
    let from = header(&request, "X-Forwarded-For").unwrap_or_else(|| {
        request
            .remote_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_default()
    });
    match (request.method(), request.url()) {
        (Method::Get, "/healthz") => {
            let _ = request.respond(Response::from_string("ok\n"));
            return;
        }
        (Method::Post, "/v1/deploy") => {}
        _ => {
            let _ = request.respond(text(404, "no encontrado\n"));
            return;
        }
    }

    // El cupo se toma recién con el token aceptado: una petición sin token
    // válido (o lenta a propósito) no puede ocupar el lugar de un deploy.
    let accepted = accept(&mut request, verifier, exe, db);
    match accepted {
        Err(r) => {
            eprintln!(
                "deploy serve: rechazado ({}) desde {from}: {}",
                r.status, r.message
            );
            let _ = request.respond(text(r.status, &format!("{}\n", r.message)));
        }
        Ok((claims, job)) => {
            if running.fetch_add(1, Ordering::SeqCst) >= MAX_RUNNING {
                running.fetch_sub(1, Ordering::SeqCst);
                let _ = request.respond(text(
                    429,
                    "hay demasiados deploys en curso; reintenta con un token nuevo\n",
                ));
                return;
            }
            let actor = claims.actor_label();
            eprintln!("deploy serve: {} por {actor} desde {from}", job.what);
            let body = match spawn(&job, &actor) {
                Ok(body) => body,
                Err(e) => {
                    running.fetch_sub(1, Ordering::SeqCst);
                    let _ = request.respond(text(500, &format!("no se pudo iniciar: {e}\n")));
                    return;
                }
            };
            let response = Response::new(
                StatusCode(200),
                vec![
                    Header::from_bytes("Content-Type", "text/plain; charset=utf-8").unwrap(),
                    Header::from_bytes("Cache-Control", "no-store").unwrap(),
                ],
                body.reader,
                None,
                None,
            );
            let _ = request.respond(response);
            // El deploy sigue aunque el cliente se haya ido: se espera su fin.
            let code = body.exit.recv().unwrap_or(-1);
            running.fetch_sub(1, Ordering::SeqCst);
            eprintln!(
                "deploy serve: fin de {} por {actor}: código {code}",
                job.what
            );
        }
    }
}

fn accept(
    request: &mut Request,
    verifier: &Verifier,
    exe: &Path,
    db: &Path,
) -> std::result::Result<(GithubClaims, Job), Rejection> {
    let token = header(request, "Authorization")
        .and_then(|h| h.strip_prefix("Bearer ").map(str::to_string))
        .ok_or_else(|| reject(401, "falta el token OIDC (Authorization: Bearer)"))?;
    let mut raw = Vec::new();
    request
        .as_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut raw)
        .map_err(|_| reject(400, "no se pudo leer la petición"))?;
    if raw.len() as u64 > MAX_BODY {
        return Err(reject(413, "petición demasiado grande"));
    }
    let body: DeployRequest =
        serde_json::from_slice(&raw).map_err(|e| reject(400, format!("JSON no válido: {e}")))?;

    let now = chrono::Utc::now().timestamp();
    let claims = verifier
        .verify(token.trim(), now)
        .map_err(|e| reject(401, e.to_string()))?;
    let requested = requested(&body).map_err(|e| reject(400, e.to_string()))?;

    let store = Store::open(db).map_err(|e| reject(500, format!("base de hostingctl: {e}")))?;
    let grants = store
        .list_oidc_grants()
        .map_err(|e| reject(500, format!("base de hostingctl: {e}")))?;
    let grant =
        oidc::authorize(&claims, &grants, &requested).map_err(|e| reject(403, e.to_string()))?;
    let job =
        build_job(exe, &grant.target, &body, &claims).map_err(|e| reject(400, e.to_string()))?;
    // Al final: un token rechazado por otra causa se puede corregir y reintentar.
    match store.claim_oidc_jti(&claims.jti, claims.exp, now) {
        Ok(true) => Ok((claims, job)),
        Ok(false) => Err(reject(409, "este token ya se usó; pide uno nuevo")),
        Err(e) => Err(reject(500, format!("base de hostingctl: {e}"))),
    }
}

fn requested(body: &DeployRequest) -> Result<Requested> {
    match (&body.client, &body.app, &body.hook) {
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
    body: &DeployRequest,
    claims: &GithubClaims,
) -> Result<Job> {
    let registry = match (&body.registry_user, &body.registry_token) {
        (_, Some(token)) if !token.is_empty() => {
            let user = body
                .registry_user
                .clone()
                .unwrap_or_else(|| claims.actor.clone());
            if !is_github_login(&user) {
                bail!("registry_user no válido");
            }
            Some((user, token.clone()))
        }
        (Some(_), _) => bail!("registry_user requiere registry_token"),
        _ => None,
    };
    match target {
        OidcTarget::App { label, .. } => {
            let image = body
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
            if body.skip_tasks {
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
            if body.image.is_some() || body.skip_tasks {
                bail!("un script no recibe imagen ni skip_tasks");
            }
            if !is_github_login(&claims.actor) {
                bail!("actor de GitHub no válido");
            }
            // El commit y el actor salen del token firmado, no de la petición.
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
    reader: ChannelReader,
    exit: mpsc::Receiver<i32>,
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
    let child = Arc::new(Mutex::new(child));
    let (chunks_tx, chunks_rx) = mpsc::channel::<Vec<u8>>();
    let (exit_tx, exit_rx) = mpsc::channel::<i32>();

    let watched = Arc::clone(&child);
    let started = Instant::now();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog_done = Arc::clone(&done);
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

    thread::spawn(move || {
        let mut out = out_reader;
        let mut buf = [0u8; 8192];
        loop {
            match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                // Si el cliente se fue, el envío falla y se sigue leyendo igual
                // para que el deploy no se bloquee escribiendo.
                Ok(n) => {
                    let _ = chunks_tx.send(buf[..n].to_vec());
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
        let _ = chunks_tx.send(format!("\n{EXIT_MARKER} {code}\n").into_bytes());
        let _ = exit_tx.send(code);
    });

    Ok(Running {
        reader: ChannelReader {
            rx: chunks_rx,
            pending: Vec::new(),
        },
        exit: exit_rx,
    })
}

/// Entrega a tiny_http la salida del deploy a medida que llega.
struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pending.is_empty() {
            match self.rx.recv() {
                Ok(chunk) => self.pending = chunk,
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
}

fn header(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string())
}

fn text(status: u16, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body)
        .with_status_code(status)
        .with_header(Header::from_bytes("Content-Type", "text/plain; charset=utf-8").unwrap())
}

/// Si el proceso es un deploy pedido por `deploy serve`, quién lo pidió.
pub fn actor_from_env() -> Option<String> {
    std::env::var(ACTOR_ENV)
        .ok()
        .filter(|a| a.starts_with("oidc:") && a.len() <= 200)
}

/// Unidad de systemd del servicio.
pub fn unit(exe: &Path) -> String {
    format!(
        r#"[Unit]
Description=Nubit Hosting Panel — deploys desde GitHub Actions (OIDC)
Documentation=https://github.com/nubitio/nubit-hosting-panel
After=docker.service network-online.target
Wants=docker.service network-online.target

[Service]
ExecStart={} deploy serve
Restart=always
RestartSec=5
StandardOutput=journal
StandardError=journal
SyslogIdentifier=hostingctl-deploy

[Install]
WantedBy=multi-user.target
"#,
        exe.display()
    )
}

pub const UNIT_PATH: &str = "/etc/systemd/system/hostingctl-deploy.service";

#[cfg(test)]
mod tests {
    use super::*;

    fn claims() -> GithubClaims {
        serde_json::from_value(serde_json::json!({
            "jti": "j", "exp": 0, "iat": 0,
            "repository": "nubitio/web", "repository_id": "1", "ref": "refs/heads/main",
            "sha": "0123456789abcdef0123456789abcdef01234567", "environment": "production",
            "job_workflow_ref": oidc::DEFAULT_WORKFLOW, "event_name": "push", "actor": "johan",
            "run_id": "9", "runner_environment": "github-hosted"
        }))
        .unwrap()
    }

    fn body(json: serde_json::Value) -> DeployRequest {
        serde_json::from_value(json).unwrap()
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
            &body(serde_json::json!({
                "client": "nubit", "app": "web", "image": "ghcr.io/nubitio/web:v1.2.3",
                "registry_token": "tok"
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
            &body(serde_json::json!({"hook": "dimexa", "registry_token": "tok"})),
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
                &body(serde_json::json!({"hook": "dimexa", "image": "x"})),
                &claims()
            )
            .is_err()
        );
    }

    #[test]
    fn requests_name_an_app_or_a_hook_with_valid_slugs() {
        assert!(requested(&body(serde_json::json!({"client": "nubit", "app": "web"}))).is_ok());
        assert!(requested(&body(serde_json::json!({"hook": "dimexa"}))).is_ok());
        assert!(
            requested(&body(
                serde_json::json!({"client": "nubit", "app": "w", "hook": "d"})
            ))
            .is_err()
        );
        assert!(requested(&body(serde_json::json!({"client": "../x", "app": "web"}))).is_err());
        assert!(serde_json::from_value::<DeployRequest>(serde_json::json!({"cmd": "rm"})).is_err());
    }

    #[test]
    fn the_child_output_ends_with_its_exit_code() {
        let job = Job {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "read t; echo got:$t; echo err >&2; exit 3".into(),
            ],
            stdin: Some("secret\n".into()),
            what: "test".into(),
        };
        let mut running = spawn(&job, "oidc:test").unwrap();
        let mut out = String::new();
        running.reader.read_to_string(&mut out).unwrap();
        assert!(out.contains("got:secret"), "{out}");
        assert!(out.contains("err"), "{out}");
        assert!(out.trim_end().ends_with("hostingctl-exit: 3"), "{out}");
        assert_eq!(running.exit.recv().unwrap(), 3);
    }
}
