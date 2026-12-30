//! Limpieza de imágenes de Docker que nadie usa.
//!
//! Cada deploy ya borra las imágenes viejas de su app. Esto cubre el resto: las de
//! stacks que cambiaron de versión, las descargadas a mano o por otra herramienta,
//! las de apps borradas y las huérfanas. Nunca toca una imagen que use un contenedor
//! (aunque esté detenido) ni las que alguna app guarda para rollback, y deja las
//! recientes por si hay un deploy a punto de usarlas.

use std::collections::HashSet;
use std::process::{Command, Stdio};

use chrono::{DateTime, Duration, Utc};
use color_eyre::eyre::{Result, WrapErr, bail};

use crate::store::Store;

#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub id: String,
    /// Tags y digests (`repo:tag`, `repo@sha256:...`); vacío si es huérfana.
    pub refs: Vec<String>,
    pub created: Option<DateTime<Utc>>,
    pub size: u64,
}

impl Image {
    pub fn label(&self) -> String {
        let name = self
            .refs
            .iter()
            .find(|r| !r.contains('@'))
            .or(self.refs.first())
            .cloned()
            .unwrap_or_else(|| "<sin nombre>".to_string());
        let short = self.id.trim_start_matches("sha256:");
        format!("{} {name}", &short[..short.len().min(12)])
    }
}

/// Las imágenes que se pueden borrar: sin contenedor, fuera del rollback de las
/// apps, sin una etiqueta `rollback-…` puesta a mano y con más de `min_age` (una
/// sin fecha se conserva).
pub fn select_unused<'a>(
    images: &'a [Image],
    used: &HashSet<String>,
    kept: &HashSet<String>,
    now: DateTime<Utc>,
    min_age: Duration,
) -> Vec<&'a Image> {
    images
        .iter()
        .filter(|i| !used.contains(&i.id) && !kept.contains(&i.id))
        .filter(|i| !i.refs.iter().any(|r| is_rollback_tag(r)))
        .filter(|i| i.created.is_some_and(|c| now - c >= min_age))
        .collect()
}

/// `repo:rollback-…`: alguien la dejó para volver atrás (p. ej. en un stack).
fn is_rollback_tag(reference: &str) -> bool {
    !reference.contains('@')
        && reference
            .rsplit_once(':')
            .is_some_and(|(_, tag)| tag.starts_with("rollback"))
}

/// Todas las imágenes con nombre o huérfanas (no las capas intermedias).
pub fn list() -> Result<Vec<Image>> {
    retry(list_once)
}

/// Un deploy puede borrar una imagen o un contenedor entre que se lista y se
/// consulta: se vuelve a listar.
fn retry<T>(mut read: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 0..2 {
        if let Ok(value) = read() {
            return Ok(value);
        }
    }
    read()
}

fn list_once() -> Result<Vec<Image>> {
    let ids = docker(&["image", "ls", "-q", "--no-trunc"])?;
    let mut unique: Vec<&str> = ids.lines().filter(|l| !l.is_empty()).collect();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        "image",
        "inspect",
        "--format",
        "{{.Id}}\t{{.Created}}\t{{.Size}}\t{{join .RepoTags \" \"}} {{join .RepoDigests \" \"}}",
    ];
    args.extend(unique);
    Ok(docker(&args)?
        .lines()
        .filter_map(parse_inspect_line)
        .collect())
}

fn parse_inspect_line(line: &str) -> Option<Image> {
    let mut parts = line.splitn(4, '\t');
    let id = parts.next()?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let created = DateTime::parse_from_rfc3339(parts.next()?.trim())
        .ok()
        .map(|d| d.with_timezone(&Utc));
    let size = parts.next()?.trim().parse().unwrap_or(0);
    let refs = parts
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .filter(|r| !r.contains("<none>"))
        .map(str::to_string)
        .collect();
    Some(Image {
        id,
        refs,
        created,
        size,
    })
}

/// Ids de las imágenes de todos los contenedores, también los detenidos.
pub fn used_by_containers() -> Result<HashSet<String>> {
    retry(used_once)
}

fn used_once() -> Result<HashSet<String>> {
    let ids = docker(&["ps", "-aq", "--no-trunc"])?;
    if ids.trim().is_empty() {
        return Ok(HashSet::new());
    }
    let mut args = vec!["inspect", "--format", "{{.Image}}"];
    args.extend(ids.lines());
    Ok(docker(&args)?.lines().map(str::to_string).collect())
}

/// Lo que se borraría (o se borró, con `apply`).
pub struct Report {
    pub removed: Vec<Image>,
    pub failed: Vec<(Image, String)>,
    pub kept_for_rollback: usize,
    pub in_use: usize,
    pub total: usize,
}

pub fn prune(store: &Store, keep: usize, min_age: Duration, apply: bool) -> Result<Report> {
    let images = list()?;
    let used = used_by_containers()?;
    let kept = crate::deploy::rollback_image_ids(store, keep)?;
    let candidates = select_unused(&images, &used, &kept, Utc::now(), min_age);
    let mut report = Report {
        removed: Vec::new(),
        failed: Vec::new(),
        kept_for_rollback: images.iter().filter(|i| kept.contains(&i.id)).count(),
        in_use: images.iter().filter(|i| used.contains(&i.id)).count(),
        total: images.len(),
    };
    for image in candidates {
        if !apply {
            report.removed.push(image.clone());
            continue;
        }
        match remove(image) {
            Ok(()) => report.removed.push(image.clone()),
            Err(e) => report.failed.push((image.clone(), format!("{e:#}"))),
        }
    }
    Ok(report)
}

/// Sin `-f`: Docker se niega si un contenedor la empezó a usar entre medio. Una
/// imagen con varios nombres se borra nombre por nombre.
fn remove(image: &Image) -> Result<()> {
    if docker(&["image", "rm", &image.id]).is_ok() {
        return Ok(());
    }
    // Quitar un nombre puede llevarse la imagen y los demás: lo que cuenta es
    // que al final no quede.
    let mut error = None;
    for reference in &image.refs {
        if let Err(e) = docker(&["image", "rm", reference]) {
            error = Some(e);
        }
    }
    if docker(&["image", "inspect", &image.id]).is_err() {
        return Ok(());
    }
    docker(&["image", "rm", &image.id]).map_err(|e| error.unwrap_or(e))?;
    Ok(())
}

pub fn human_size(bytes: u64) -> String {
    const GB: f64 = 1_000_000_000.0;
    const MB: f64 = 1_000_000.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else {
        format!("{:.0} MB", b / MB)
    }
}

pub fn print(report: &Report, apply: bool, min_age_days: i64) {
    println!(
        "{} imágenes: {} en uso, {} guardadas para rollback",
        report.total, report.in_use, report.kept_for_rollback
    );
    if report.removed.is_empty() && report.failed.is_empty() {
        println!("nada que borrar (sin uso y con más de {min_age_days} días)");
        return;
    }
    let verb = if apply { "borradas" } else { "se borrarían" };
    // El tamaño es el de cada imagen: comparten capas, así que lo liberado es menos.
    let total: u64 = report.removed.iter().map(|i| i.size).sum();
    println!(
        "{verb} ({}, hasta {}):",
        report.removed.len(),
        human_size(total)
    );
    for image in &report.removed {
        let age = image
            .created
            .map(|c| format!("{} días", (Utc::now() - c).num_days()))
            .unwrap_or_default();
        println!("  {}  {}  {age}", image.label(), human_size(image.size));
    }
    for (image, error) in &report.failed {
        println!("  ! no se pudo borrar {}: {error}", image.label());
    }
    if !apply {
        println!("\nnada se borró: repite con --apply");
    }
}

fn docker(args: &[&str]) -> Result<String> {
    let out = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .wrap_err("no se pudo ejecutar docker")?;
    if !out.status.success() {
        bail!(
            "docker {} falló: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hand_tagged_rollback_images_are_kept() {
        let now = Utc::now();
        let mut kept = image("a", 30, now);
        kept.refs = vec![
            "ghcr.io/x/app:1.0".into(),
            "ghcr.io/x/app:rollback-20261222".into(),
        ];
        let images = [kept, image("b", 30, now)];
        let none = HashSet::new();
        let selected = select_unused(&images, &none, &none, now, Duration::days(7));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "b");
    }

    #[test]
    fn listing_is_repeated_when_something_vanishes_midway() {
        let mut calls = 0;
        let value = retry(|| {
            calls += 1;
            if calls < 3 {
                bail!("No such image")
            } else {
                Ok(calls)
            }
        });
        assert_eq!(value.unwrap(), 3);
        assert!(retry::<()>(|| bail!("Docker caído")).is_err());
    }

    fn image(id: &str, days: i64, now: DateTime<Utc>) -> Image {
        Image {
            id: id.into(),
            refs: vec![format!("repo:{id}")],
            created: Some(now - Duration::days(days)),
            size: 1,
        }
    }

    #[test]
    fn keeps_used_rollback_and_recent_images() {
        let now = Utc::now();
        let images = vec![
            image("used", 30, now),
            image("rollback", 30, now),
            image("recent", 2, now),
            image("old", 30, now),
            Image {
                created: None,
                ..image("undated", 30, now)
            },
        ];
        let used: HashSet<String> = ["used".to_string()].into();
        let kept: HashSet<String> = ["rollback".to_string()].into();
        let picked = select_unused(&images, &used, &kept, now, Duration::days(7));
        let ids: Vec<&str> = picked.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["old"]);
    }

    #[test]
    fn parses_docker_inspect_lines() {
        let line = "sha256:abc\t2026-12-12T21:16:24.192582238Z\t1640000000\tredis:8-alpine redis@sha256:def";
        let image = parse_inspect_line(line).unwrap();
        assert_eq!(image.id, "sha256:abc");
        assert_eq!(image.size, 1_640_000_000);
        assert_eq!(image.refs, vec!["redis:8-alpine", "redis@sha256:def"]);
        assert!(image.created.is_some());

        let dangling = parse_inspect_line("sha256:x\t2026-01-01T00:00:00Z\t5\t ").unwrap();
        assert!(dangling.refs.is_empty());
        assert_eq!(dangling.label(), "x <sin nombre>");
    }
}
