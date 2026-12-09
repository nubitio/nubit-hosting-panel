use color_eyre::eyre::{Context, Result, bail, eyre};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
};

const REPO: &str = "nubitio/nubit-hosting-panel";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn run(check_only: bool, force: bool) -> Result<()> {
    let current_tag = format!("v{CURRENT_VERSION}");

    print!("hostingctl {current_tag} — verificando última versión en GitHub… ");
    let _ = std::io::stdout().flush();

    let latest = fetch_latest_tag()?;
    println!("{latest}");

    let update_available = is_newer(&latest, CURRENT_VERSION);

    if check_only {
        if update_available {
            println!("→ Actualización disponible: {current_tag} → {latest}");
            println!("  Ejecuta: hostingctl update");
        } else {
            println!("✓ Ya estás en la versión más reciente.");
        }
        return Ok(());
    }

    if !update_available && !force {
        println!("✓ Ya estás en la versión más reciente. Usa --force para reinstalar.");
        return Ok(());
    }

    if update_available {
        println!("Actualizando {current_tag} → {latest}…");
    } else {
        println!("Re-instalando {latest} (--force)…");
    }
    println!();
    install_version(&latest)?;
    println!();
    println!("✓ hostingctl actualizado a {latest}");
    Ok(())
}

/// Lo que corre el timer de auto-update: sin preguntas, solo hacia versiones
/// más nuevas y nunca en medio de un deploy.
pub fn run_unattended(locks_dir: &Path) -> Result<()> {
    let latest = fetch_latest_tag()?;
    if !is_newer(&latest, CURRENT_VERSION) {
        println!("hostingctl v{CURRENT_VERSION} al día (última: {latest})");
        return Ok(());
    }
    if let Some(pid) = crate::deploy::active_deploy_pid(locks_dir) {
        println!(
            "hay un deploy en curso (pid {pid}); la actualización a {latest} se reintenta en la próxima ejecución"
        );
        return Ok(());
    }
    println!("actualizando v{CURRENT_VERSION} → {latest}");
    install_version(&latest)?;
    println!("✓ hostingctl actualizado a {latest}");
    Ok(())
}

/// Instala exactamente `tag` (no "la última", que podría cambiar entre la
/// verificación y la descarga), guarda el binario actual como `.prev` y lo
/// restaura si el nuevo no arranca con la versión esperada.
fn install_version(tag: &str) -> Result<()> {
    let current_exe = std::env::current_exe()?.canonicalize()?;
    let bin_dir = current_exe
        .parent()
        .ok_or_else(|| eyre!("no se pudo determinar el directorio del binario"))?;
    // --prefix apunta un nivel arriba de /bin (ej: /usr/local si binario en /usr/local/bin)
    let prefix = bin_dir.parent().unwrap_or(bin_dir);
    let previous = previous_binary_path(&current_exe);

    fs::copy(&current_exe, &previous)
        .wrap_err_with(|| format!("guardando la versión actual en {}", previous.display()))?;

    let install_url = format!("https://github.com/{REPO}/releases/download/{tag}/install.sh");
    // URL y prefijo van como argumentos posicionales, no interpolados en el script.
    let status = Command::new("sh")
        .args([
            "-c",
            r#"curl -fsSL "$1" | sh -s -- --prefix="$2""#,
            "sh",
            &install_url,
        ])
        .arg(prefix)
        .env("HOSTINGCTL_VERSION", tag)
        .status()?;
    if !status.success() {
        bail!("el script de instalación falló; la versión actual no cambió");
    }

    let expected = tag.trim_start_matches('v');
    let reported = Command::new(&current_exe)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    if reported
        .as_deref()
        .is_some_and(|v| v.split_whitespace().any(|w| w == expected))
    {
        return Ok(());
    }

    restore_previous(&previous, &current_exe)?;
    Err(eyre!(
        "la versión {tag} no arrancó correctamente; se restauró v{CURRENT_VERSION} desde {}",
        previous.display()
    ))
}

fn previous_binary_path(exe: &Path) -> PathBuf {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hostingctl".to_string());
    exe.with_file_name(format!("{name}.prev"))
}

/// Copia y renombra: el reemplazo es atómico y no toca procesos en ejecución.
fn restore_previous(previous: &Path, exe: &Path) -> Result<()> {
    let tmp = exe.with_file_name(format!(".hostingctl.restore.{}", std::process::id()));
    fs::copy(previous, &tmp)?;
    fs::rename(&tmp, exe)
        .wrap_err_with(|| format!("restaurando {} desde {}", exe.display(), previous.display()))
}

/// `true` si `tag` (p. ej. `v0.1.55`) es una versión mayor que `current`.
/// Un tag que no se puede leer nunca cuenta como más nuevo.
fn is_newer(tag: &str, current: &str) -> bool {
    match (parse_version(tag), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let mut parts = raw.trim().trim_start_matches('v').split('.');
    let version = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(version)
}

/// Lee la última versión desde la redirección de `github.com/.../releases/latest`
/// (que excluye prereleases) en vez de la API: la API sin token tiene un límite
/// de 60 consultas por hora por IP, y las IPs de un VPS suelen ser compartidas.
fn fetch_latest_tag() -> Result<String> {
    let output = Command::new("curl")
        .args([
            "-fsS",
            "--max-time",
            "10",
            "-o",
            "/dev/null",
            "-w",
            "%{redirect_url}",
            &format!("https://github.com/{REPO}/releases/latest"),
        ])
        .output()?;

    if !output.status.success() {
        return Err(eyre!(
            "curl falló ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let redirect = String::from_utf8_lossy(&output.stdout);
    tag_from_release_url(&redirect)
        .ok_or_else(|| eyre!("GitHub no redirigió a una release: `{}`", redirect.trim()))
}

/// `https://github.com/o/r/releases/tag/v0.1.54` → `v0.1.54`
fn tag_from_release_url(url: &str) -> Option<String> {
    let tag = url.trim().rsplit_once("/releases/tag/")?.1;
    let valid = !tag.is_empty()
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    valid.then(|| tag.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_is_read_from_the_release_redirect() {
        assert_eq!(
            tag_from_release_url(
                "https://github.com/nubitio/nubit-hosting-panel/releases/tag/v0.1.54\n"
            )
            .as_deref(),
            Some("v0.1.54")
        );
        // Sin releases, GitHub no redirige a un tag.
        assert_eq!(tag_from_release_url(""), None);
        assert_eq!(
            tag_from_release_url("https://github.com/nubitio/nubit-hosting-panel/releases"),
            None
        );
        assert_eq!(
            tag_from_release_url("https://x/releases/tag/v1;rm -rf"),
            None
        );
    }

    #[test]
    fn only_strictly_newer_versions_are_installed() {
        assert!(is_newer("v0.1.55", "0.1.54"));
        assert!(is_newer("v0.2.0", "0.1.99"));
        assert!(is_newer("v0.1.10", "0.1.9"));
        assert!(!is_newer("v0.1.54", "0.1.54"));
        assert!(!is_newer("v0.1.53", "0.1.54"));
        assert!(!is_newer("v0.1.55-rc1", "0.1.54"));
        assert!(!is_newer("garbage", "0.1.54"));
    }

    #[test]
    fn previous_binary_sits_next_to_the_current_one() {
        assert_eq!(
            previous_binary_path(Path::new("/usr/local/bin/hostingctl")),
            PathBuf::from("/usr/local/bin/hostingctl.prev")
        );
    }

    #[test]
    fn restore_previous_replaces_the_binary() {
        let dir = std::env::temp_dir().join(format!("hostingctl-upd-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("hostingctl");
        let prev = dir.join("hostingctl.prev");
        fs::write(&exe, "broken").unwrap();
        fs::write(&prev, "good").unwrap();
        restore_previous(&prev, &exe).unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "good");
        let _ = fs::remove_dir_all(dir);
    }
}
