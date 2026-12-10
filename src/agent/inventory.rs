//! Inventario que el agente publica en `POST /api/agent/inventory`.
//!
//! Mismos campos que publicaba nubit-agent (Control guarda el objeto entero y
//! lee `capabilities`), más `agent` para distinguir la implementación.

use std::{collections::BTreeMap, fs, process::Command};

use serde_json::{Value, json};
use sysinfo::{Disks, System};

use super::{command::Profile, ispconfig::IspConfigConf};

pub fn collect(profile: Profile, ispconfig: Option<&IspConfigConf>) -> Value {
    let mut system = System::new();
    system.refresh_memory();
    let (disk_total, disk_free) = root_disk();

    json!({
        "collectedAt": chrono::Utc::now().to_rfc3339(),
        "agent": {
            "name": "hostingctl",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "os": os_release(),
        "architecture": architecture(std::env::consts::ARCH),
        "memoryBytes": system.total_memory(),
        "diskBytes": disk_total,
        "diskFreeBytes": disk_free,
        "ipAddresses": ip_addresses(),
        "packages": packages(),
        "profile": profile.as_str(),
        "capabilities": profile.capabilities(),
        // Las versiones de PHP las gestionan los contenedores o ISPConfig.
        "phpRuntimes": [],
        // Sin credenciales: solo qué instalación de ISPConfig es.
        "ispconfig": ispconfig.map(|conf| json!({
            "serverId": conf.server_id,
            "version": conf.version,
        })),
    })
}

/// Nombres de arquitectura como los publicaba el agente Go.
pub fn architecture(rust_arch: &str) -> &str {
    match rust_arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn os_release() -> BTreeMap<String, String> {
    fs::read_to_string("/etc/os-release")
        .map(|raw| parse_os_release(&raw))
        .unwrap_or_default()
}

pub fn parse_os_release(raw: &str) -> BTreeMap<String, String> {
    raw.lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| matches!(*key, "ID" | "VERSION_ID" | "PRETTY_NAME"))
        .map(|(key, value)| (key.to_string(), value.trim_matches('"').to_string()))
        .collect()
}

fn root_disk() -> (u64, u64) {
    Disks::new_with_refreshed_list()
        .list()
        .iter()
        .find(|disk| disk.mount_point() == std::path::Path::new("/"))
        .map(|disk| (disk.total_space(), disk.available_space()))
        .unwrap_or((0, 0))
}

fn ip_addresses() -> Vec<String> {
    Command::new("hostname")
        .arg("-I")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .filter(|ip| !ip.starts_with("127.") && *ip != "::1")
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn packages() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(version) = command_output("docker", &["version", "--format", "{{.Server.Version}}"])
    {
        out.insert("docker".to_string(), version);
    }
    out
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_architectures_like_the_go_agent() {
        assert_eq!(architecture("x86_64"), "amd64");
        assert_eq!(architecture("aarch64"), "arm64");
    }

    #[test]
    fn keeps_only_the_os_release_fields_control_reads() {
        let parsed = parse_os_release(
            "PRETTY_NAME=\"Ubuntu 24.04 LTS\"\nID=ubuntu\nVERSION_ID=\"24.04\"\nHOME_URL=x\n",
        );
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed["ID"], "ubuntu");
        assert_eq!(parsed["VERSION_ID"], "24.04");
    }

    #[test]
    fn advertises_the_implemented_capabilities() {
        let inventory = collect(Profile::Containers, None);
        assert_eq!(inventory["agent"]["name"], "hostingctl");
        assert_eq!(inventory["profile"], "containers");
        assert_eq!(
            inventory["capabilities"],
            json!(Profile::Containers.capabilities())
        );
        assert_eq!(inventory["ispconfig"], Value::Null);
    }

    #[test]
    fn the_ispconfig_profile_reports_its_server_without_secrets() {
        let conf = IspConfigConf {
            db_host: "localhost".into(),
            db_port: 3306,
            db_database: "dbispconfig".into(),
            db_user: "ispconfig".into(),
            db_password: "do-not-leak".into(),
            server_id: 3,
            version: Some("3.3.2".into()),
        };
        let inventory = collect(Profile::IspConfig, Some(&conf));
        assert_eq!(
            inventory["ispconfig"],
            json!({"serverId": 3, "version": "3.3.2"})
        );
        assert!(!inventory.to_string().contains("do-not-leak"));
    }
}
