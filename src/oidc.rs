//! Deploys desde GitHub Actions sin llaves guardadas en GitHub.
//!
//! Cada job de GitHub Actions puede pedir un token OIDC: un JWT que GitHub firma
//! y que dice qué repo, rama, entorno y workflow lo pidió. El agente recibe ese
//! token de nubit-control dentro de un comando `app.deploy` ([`crate::ci_deploy`]),
//! verifica la firma con las llaves públicas de GitHub, el audience, que no haya
//! caducado ni se haya usado antes, y que exista un permiso (`deploy oidc-add`)
//! para ese repo, rama, entorno y workflow sobre la app pedida. No hay ningún
//! secreto que robar en GitHub, y Control no puede inventar un deploy.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use color_eyre::eyre::{Result, bail, eyre};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, jwk::JwkSet};
use serde::{Deserialize, Serialize};

use crate::store::{OidcGrant, OidcTarget};

pub const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";
const GITHUB_JWKS: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";
/// Workflow compartido de la organización que hace los deploys.
pub const DEFAULT_WORKFLOW: &str =
    "nubitio/.github/.github/workflows/reusable-deploy-hostingctl-oidc.yml@refs/heads/main";
/// Audience que pide el workflow: la URL de deploys de nubit-control.
pub const DEFAULT_AUDIENCE: &str = "https://deploy.nubit.io";
/// Las llaves de GitHub se vuelven a pedir cada hora, o antes si llega un
/// token firmado con una llave desconocida (como mucho una vez por minuto).
const JWKS_TTL: Duration = Duration::from_secs(3600);
const JWKS_MIN_REFRESH: Duration = Duration::from_secs(60);
/// Antigüedad máxima del token, aunque GitHub le dé más vida.
const MAX_TOKEN_AGE_SECS: i64 = 10 * 60;
const LEEWAY_SECS: u64 = 60;

/// `[deploy_oidc]` en config.toml; sin la sección vale [`DEFAULT_AUDIENCE`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcConfig {
    /// Audience que el workflow pide a GitHub (la URL de deploys de Control).
    pub audience: String,
}

impl OidcConfig {
    pub fn audience(cfg: Option<&Self>) -> &str {
        cfg.map_or(DEFAULT_AUDIENCE, |c| c.audience.as_str())
    }
}

/// Claims del token de GitHub que usa hostingctl. GitHub manda los ids como texto.
#[derive(Debug, Clone, Deserialize)]
pub struct GithubClaims {
    pub jti: String,
    pub exp: i64,
    pub iat: i64,
    pub repository: String,
    pub repository_id: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub sha: String,
    #[serde(default)]
    pub environment: Option<String>,
    pub job_workflow_ref: String,
    pub event_name: String,
    pub actor: String,
    pub run_id: String,
    #[serde(default)]
    pub run_attempt: Option<String>,
    #[serde(default)]
    pub runner_environment: Option<String>,
}

impl GithubClaims {
    /// Quién desplegó, para el historial: repo, commit, ejecución y usuario.
    pub fn actor_label(&self) -> String {
        format!(
            "oidc:{}@{} run {}/{} by {}",
            self.repository,
            &self.sha[..self.sha.len().min(7)],
            self.run_id,
            self.run_attempt.as_deref().unwrap_or("1"),
            self.actor
        )
    }
}

/// Lo que pide el workflow: desplegar una app o correr un script del servidor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requested {
    App { client: String, app: String },
    Hook { name: String },
}

/// Busca el permiso que deja a este token hacer lo pedido. Los errores dicen
/// qué no coincidió, para que el dueño del repo pueda corregirlo desde el log
/// del job, sin revelar los permisos de otros repos.
pub fn authorize<'a>(
    claims: &GithubClaims,
    grants: &'a [OidcGrant],
    requested: &Requested,
) -> Result<&'a OidcGrant> {
    if claims.runner_environment.as_deref() != Some("github-hosted") {
        bail!("solo se aceptan runners alojados por GitHub");
    }
    if matches!(
        claims.event_name.as_str(),
        "pull_request" | "pull_request_target"
    ) {
        bail!("un pull request no puede desplegar");
    }
    let mut for_target = grants.iter().filter(|g| match (&g.target, requested) {
        (OidcTarget::App { label, .. }, Requested::App { client, app }) => {
            *label == format!("{client}/{app}")
        }
        (OidcTarget::Hook(_), Requested::Hook { name }) => g.name == *name,
        _ => false,
    });
    let what = match requested {
        Requested::App { client, app } => format!("{client}/{app}"),
        Requested::Hook { name } => format!("el script {name}"),
    };
    let mut reasons = Vec::new();
    for grant in for_target.by_ref() {
        if grant.repository != claims.repository || grant.repository_id != claims.repository_id {
            continue;
        }
        if grant.git_ref != claims.git_ref {
            reasons.push(format!("la rama debe ser {}", grant.git_ref));
            continue;
        }
        if let Some(env) = &grant.environment
            && claims.environment.as_deref() != Some(env.as_str())
        {
            reasons.push(format!("el job debe correr en el entorno {env}"));
            continue;
        }
        if grant.workflow != claims.job_workflow_ref {
            reasons.push(format!("el workflow debe ser {}", grant.workflow));
            continue;
        }
        return Ok(grant);
    }
    if reasons.is_empty() {
        bail!(
            "{} no tiene permiso para desplegar {what}",
            claims.repository
        );
    }
    bail!(
        "{} no puede desplegar {what}: {}",
        claims.repository,
        reasons.join("; ")
    )
}

/// Verifica la firma y las fechas del token contra las llaves de GitHub.
pub struct Verifier {
    audience: String,
    jwks_url: String,
    cache: Mutex<Option<(JwkSet, Instant)>>,
}

impl Verifier {
    pub fn new(audience: &str) -> Self {
        Self::with_jwks_url(audience, GITHUB_JWKS)
    }

    fn with_jwks_url(audience: &str, jwks_url: &str) -> Self {
        Self {
            audience: audience.to_string(),
            jwks_url: jwks_url.to_string(),
            cache: Mutex::new(None),
        }
    }

    pub fn verify(&self, token: &str, now: i64) -> Result<GithubClaims> {
        let header = jsonwebtoken::decode_header(token).map_err(|_| eyre!("token mal formado"))?;
        if header.alg != Algorithm::RS256 {
            bail!("algoritmo del token no aceptado");
        }
        let kid = header
            .kid
            .ok_or_else(|| eyre!("el token no dice con qué llave se firmó"))?;
        let key = self.key(&kid)?;
        verify_with_key(token, &key, &self.audience, now)
    }

    fn key(&self, kid: &str) -> Result<DecodingKey> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| eyre!("caché de llaves dañada"))?;
        let stale = cache
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() >= JWKS_TTL);
        let known = cache
            .as_ref()
            .is_some_and(|(set, _)| set.find(kid).is_some());
        let may_refresh = cache
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() >= JWKS_MIN_REFRESH);
        if (stale || !known) && may_refresh {
            let set: JwkSet = ureq::get(&self.jwks_url)
                .call()
                .map_err(|e| eyre!("no se pudieron leer las llaves de GitHub: {e}"))?
                .body_mut()
                .read_json()
                .map_err(|e| eyre!("llaves de GitHub ilegibles: {e}"))?;
            *cache = Some((set, Instant::now()));
        }
        let jwk = cache
            .as_ref()
            .and_then(|(set, _)| set.find(kid))
            .ok_or_else(|| eyre!("el token se firmó con una llave que GitHub no publica"))?;
        DecodingKey::from_jwk(jwk).map_err(|e| eyre!("llave de GitHub no válida: {e}"))
    }
}

fn verify_with_key(
    token: &str,
    key: &DecodingKey,
    audience: &str,
    now: i64,
) -> Result<GithubClaims> {
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[GITHUB_ISSUER]);
    validation.set_audience(&[audience]);
    validation.set_required_spec_claims(&["exp", "iat", "nbf", "iss", "aud"]);
    validation.validate_nbf = true;
    validation.leeway = LEEWAY_SECS;
    let data = jsonwebtoken::decode::<GithubClaims>(token, key, &validation)
        .map_err(|e| eyre!("token rechazado: {e}"))?;
    let claims = data.claims;
    if claims.iat > now + LEEWAY_SECS as i64 || now - claims.iat > MAX_TOKEN_AGE_SECS {
        bail!("token demasiado viejo; pide uno nuevo en el mismo paso del deploy");
    }
    if claims.jti.is_empty() || claims.jti.len() > 128 {
        bail!("token sin identificador válido");
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use std::sync::OnceLock;

    use aws_lc_rs::{
        rand::SystemRandom,
        rsa::KeySize,
        signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair},
    };
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::json;

    use super::*;

    const AUD: &str = "https://deploy.ops.example";

    /// Llave RSA generada al correr las pruebas: no hay llaves privadas en el repo.
    fn keypair() -> &'static RsaKeyPair {
        static KEY: OnceLock<RsaKeyPair> = OnceLock::new();
        KEY.get_or_init(|| RsaKeyPair::generate(KeySize::Rsa2048).unwrap())
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    fn claims(now: i64) -> serde_json::Value {
        json!({
            "iss": GITHUB_ISSUER,
            "aud": AUD,
            "iat": now - 5,
            "nbf": now - 5,
            "exp": now + 300,
            "jti": "c1a6bfb1-2f4e-4e0b-9d3c-1",
            "repository": "nubitio/vinka",
            "repository_id": "123",
            "ref": "refs/heads/main",
            "sha": "0123456789abcdef0123456789abcdef01234567",
            "environment": "production",
            "job_workflow_ref": DEFAULT_WORKFLOW,
            "event_name": "push",
            "actor": "johan",
            "run_id": "42",
            "run_attempt": "1",
            "runner_environment": "github-hosted",
        })
    }

    fn base64_url(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// JWT RS256 firmado con la llave de prueba, como los de GitHub.
    fn sign(body: &serde_json::Value) -> String {
        let header = base64_url(br#"{"alg":"RS256","typ":"JWT","kid":"k1"}"#);
        let payload = base64_url(&serde_json::to_vec(body).unwrap());
        let input = format!("{header}.{payload}");
        let key = keypair();
        let mut sig = vec![0; key.public_modulus_len()];
        key.sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            input.as_bytes(),
            &mut sig,
        )
        .unwrap();
        format!("{input}.{}", base64_url(&sig))
    }

    fn public() -> DecodingKey {
        DecodingKey::from_rsa_der(keypair().public_key().as_ref())
    }

    fn grant() -> OidcGrant {
        OidcGrant {
            name: "vinka".into(),
            repository: "nubitio/vinka".into(),
            repository_id: "123".into(),
            git_ref: "refs/heads/main".into(),
            environment: Some("production".into()),
            workflow: DEFAULT_WORKFLOW.into(),
            target: OidcTarget::App {
                app_id: "app-1".into(),
                label: "nubit/vinka".into(),
            },
        }
    }

    fn app(client: &str, app: &str) -> Requested {
        Requested::App {
            client: client.into(),
            app: app.into(),
        }
    }

    fn parsed(body: serde_json::Value) -> GithubClaims {
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn a_valid_token_passes() {
        let n = now();
        let c = verify_with_key(&sign(&claims(n)), &public(), AUD, n).unwrap();
        assert_eq!(c.repository, "nubitio/vinka");
        assert_eq!(
            c.actor_label(),
            "oidc:nubitio/vinka@0123456 run 42/1 by johan"
        );
    }

    #[test]
    fn tokens_for_another_server_expired_or_forged_fail() {
        let n = now();
        let mut other = claims(n);
        other["aud"] = json!("https://deploy.inbox.example");
        assert!(verify_with_key(&sign(&other), &public(), AUD, n).is_err());

        let mut expired = claims(n);
        expired["exp"] = json!(n - 120);
        assert!(verify_with_key(&sign(&expired), &public(), AUD, n).is_err());

        let mut issuer = claims(n);
        issuer["iss"] = json!("https://evil.example");
        assert!(verify_with_key(&sign(&issuer), &public(), AUD, n).is_err());

        let mut old = claims(n);
        old["iat"] = json!(n - 3600);
        old["nbf"] = json!(n - 3600);
        assert!(verify_with_key(&sign(&old), &public(), AUD, n).is_err());

        // Firma alterada: se cambia el cuerpo y se conserva la firma.
        let token = sign(&claims(n));
        let mut parts: Vec<&str> = token.split('.').collect();
        let mut forged_body = claims(n);
        forged_body["repository"] = json!("nubitio/otro");
        let encoded = base64_url(&serde_json::to_vec(&forged_body).unwrap());
        parts[1] = &encoded;
        assert!(verify_with_key(&parts.join("."), &public(), AUD, n).is_err());
    }

    #[test]
    fn unsigned_and_hmac_tokens_are_refused_before_looking_up_keys() {
        let v = Verifier::with_jwks_url(AUD, "http://127.0.0.1:9/jwks");
        let n = now();
        let none_alg = format!(
            "{}.{}.",
            base64_url(br#"{"alg":"none","typ":"JWT"}"#),
            base64_url(&serde_json::to_vec(&claims(n)).unwrap())
        );
        assert!(v.verify(&none_alg, n).is_err());
        let hmac = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims(n),
            &EncodingKey::from_secret(b"not-a-github-key").unwrap(),
        )
        .unwrap();
        let err = v.verify(&hmac, n).unwrap_err().to_string();
        assert!(err.contains("algoritmo"), "{err}");
    }

    #[test]
    fn the_grant_must_match_repo_id_branch_environment_and_workflow() {
        let grants = vec![grant()];
        let ok = parsed(claims(now()));
        assert_eq!(
            authorize(&ok, &grants, &app("nubit", "vinka"))
                .unwrap()
                .name,
            "vinka"
        );

        // Otra app: aunque el repo tenga permiso para vinka.
        let err = authorize(&ok, &grants, &app("nubit", "lency"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no tiene permiso"), "{err}");

        let mut renamed = claims(now());
        renamed["repository_id"] = json!("999");
        assert!(authorize(&parsed(renamed), &grants, &app("nubit", "vinka")).is_err());

        let mut branch = claims(now());
        branch["ref"] = json!("refs/heads/feature");
        let err = authorize(&parsed(branch), &grants, &app("nubit", "vinka"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("la rama debe ser refs/heads/main"), "{err}");

        let mut env = claims(now());
        env.as_object_mut().unwrap().remove("environment");
        assert!(authorize(&parsed(env), &grants, &app("nubit", "vinka")).is_err());

        let mut workflow = claims(now());
        workflow["job_workflow_ref"] =
            json!("nubitio/vinka/.github/workflows/x.yml@refs/heads/main");
        assert!(authorize(&parsed(workflow), &grants, &app("nubit", "vinka")).is_err());
    }

    #[test]
    fn pull_requests_and_self_hosted_runners_never_deploy() {
        let grants = vec![grant()];
        let mut pr = claims(now());
        pr["event_name"] = json!("pull_request_target");
        assert!(authorize(&parsed(pr), &grants, &app("nubit", "vinka")).is_err());

        let mut runner = claims(now());
        runner["runner_environment"] = json!("self-hosted");
        assert!(authorize(&parsed(runner), &grants, &app("nubit", "vinka")).is_err());
    }

    #[test]
    fn hooks_are_matched_by_grant_name() {
        let mut hook = grant();
        hook.name = "dimexa".into();
        hook.target = OidcTarget::Hook(PathBuf::from("/usr/local/bin/dimexa-deploy"));
        let grants = vec![grant(), hook];
        let c = parsed(claims(now()));
        let g = authorize(
            &c,
            &grants,
            &Requested::Hook {
                name: "dimexa".into(),
            },
        )
        .unwrap();
        assert_eq!(g.name, "dimexa");
        // El nombre de un permiso de app no sirve como script.
        assert!(
            authorize(
                &c,
                &grants,
                &Requested::Hook {
                    name: "vinka".into()
                }
            )
            .is_err()
        );
    }
}
