use color_eyre::eyre::{Context, Result, bail, eyre};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
};

const REPO: &str = "nubitio/nubit-hosting-panel";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Public half of the release signing key (Ed25519). The release workflow
/// signs every archive with the private half and refuses to publish if the
/// signature does not verify against this same file, so a binary only accepts
/// updates built by that workflow. Rotating the key: add the new file here,
/// release, and only then switch the workflow's secret.
const RELEASE_KEYS_PEM: &[&str] = &[include_str!("../release-signing.pub.pem")];

/// Biggest archive accepted (today they are ~6 MiB).
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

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
    let previous = previous_binary_path(&current_exe);

    fs::copy(&current_exe, &previous)
        .wrap_err_with(|| format!("guardando la versión actual en {}", previous.display()))?;

    let replaced = download_verified(tag)
        .and_then(|new_binary| replace_binary(&new_binary, &current_exe, bin_dir));
    if let Err(e) = replaced {
        bail!("{e:#}; la versión actual no cambió");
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

/// The release archive of this platform for `tag`, checked against the
/// release keys before anything is unpacked. Returns the unpacked binary,
/// inside a temporary folder the caller removes with [`replace_binary`].
fn download_verified(tag: &str) -> Result<PathBuf> {
    let target =
        target_triple().ok_or_else(|| eyre!("esta plataforma no tiene builds publicados"))?;
    fetch_release(
        &format!("https://github.com/{REPO}/releases/download"),
        tag,
        target,
        &release_keys()?,
    )
}

fn fetch_release(
    base_url: &str,
    tag: &str,
    target: &str,
    keys: &[ed25519_dalek::VerifyingKey],
) -> Result<PathBuf> {
    let name = format!("hostingctl-{tag}-{target}");
    let url = format!("{base_url}/{tag}/{name}.tar.gz");

    let http: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(300)))
        .user_agent(concat!("hostingctl/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let archive = download(&http, &url, MAX_ARCHIVE_BYTES)?;
    let signature = download(&http, &format!("{url}.sig"), 1024)
        .wrap_err("la release no tiene firma; no se instala")?;
    verify_release(&archive, &signature, keys)?;
    println!("✓ firma de {name}.tar.gz verificada");

    let work = std::env::temp_dir().join(format!("hostingctl-update-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&work)?;
    let archive_path = work.join(format!("{name}.tar.gz"));
    fs::write(&archive_path, &archive)?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&archive_path)
        .arg("-C")
        .arg(&work)
        .status()?;
    let binary = work.join(&name).join("hostingctl");
    let is_file = fs::symlink_metadata(&binary).is_ok_and(|m| m.file_type().is_file());
    if !status.success() || !is_file {
        let _ = fs::remove_dir_all(&work);
        bail!("el archivo de la release no contiene {name}/hostingctl");
    }
    Ok(binary)
}

fn download(http: &ureq::Agent, url: &str, limit: u64) -> Result<Vec<u8>> {
    let mut response = http
        .get(url)
        .call()
        .map_err(|e| eyre!("descargando {url}: {e}"))?;
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| eyre!("descargando {url}: {e}"))
}

/// Copies the verified binary next to the current one and renames it over
/// it (atomic, running processes keep the old inode), then drops the
/// temporary folder the binary was unpacked in.
fn replace_binary(new_binary: &Path, current_exe: &Path, bin_dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = bin_dir.join(format!(".hostingctl.new.{}", std::process::id()));
    let result = fs::copy(new_binary, &tmp)
        .and_then(|_| fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)))
        .and_then(|()| fs::rename(&tmp, current_exe))
        .wrap_err_with(|| format!("reemplazando {}", current_exe.display()));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    if let Some(work) = new_binary.parent().and_then(Path::parent) {
        let _ = fs::remove_dir_all(work);
    }
    result
}

fn target_triple() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("aarch64-unknown-linux-gnu")
    } else {
        None
    }
}

fn release_keys() -> Result<Vec<ed25519_dalek::VerifyingKey>> {
    RELEASE_KEYS_PEM
        .iter()
        .map(|pem| public_key_from_pem(pem))
        .collect()
}

/// `true` only when one of `keys` signed exactly these archive bytes.
fn verify_release(
    archive: &[u8],
    signature: &[u8],
    keys: &[ed25519_dalek::VerifyingKey],
) -> Result<()> {
    let signature = ed25519_dalek::Signature::from_slice(signature)
        .map_err(|_| eyre!("la firma de la release no tiene el formato esperado"))?;
    if keys
        .iter()
        .any(|key| key.verify_strict(archive, &signature).is_ok())
    {
        Ok(())
    } else {
        bail!("la firma de la release no corresponde a una clave de confianza")
    }
}

/// An Ed25519 public key in PEM (SubjectPublicKeyInfo), as written by
/// `openssl pkey -pubout`: a fixed 12-byte DER prefix and the 32-byte key.
fn public_key_from_pem(pem: &str) -> Result<ed25519_dalek::VerifyingKey> {
    const SPKI_PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    let der = base64_decode(&body).ok_or_else(|| eyre!("clave pública de releases ilegible"))?;
    let key: [u8; 32] = der
        .strip_prefix(&SPKI_PREFIX)
        .and_then(|k| k.try_into().ok())
        .ok_or_else(|| eyre!("la clave pública de releases no es Ed25519"))?;
    ed25519_dalek::VerifyingKey::from_bytes(&key)
        .map_err(|_| eyre!("la clave pública de releases no es válida"))
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let data = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    for chunk in data.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= value(c)? << (18 - 6 * i);
        }
        let bytes = acc.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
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

    fn test_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
    }

    #[test]
    fn the_shipped_release_key_parses_and_matches_the_installer() {
        assert_eq!(release_keys().unwrap().len(), RELEASE_KEYS_PEM.len());
        // install.sh carries the same key for the first install.
        let installer = include_str!("../install.sh");
        for pem in RELEASE_KEYS_PEM {
            let body = pem.lines().nth(1).unwrap();
            assert!(installer.contains(body), "install.sh does not carry {body}");
        }
    }

    #[test]
    fn openssl_pem_and_raw_key_agree() {
        // `openssl pkey -pubout` of the 32-byte key [7; 32]
        let pem = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=\n-----END PUBLIC KEY-----\n";
        assert_eq!(
            public_key_from_pem(pem).unwrap(),
            test_key().verifying_key()
        );
        assert!(
            public_key_from_pem("-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----")
                .is_err()
        );
    }

    #[test]
    fn only_archives_signed_by_a_trusted_key_pass() {
        use ed25519_dalek::Signer as _;
        let archive = b"hostingctl-v9.9.9 archive bytes";
        let signature = test_key().sign(archive).to_bytes();
        let trusted = [test_key().verifying_key()];

        assert!(verify_release(archive, &signature, &trusted).is_ok());
        // Changed bytes, another key, a truncated or empty signature: refused.
        assert!(verify_release(b"hostingctl-v9.9.9 archive bytez", &signature, &trusted).is_err());
        let other = ed25519_dalek::SigningKey::from_bytes(&[8u8; 32]).verifying_key();
        assert!(verify_release(archive, &signature, &[other]).is_err());
        assert!(verify_release(archive, &signature[..63], &trusted).is_err());
        assert!(verify_release(archive, b"", &trusted).is_err());
        assert!(verify_release(archive, &signature, &[]).is_err());
    }

    #[test]
    fn a_signature_made_by_openssl_in_the_release_workflow_verifies() {
        // `openssl pkeyutl -sign -rawin` with the key [7; 32], as the workflow signs.
        let signature = hex_bytes(
            "0a0b4cee94a329489184409e4e8fd5d9b778c3778be7c902624cf2153f6d7e0d\
             35e3b9f2ccbce848bb4233f16df5cdb0b6ea7d180cb55ba731abec25f3424400",
        );
        let trusted = [test_key().verifying_key()];
        assert!(verify_release(b"hostingctl-v9.9.9 archive bytes", &signature, &trusted).is_ok());
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Serves `files` (path → bytes) over HTTP on localhost for `requests` requests.
    fn serve(files: Vec<(String, Vec<u8>)>, requests: usize) -> String {
        use std::io::{BufRead as _, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().take(requests) {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let response = match files.iter().find(|(p, _)| *p == path) {
                    Some((_, body)) => {
                        let mut r = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(body);
                        r
                    }
                    None => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = stream.write_all(&response);
            }
        });
        base
    }

    /// A release archive laid out as the workflow packages it.
    fn release_archive(name: &str) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("hostingctl-pkg-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join(name)).unwrap();
        fs::write(dir.join(name).join("hostingctl"), "#!/bin/sh\necho new\n").unwrap();
        let archive = dir.join("a.tar.gz");
        assert!(
            Command::new("tar")
                .arg("czf")
                .arg(&archive)
                .arg("-C")
                .arg(&dir)
                .arg(name)
                .status()
                .unwrap()
                .success()
        );
        let bytes = fs::read(&archive).unwrap();
        let _ = fs::remove_dir_all(dir);
        bytes
    }

    #[test]
    fn a_signed_release_is_downloaded_checked_and_unpacked() {
        use ed25519_dalek::Signer as _;
        let name = "hostingctl-v9.9.9-x86_64-unknown-linux-gnu";
        let archive = release_archive(name);
        let signature = test_key().sign(&archive).to_bytes().to_vec();
        let path = format!("/v9.9.9/{name}.tar.gz");
        let base = serve(
            vec![
                (path.clone(), archive.clone()),
                (format!("{path}.sig"), signature),
            ],
            2,
        );

        let binary = fetch_release(
            &base,
            "v9.9.9",
            "x86_64-unknown-linux-gnu",
            &[test_key().verifying_key()],
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&binary).unwrap(),
            "#!/bin/sh\necho new\n"
        );

        // replace_binary swaps it in and removes the unpack folder.
        let bin_dir = std::env::temp_dir().join(format!("hostingctl-bin-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join("hostingctl");
        fs::write(&exe, "old").unwrap();
        let work = binary.parent().unwrap().parent().unwrap().to_path_buf();
        replace_binary(&binary, &exe, &bin_dir).unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "#!/bin/sh\necho new\n");
        assert!(!work.exists());
        let _ = fs::remove_dir_all(bin_dir);
    }

    #[test]
    fn an_unsigned_or_foreign_release_is_never_unpacked() {
        use ed25519_dalek::Signer as _;
        let name = "hostingctl-v9.9.9-x86_64-unknown-linux-gnu";
        let archive = release_archive(name);
        let path = format!("/v9.9.9/{name}.tar.gz");
        let trusted = [test_key().verifying_key()];

        // No .sig published.
        let base = serve(vec![(path.clone(), archive.clone())], 2);
        let err = fetch_release(&base, "v9.9.9", "x86_64-unknown-linux-gnu", &trusted).unwrap_err();
        assert!(format!("{err:#}").contains("no tiene firma"), "{err:#}");

        // Signed by another key.
        let foreign = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]).sign(&archive);
        let base = serve(
            vec![
                (path.clone(), archive),
                (format!("{path}.sig"), foreign.to_bytes().to_vec()),
            ],
            2,
        );
        let err = fetch_release(&base, "v9.9.9", "x86_64-unknown-linux-gnu", &trusted).unwrap_err();
        assert!(format!("{err:#}").contains("clave de confianza"), "{err:#}");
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
