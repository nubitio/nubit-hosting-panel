use std::{fs, process::Command};

use color_eyre::eyre::{Context, Result, eyre};

use crate::{
    config::Config,
    store::{App, DomainAlias},
};

pub fn render_block(apps: &[App], aliases: &[DomainAlias]) -> String {
    let mut out = String::new();
    out.push_str("# This file is managed by hostingctl. Do not edit manually.\n\n");
    out.push_str(RESILIENCE_SNIPPET);
    out.push_str(ACCESS_LOG_SNIPPET);
    for app in apps {
        if let Some(snippet) = upstream_snippet_name(app) {
            // Ruta dentro de un sitio escrito a mano (p. ej. nubit.io/vinka): solo se
            // genera el proxy; el Caddyfile lo usa con `import <snippet>`.
            out.push_str(&format!(
                "# client: {client} app: {slug} route: {domain}\n# Úsalo en el Caddyfile con: import {snippet}\n({snippet}) {{\n{proxy}\n}}\n\n",
                client = app.client_slug,
                slug = app.slug,
                domain = app.domain,
                proxy = render_proxy(&app.upstream),
            ));
            continue;
        }
        let (redirect_aliases, proxy_aliases): (Vec<&DomainAlias>, Vec<&DomainAlias>) = aliases
            .iter()
            .filter(|a| a.app_id == app.id)
            .partition(|a| is_www_alias_for(&a.domain, &app.domain));

        for alias in redirect_aliases {
            out.push_str(&format!(
                "# client: {client} app: {slug} canonical redirect\n{alias} {{\n  import {ACCESS_LOG_SNIPPET_NAME}\n  redir https://{canonical}{{uri}} permanent\n}}\n\n",
                client = app.client_slug,
                slug = app.slug,
                alias = alias.domain,
                canonical = app.domain,
            ));
        }

        let extra: Vec<&str> = proxy_aliases.iter().map(|a| a.domain.as_str()).collect();
        let domains = if extra.is_empty() {
            app.domain.clone()
        } else {
            format!("{} {}", app.domain, extra.join(" "))
        };
        let hardening = render_wordpress_hardening(&app.upstream);
        let proxy = render_proxy(&app.upstream);
        out.push_str(&format!(
            "# client: {client} app: {slug}\n{domains} {{\n  encode zstd gzip\n  import {ACCESS_LOG_SNIPPET_NAME}\n  import {RESILIENCE_SNIPPET_NAME}\n{hardening}{proxy}\n}}\n\n",
            client = app.client_slug,
            slug = app.slug,
            domains = domains,
            hardening = hardening,
        ));
    }
    out
}

/// Apps con una ruta en `domain` (p. ej. `nubit.io/vinka`) no tienen bloque de sitio
/// propio: comparten el de su dominio, que se mantiene a mano en el Caddyfile.
pub fn upstream_snippet_name(app: &App) -> Option<String> {
    // `http://host` es una dirección de sitio de Caddy, no una ruta.
    let address = app
        .domain
        .strip_prefix("http://")
        .or_else(|| app.domain.strip_prefix("https://"))
        .unwrap_or(&app.domain);
    address
        .contains('/')
        .then(|| format!("hostingctl_upstream_{}_{}", app.client_slug, app.slug))
}

fn is_www_alias_for(alias: &str, canonical: &str) -> bool {
    alias
        .strip_prefix("www.")
        .map(|without_www| without_www.eq_ignore_ascii_case(canonical))
        .unwrap_or(false)
}

/// Layer 1: while a container restarts nothing listens on the upstream and the
/// dial fails. Caddy keeps retrying for a while instead of answering 502 right
/// away, so a short restart only looks like a slow response. Only failed dials
/// are retried: a request is never sent twice to a live upstream.
const LB_TRY_DURATION: &str = "15s";
const LB_TRY_INTERVAL: &str = "250ms";

const RESILIENCE_SNIPPET_NAME: &str = "hostingctl_resilience";

/// Layer 2: once the retries run out, answer with a "being updated" page
/// instead of Caddy's empty 502. The status stays 502/503/504 so monitors and
/// search engines still see the outage; JSON clients get a JSON body.
/// `Retry-After` and the page's own reload use the same 15 seconds.
///
/// Bodies are backtick-quoted Caddyfile tokens. They must not contain `{$`
/// (parse-time env substitution) and the HTML has no `{`, so placeholders
/// cannot be confused with markup. The JSON body's braces are an unknown
/// placeholder, which Caddy leaves untouched.
const RESILIENCE_SNIPPET: &str = concat!(
    "(hostingctl_resilience) {\n",
    "  handle_errors {\n",
    "    @hostingctl_down expression `{err.status_code} in [502, 503, 504]`\n",
    "    handle @hostingctl_down {\n",
    "      header Cache-Control \"no-store\"\n",
    "      header Retry-After \"15\"\n",
    "      @hostingctl_json header Accept *application/json*\n",
    "      handle @hostingctl_json {\n",
    "        header Content-Type \"application/json\"\n",
    "        respond `{\"error\":\"service_unavailable\",\"message\":\"El servicio se est\\u00e1 actualizando\",\"retry_after\":15}` {err.status_code}\n",
    "      }\n",
    "      handle {\n",
    "        header Content-Type \"text/html; charset=utf-8\"\n",
    "        respond `<!DOCTYPE html>\n",
    "<html lang=\"es\">\n",
    "<head>\n",
    "<meta charset=\"utf-8\">\n",
    "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n",
    "<meta http-equiv=\"refresh\" content=\"15\">\n",
    "<meta name=\"robots\" content=\"noindex\">\n",
    "<title>Actualizando el sitio</title>\n",
    "</head>\n",
    "<body style=\"margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#f6f7f9;color:#1f2933;font-family:system-ui,-apple-system,'Segoe UI',Roboto,sans-serif\">\n",
    "<main style=\"max-width:28rem;padding:2rem;text-align:center\">\n",
    "<svg width=\"40\" height=\"40\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"#3b82f6\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"M21 12a9 9 0 0 0-9-9 9.75 9.75 0 0 0-6.74 2.74L3 8\"/><path d=\"M3 3v5h5\"/><path d=\"M3 12a9 9 0 0 0 9 9 9.75 9.75 0 0 0 6.74-2.74L21 16\"/><path d=\"M16 16h5v5\"/></svg>\n",
    "<h1 style=\"font-size:1.35rem;margin:1rem 0 .5rem\">Estamos actualizando el sitio</h1>\n",
    "<p style=\"margin:0;line-height:1.5;color:#52606d\">Vuelve en unos segundos. Esta p&aacute;gina se recargar&aacute; sola.</p>\n",
    "</main>\n",
    "</body>\n",
    "</html>` {err.status_code}\n",
    "      }\n",
    "    }\n",
    "  }\n",
    "}\n\n",
);

const ACCESS_LOG_SNIPPET_NAME: &str = "hostingctl_access_log";

/// Access log for every site, so an incident can be traced back through the proxy (SGSI: NC-011 found no proxy log).
/// Caddy only logs the sites that carry a `log` directive, so every generated site imports this snippet and the
/// hand-written sites of the Caddyfile can import it too. All sites share one JSON file in Caddy's data volume,
/// rolled at 100 MiB (gzipped when rolled) and kept 90 days (client IPs are personal data: the retention is the
/// SGSI's, not "forever"). `roll_keep` is only a ceiling so that the 90 days, not the file count, decide: on ops the
/// sites write about 200 MiB a day, two rolls, so 90 days are some 180 files of ~10 MiB each.
/// Caddy leaves the Authorization and Cookie headers out of access logs by default.
const ACCESS_LOG_SNIPPET: &str = concat!(
    "(hostingctl_access_log) {\n",
    "  log {\n",
    "    output file /data/logs/access.log {\n",
    "      roll_size 100MiB\n",
    "      roll_keep 250\n",
    "      roll_keep_for 2160h\n",
    "    }\n",
    "    format json\n",
    "  }\n",
    "}\n\n",
);

fn render_proxy(upstream: &str) -> String {
    let host_header = if upstream.starts_with("https://") {
        "    header_up Host {upstream_hostport}\n"
    } else {
        ""
    };
    format!(
        "  reverse_proxy {upstream} {{\n{host_header}    lb_try_duration {LB_TRY_DURATION}\n    lb_try_interval {LB_TRY_INTERVAL}\n  }}"
    )
}

fn render_wordpress_hardening(upstream: &str) -> String {
    if !is_wordpress_upstream(upstream) {
        return String::new();
    }

    "  header {\n    X-Content-Type-Options nosniff\n    X-Frame-Options SAMEORIGIN\n    Referrer-Policy strict-origin-when-cross-origin\n  }\n  @wp_sensitive_path {\n    path /.env* /env.* /.git* /wp-config* /readme.html /license.txt /xmlrpc.php\n  }\n  respond @wp_sensitive_path 403\n  @wp_sensitive_ext {\n    path_regexp (?i).*([.](sql|sql[.]gz|tar|tar[.]gz|tgz|zip|bak|bkp|backup|old|orig|save|sav|swp)|~)$\n  }\n  respond @wp_sensitive_ext 403\n  @wp_uploads_php {\n    path /wp-content/uploads/*.php /wp-content/uploads/*/*.php /wp-content/uploads/*/*/*.php /wp-content/uploads/*/*/*/*.php\n  }\n  respond @wp_uploads_php 403\n"
        .to_string()
}

fn is_wordpress_upstream(upstream: &str) -> bool {
    upstream.contains("_wordpress") || upstream.contains("wordpress")
}

pub fn bootstrap(cfg: &Config) -> Result<bool> {
    let path = &cfg.caddyfile_path;
    let import_line = format!("import {}", import_target(cfg));
    let existing = fs::read_to_string(path).unwrap_or_default();

    if existing.lines().any(|line| line.trim() == import_line) {
        return Ok(false);
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        backup(path)?;
    }

    // Al inicio: un sitio escrito a mano solo puede importar un snippet de
    // hostingctl (`hostingctl_upstream_*`) si ya está definido arriba.
    let mut next = format!("{import_line}\n");
    if !existing.trim().is_empty() {
        next.push('\n');
        next.push_str(existing.trim_end());
        next.push('\n');
    }
    fs::write(path, next).wrap_err_with(|| format!("escribiendo {}", path.display()))?;
    Ok(true)
}

pub fn apply(cfg: &Config, apps: &[App], aliases: &[DomainAlias], reload: bool) -> Result<()> {
    let path = &cfg.caddy_managed_path;
    let previous = fs::read_to_string(path).ok();
    let next = render_block(apps, aliases);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Sin cambios no hace falta otra copia idéntica.
    if path.exists() && previous.as_deref() != Some(next.as_str()) {
        backup(path)?;
    }

    fs::write(path, next).wrap_err_with(|| format!("escribiendo {}", path.display()))?;

    if let Err(err) = validate(cfg) {
        match previous {
            Some(previous) => fs::write(path, previous)?,
            None => {
                let _ = fs::remove_file(path);
            }
        }
        return Err(err.wrap_err("Caddy validate falló; se restauró la config anterior"));
    }

    if reload {
        run_command(
            cfg.caddy_reload_command.as_deref(),
            "caddy_reload_command no está configurado",
            "falló reload de Caddy",
        )?;
    }

    Ok(())
}

fn validate(cfg: &Config) -> Result<()> {
    run_command(
        cfg.caddy_validate_command.as_deref(),
        "caddy_validate_command no está configurado",
        "falló validate de Caddy",
    )
}

fn run_command(command: Option<&str>, missing: &str, failed: &str) -> Result<()> {
    let command = command.ok_or_else(|| eyre!(missing.to_string()))?;
    let status = Command::new("sh").arg("-lc").arg(command).status()?;
    if !status.success() {
        return Err(eyre!("{failed}: {command}"));
    }
    Ok(())
}

/// Copias que se conservan de cada archivo de Caddy que escribe hostingctl.
const KEEP_BACKUPS: usize = 20;

fn backup(path: &std::path::Path) -> Result<()> {
    let backup = path.with_extension(format!(
        "backup-{}",
        chrono::Utc::now().format("%Y%m%d%H%M%S")
    ));
    fs::copy(path, &backup).wrap_err_with(|| format!("creando backup {}", backup.display()))?;
    if let Err(err) = prune_backups(path, KEEP_BACKUPS) {
        eprintln!("aviso: no se pudieron limpiar backups de Caddy: {err:#}");
    }
    Ok(())
}

/// Borra las copias `<archivo>.backup-AAAAMMDDhhmmss` más viejas que las `keep`
/// últimas. Solo toca ese formato exacto: las copias hechas a mano se quedan.
fn prune_backups(path: &std::path::Path, keep: usize) -> Result<Vec<std::path::PathBuf>> {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) else {
        return Ok(Vec::new());
    };
    let prefix = format!("{stem}.backup-");
    let mut backups: Vec<std::path::PathBuf> = fs::read_dir(dir)?
        .flatten()
        .map(|entry| entry.path())
        .filter(|candidate| {
            candidate
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(&prefix))
                .is_some_and(|stamp| stamp.len() == 14 && stamp.chars().all(|c| c.is_ascii_digit()))
        })
        .collect();
    // El sello AAAAMMDDhhmmss ordena igual como texto que como fecha.
    backups.sort();
    let excess = backups.len().saturating_sub(keep.max(1));
    let removed: Vec<_> = backups.into_iter().take(excess).collect();
    for old in &removed {
        fs::remove_file(old).wrap_err_with(|| format!("borrando {}", old.display()))?;
    }
    Ok(removed)
}

fn import_target(cfg: &Config) -> String {
    cfg.caddy_managed_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("hostingctl.caddy")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{App, DomainAlias};
    use chrono::Utc;

    #[test]
    fn prune_keeps_the_newest_own_backups_and_ignores_others() {
        let dir = std::env::temp_dir().join(format!("hostingctl-caddy-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let managed = dir.join("hostingctl.caddy");
        fs::write(&managed, "x").unwrap();
        for stamp in [
            "20261201000000",
            "20261202000000",
            "20261203000000",
            "20261204000000",
        ] {
            fs::write(dir.join(format!("hostingctl.backup-{stamp}")), "x").unwrap();
        }
        let foreign = [
            "Caddyfile.backup-20261101000000",
            "hostingctl.backup-20261112T110922Z",
            "hostingctl.backup-manual",
        ];
        for name in foreign {
            fs::write(dir.join(name), "x").unwrap();
        }

        let removed = prune_backups(&managed, 2).unwrap();
        let names: Vec<_> = removed
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "hostingctl.backup-20261201000000",
                "hostingctl.backup-20261202000000"
            ]
        );
        assert!(dir.join("hostingctl.backup-20261204000000").exists());
        assert!(managed.exists());
        for name in foreign {
            assert!(dir.join(name).exists(), "{name}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn render_block_contains_app_proxy() {
        let rendered = render_block(
            &[App {
                id: "app-1".into(),
                client_slug: "porteroseguro".into(),
                slug: "web".into(),
                domain: "porteroseguro.nubit.site".into(),
                upstream: "tomcat_porteroseguro:8080".into(),
                notes: None,
                created_at: Utc::now(),
            }],
            &[],
        );

        assert!(rendered.contains("# This file is managed by hostingctl"));
        assert!(rendered.contains("porteroseguro.nubit.site"));
        assert!(rendered.contains("reverse_proxy tomcat_porteroseguro:8080"));
    }

    #[test]
    fn render_block_sets_host_header_for_https_upstreams() {
        let rendered = render_block(
            &[App {
                id: "app-1".into(),
                client_slug: "external".into(),
                slug: "api".into(),
                domain: "api.nubit.site".into(),
                upstream: "https://api.example.com".into(),
                notes: None,
                created_at: Utc::now(),
            }],
            &[],
        );

        assert!(rendered.contains("reverse_proxy https://api.example.com {"));
        assert!(rendered.contains("header_up Host {upstream_hostport}"));
    }

    #[test]
    fn render_block_keeps_http_upstreams_simple() {
        let rendered = render_block(
            &[App {
                id: "app-1".into(),
                client_slug: "external".into(),
                slug: "api".into(),
                domain: "api.nubit.site".into(),
                upstream: "http://10.0.0.50:8080".into(),
                notes: None,
                created_at: Utc::now(),
            }],
            &[],
        );

        assert!(rendered.contains("reverse_proxy http://10.0.0.50:8080"));
        assert!(!rendered.contains("header_up Host"));
    }

    #[test]
    fn render_block_redirects_www_alias_to_canonical_domain() {
        let app = App {
            id: "app-1".into(),
            client_slug: "dimexa".into(),
            slug: "web".into(),
            domain: "dimexa.com.pe".into(),
            upstream: "dimexa_wordpress:80".into(),
            notes: None,
            created_at: Utc::now(),
        };
        let rendered = render_block(
            std::slice::from_ref(&app),
            &[DomainAlias {
                id: "alias-1".into(),
                app_id: app.id.clone(),
                domain: "www.dimexa.com.pe".into(),
                created_at: Utc::now(),
            }],
        );

        assert!(
            rendered.contains("www.dimexa.com.pe {\n  import hostingctl_access_log\n  redir https://dimexa.com.pe{uri} permanent")
        );
        assert!(rendered.contains("dimexa.com.pe {\n  encode zstd gzip"));
        assert!(rendered.contains("reverse_proxy dimexa_wordpress:80"));
    }

    #[test]
    fn render_block_retries_upstream_and_serves_update_page() {
        let rendered = render_block(
            &[App {
                id: "app-1".into(),
                client_slug: "porteroseguro".into(),
                slug: "web".into(),
                domain: "porteroseguro.nubit.site".into(),
                upstream: "tomcat_porteroseguro:8080".into(),
                notes: None,
                created_at: Utc::now(),
            }],
            &[],
        );

        assert_eq!(rendered.matches("(hostingctl_resilience) {").count(), 1);
        assert!(rendered.contains(
            "porteroseguro.nubit.site {\n  encode zstd gzip\n  import hostingctl_access_log\n  import hostingctl_resilience\n"
        ));
        assert!(rendered.contains("lb_try_duration 15s"));
        assert!(rendered.contains("{err.status_code} in [502, 503, 504]"));
        assert!(
            !rendered.contains("{$"),
            "env placeholders are expanded at parse time"
        );
    }

    #[test]
    fn render_block_logs_access_for_every_site_but_not_for_path_snippets() {
        let site = App {
            id: "app-1".into(),
            client_slug: "dimexa".into(),
            slug: "web".into(),
            domain: "dimexa.com.pe".into(),
            upstream: "dimexa_wordpress:80".into(),
            notes: None,
            created_at: Utc::now(),
        };
        let path_app = App {
            id: "app-2".into(),
            client_slug: "nubit".into(),
            slug: "vinka-landing".into(),
            domain: "nubit.io/vinka".into(),
            upstream: "nubit_vinka-landing_live:80".into(),
            notes: None,
            created_at: Utc::now(),
        };
        let rendered = render_block(
            &[site.clone(), path_app],
            &[DomainAlias {
                id: "alias-1".into(),
                app_id: site.id.clone(),
                domain: "www.dimexa.com.pe".into(),
                created_at: Utc::now(),
            }],
        );

        assert_eq!(rendered.matches("(hostingctl_access_log) {").count(), 1);
        assert!(rendered.contains("output file /data/logs/access.log {"));
        assert!(rendered.contains("roll_keep_for 2160h"));
        // the site and its www redirect; the path app's snippet goes inside a hand-written site, which logs itself
        assert_eq!(rendered.matches("import hostingctl_access_log").count(), 2);
    }

    #[test]
    fn render_block_does_not_import_resilience_into_redirects() {
        let app = App {
            id: "app-1".into(),
            client_slug: "dimexa".into(),
            slug: "web".into(),
            domain: "dimexa.com.pe".into(),
            upstream: "dimexa_wordpress:80".into(),
            notes: None,
            created_at: Utc::now(),
        };
        let rendered = render_block(
            std::slice::from_ref(&app),
            &[DomainAlias {
                id: "alias-1".into(),
                app_id: app.id.clone(),
                domain: "www.dimexa.com.pe".into(),
                created_at: Utc::now(),
            }],
        );

        assert_eq!(rendered.matches("import hostingctl_resilience").count(), 1);
    }

    #[test]
    fn render_block_turns_path_apps_into_importable_snippets() {
        let app = App {
            id: "app-1".into(),
            client_slug: "nubit".into(),
            slug: "vinka-landing".into(),
            domain: "nubit.io/vinka".into(),
            upstream: "nubit_vinka-landing_blue:80".into(),
            notes: None,
            created_at: Utc::now(),
        };
        let rendered = render_block(
            std::slice::from_ref(&app),
            &[DomainAlias {
                id: "alias-1".into(),
                app_id: app.id.clone(),
                domain: "www.nubit.io/vinka".into(),
                created_at: Utc::now(),
            }],
        );

        assert!(rendered.contains(
            "(hostingctl_upstream_nubit_vinka-landing) {\n  reverse_proxy nubit_vinka-landing_blue:80 {"
        ));
        assert!(rendered.contains("lb_try_duration 15s"));
        assert!(rendered.contains("route: nubit.io/vinka"));
        // Ni bloque de sitio ni redirecciones para la ruta.
        assert!(!rendered.contains("nubit.io/vinka {"));
        assert!(!rendered.contains("www.nubit.io/vinka {"));

        // Una dirección con esquema es un sitio, no una ruta.
        for domain in ["http://localhost", "https://example.com", "nubit.io"] {
            let site = App {
                domain: domain.into(),
                ..app.clone()
            };
            assert_eq!(upstream_snippet_name(&site), None, "{domain}");
        }
        let path_with_scheme = App {
            domain: "https://nubit.io/vinka".into(),
            ..app.clone()
        };
        assert!(upstream_snippet_name(&path_with_scheme).is_some());
    }

    #[test]
    fn bootstrap_puts_the_import_before_every_site_once() {
        let dir = std::env::temp_dir().join(format!("hostingctl-boot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let caddyfile = dir.join("Caddyfile");
        std::fs::write(
            &caddyfile,
            "billing.example {\n  import hostingctl_upstream_x\n}\n",
        )
        .unwrap();
        let cfg: Config = toml::from_str(&format!(
            "data_dir = \"{d}\"\ncaddyfile_path = \"{d}/Caddyfile\"\ncaddy_managed_path = \"{d}/hostingctl.caddy\"\n",
            d = dir.display()
        ))
        .unwrap();
        assert!(bootstrap(&cfg).unwrap());
        let text = std::fs::read_to_string(&caddyfile).unwrap();
        assert!(
            text.starts_with("import hostingctl.caddy\n\nbilling.example {"),
            "{text}"
        );
        assert!(!bootstrap(&cfg).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn render_block_adds_wordpress_security_rules() {
        let rendered = render_block(
            &[App {
                id: "app-1".into(),
                client_slug: "client".into(),
                slug: "web".into(),
                domain: "example.com".into(),
                upstream: "client_web_wordpress:80".into(),
                notes: None,
                created_at: Utc::now(),
            }],
            &[],
        );

        assert!(rendered.contains("X-Content-Type-Options nosniff"));
        // Escáneres buscan variantes (wp-config.php.bkp, wp-config~, /env.backup): Caddy las corta antes de PHP.
        assert!(rendered.contains(
            "path /.env* /env.* /.git* /wp-config* /readme.html /license.txt /xmlrpc.php"
        ));
        assert!(rendered.contains(
            "path_regexp (?i).*([.](sql|sql[.]gz|tar|tar[.]gz|tgz|zip|bak|bkp|backup|old|orig|save|sav|swp)|~)$"
        ));
        assert!(rendered.contains("/wp-content/uploads/*.php"));
    }
}
