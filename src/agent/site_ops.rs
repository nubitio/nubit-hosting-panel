//! Operaciones de solo lectura sobre un sitio: consumo de disco y logs.
//!
//! Corren como root, así que nunca siguen enlaces simbólicos que el cliente
//! pudo dejar en su carpeta hacia archivos ajenos.

use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use color_eyre::eyre::{Result, bail};
use serde_json::{Value, json};

/// Líneas máximas que devuelve `site.logs.read` (igual que nubit-agent).
pub const MAX_LOG_LINES: usize = 200;
/// Bytes que se leen desde el final del log como máximo.
const MAX_TAIL_BYTES: u64 = 2 * 1024 * 1024;
/// Largo máximo de una línea devuelta.
const MAX_LINE_CHARS: usize = 4000;

/// `{bytes, files}` de todo lo que hay bajo la carpeta del sitio, sin seguir
/// enlaces (un enlace cuenta como el enlace, no como su destino).
pub fn usage(root: &Path) -> Value {
    let (bytes, files) = walk(root);
    json!({ "bytes": bytes, "files": files })
}

fn walk(dir: &Path) -> (u64, u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut bytes = 0;
    let mut files = 0;
    for entry in entries.flatten() {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            let (b, f) = walk(&entry.path());
            bytes += b;
            files += f;
        } else {
            bytes += meta.len();
            files += 1;
        }
    }
    (bytes, files)
}

/// Archivo de log de ISPConfig para la fuente que pide el portal.
pub fn log_file_name(source: &str) -> Result<(&'static str, &'static str)> {
    Ok(match source {
        "" | "php" | "error" => ("php", "error.log"),
        "web" | "access" | "caddy" => ("web", "access.log"),
        _ => bail!("source must be php or web"),
    })
}

/// Últimas `lines` líneas del log del sitio.
///
/// ISPConfig deja en `<sitio>/log/` enlaces a `<log_root>/<dominio>/`. Solo se
/// lee si el destino real está en una de esas dos carpetas y es un archivo
/// regular: un enlace que el cliente apunte a otro sitio o a `/etc` se rechaza.
pub fn read_log(
    site_root: &Path,
    domain: &str,
    log_root: &Path,
    source: &str,
    lines: usize,
) -> Result<Value> {
    let (source, file) = log_file_name(source)?;
    let lines = lines.clamp(1, MAX_LOG_LINES);
    let path = site_root.join("log").join(file);

    let real = match path.canonicalize() {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({ "source": source, "lines": [] }));
        }
        Err(e) => return Err(e.into()),
    };
    let allowed = [
        log_root.join(domain).canonicalize().ok(),
        site_root.join("log").canonicalize().ok(),
    ];
    if !allowed
        .iter()
        .flatten()
        .any(|dir| real.parent() == Some(dir.as_path()))
    {
        bail!("the site log points outside its log folders");
    }
    if !fs::metadata(&real)?.is_file() {
        bail!("the site log is not a regular file");
    }
    Ok(json!({ "source": source, "lines": tail(&real, lines)? }))
}

fn tail(path: &Path, lines: usize) -> Result<Vec<String>> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut all: Vec<&str> = text.lines().collect();
    // Si se empezó a mitad del archivo, la primera línea está cortada.
    if start > 0 && !all.is_empty() {
        all.remove(0);
    }
    let skip = all.len().saturating_sub(lines);
    Ok(all[skip..]
        .iter()
        .map(|line| line.chars().take(MAX_LINE_CHARS).collect())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture {
        site: PathBuf,
        log_root: PathBuf,
    }

    fn fixture() -> Fixture {
        let base = std::env::temp_dir().join(format!("hostingctl-site-{}", uuid::Uuid::new_v4()));
        let site = base.join("www/clients/client1/web1");
        let log_root = base.join("httpd");
        fs::create_dir_all(site.join("web")).unwrap();
        fs::create_dir_all(site.join("log")).unwrap();
        fs::create_dir_all(log_root.join("example.com")).unwrap();
        fs::create_dir_all(log_root.join("other.com")).unwrap();
        Fixture { site, log_root }
    }

    #[test]
    fn usage_counts_files_without_following_links() {
        let f = fixture();
        fs::write(f.site.join("web/index.php"), "12345").unwrap();
        fs::write(f.site.join("web/a.txt"), "123").unwrap();
        let outside = f.log_root.join("big.bin");
        fs::write(&outside, vec![0u8; 10_000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&f.log_root, f.site.join("web/escape")).unwrap();

        let out = usage(&f.site);
        assert_eq!(out["files"], 3);
        assert!(out["bytes"].as_u64().unwrap() < 10_000);
    }

    #[cfg(unix)]
    #[test]
    fn reads_the_tail_of_the_ispconfig_log_through_its_link() {
        let f = fixture();
        let real = f.log_root.join("example.com/error.log");
        let body: String = (1..=300).map(|n| format!("line {n}\n")).collect();
        fs::write(&real, body).unwrap();
        std::os::unix::fs::symlink(&real, f.site.join("log/error.log")).unwrap();

        let out = read_log(&f.site, "example.com", &f.log_root, "php", 500).unwrap();
        let lines = out["lines"].as_array().unwrap();
        assert_eq!(out["source"], "php");
        assert_eq!(lines.len(), MAX_LOG_LINES);
        assert_eq!(lines.last().unwrap(), "line 300");
        assert_eq!(lines.first().unwrap(), "line 101");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_another_site_or_to_etc_is_refused() {
        let f = fixture();
        let foreign = f.log_root.join("other.com/access.log");
        fs::write(&foreign, "secret\n").unwrap();
        std::os::unix::fs::symlink(&foreign, f.site.join("log/access.log")).unwrap();
        assert!(read_log(&f.site, "example.com", &f.log_root, "web", 10).is_err());

        let f = fixture();
        std::os::unix::fs::symlink("/etc/hosts", f.site.join("log/error.log")).unwrap();
        assert!(read_log(&f.site, "example.com", &f.log_root, "php", 10).is_err());
    }

    #[test]
    fn a_missing_log_is_empty_and_unknown_sources_fail() {
        let f = fixture();
        let out = read_log(&f.site, "example.com", &f.log_root, "web", 10).unwrap();
        assert_eq!(out["lines"], json!([]));
        assert_eq!(out["source"], "web");
        assert!(read_log(&f.site, "example.com", &f.log_root, "mail", 10).is_err());
    }
}
