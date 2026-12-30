use std::{fs, path::Path, process::Command};

use color_eyre::eyre::{Context, Result, bail, eyre};

/// Una tarea programada de hostingctl: un `.service` oneshot más su `.timer`.
pub struct Job {
    pub name: &'static str,
    pub description: &'static str,
    /// Retraso aleatorio para no pegarle a la misma hora a recursos compartidos.
    pub randomized_delay_secs: u32,
    /// Líneas extra para la sección `[Service]`.
    pub service_extra: &'static str,
}

/// El respaldo fuera del servidor puede tardar horas: cede CPU y disco a lo que
/// atiende clientes (correo, webs). `idle` solo lee el disco cuando nadie más lo
/// pide; los pesos bajan su parte del CPU y la E/S solo si hay competencia.
const LOW_PRIORITY: &str = "Nice=19
IOSchedulingClass=idle
CPUWeight=20
IOWeight=20
";

pub const BACKUP: Job = Job {
    name: "hostingctl-backup",
    description: "Automatic DB Backups",
    randomized_delay_secs: 300,
    service_extra: "",
};

pub const OFFSITE_BACKUP: Job = Job {
    name: "hostingctl-offsite-backup",
    description: "Offsite backup (rustic)",
    randomized_delay_secs: 900,
    service_extra: LOW_PRIORITY,
};

pub const OFFSITE_PRUNE: Job = Job {
    name: "hostingctl-offsite-prune",
    description: "Offsite backup prune (rustic)",
    randomized_delay_secs: 900,
    service_extra: LOW_PRIORITY,
};

pub const UPDATE: Job = Job {
    name: "hostingctl-update",
    description: "Auto-update",
    randomized_delay_secs: 1800,
    service_extra: "",
};

pub const DOCTOR: Job = Job {
    name: "hostingctl-doctor",
    description: "Daily doctor",
    randomized_delay_secs: 300,
    service_extra: "",
};

pub const IMAGE_PRUNE: Job = Job {
    name: "hostingctl-image-prune",
    description: "Unused Docker image cleanup",
    randomized_delay_secs: 1800,
    service_extra: "",
};

pub const SERVICE_BACKUP: Job = Job {
    name: "hostingctl-service-backup",
    description: "App database backups",
    randomized_delay_secs: 300,
    service_extra: "",
};

impl Job {
    fn service_path(&self) -> String {
        format!("/etc/systemd/system/{}.service", self.name)
    }

    fn timer_path(&self) -> String {
        format!("/etc/systemd/system/{}.timer", self.name)
    }
}

pub struct TimerStatus {
    pub service_path: String,
    pub timer_path: String,
    pub enabled: bool,
    pub last_run: Option<String>,
    pub last_result: Option<String>,
    pub next_run: Option<String>,
}

pub fn install(schedule: &str, backup_dir: &Path, binary_path: &str) -> Result<()> {
    let out_dir = backup_dir
        .canonicalize()
        .unwrap_or_else(|_| backup_dir.to_path_buf());
    install_job(
        &BACKUP,
        schedule,
        &format!("{binary_path} db backup-all --out {}", out_dir.display()),
    )
}

pub fn uninstall() -> Result<()> {
    uninstall_job(&BACKUP)
}

pub fn status() -> Result<TimerStatus> {
    job_status(&BACKUP)
}

pub fn install_job(job: &Job, schedule: &str, exec_start: &str) -> Result<()> {
    validate_schedule(schedule)?;
    let name = job.name;
    let description = job.description;
    let delay = job.randomized_delay_secs;

    let service = service_unit(job, exec_start);

    let timer = format!(
        r#"[Unit]
Description=Nubit Hosting Panel — {description} ({schedule})
Requires={name}.service

[Timer]
OnCalendar={schedule}
Persistent=true
RandomizedDelaySec={delay}

[Install]
WantedBy=timers.target
"#
    );

    let service_path = job.service_path();
    let timer_path = job.timer_path();
    fs::write(&service_path, service)
        .wrap_err_with(|| format!("escribiendo {service_path} (¿permisos de root?)"))?;
    fs::write(&timer_path, timer).wrap_err_with(|| format!("escribiendo {timer_path}"))?;

    run_systemctl(&["daemon-reload"])?;
    run_systemctl(&["enable", "--now", &format!("{name}.timer")])?;

    Ok(())
}

fn service_unit(job: &Job, exec_start: &str) -> String {
    let name = job.name;
    let description = job.description;
    let extra = job.service_extra;
    format!(
        r#"[Unit]
Description=Nubit Hosting Panel — {description}
Documentation=https://github.com/nubitio/nubit-hosting-panel
After=docker.service network-online.target
Wants=docker.service network-online.target

[Service]
Type=oneshot
ExecStart={exec_start}
StandardOutput=journal
StandardError=journal
SyslogIdentifier={name}
{extra}"#
    )
}

pub fn uninstall_job(job: &Job) -> Result<()> {
    let _ = run_systemctl(&["disable", "--now", &format!("{}.timer", job.name)]);
    for path in [job.service_path(), job.timer_path()] {
        if Path::new(&path).exists() {
            fs::remove_file(&path).wrap_err_with(|| format!("eliminando {path}"))?;
        }
    }
    run_systemctl(&["daemon-reload"])?;
    Ok(())
}

pub fn job_status(job: &Job) -> Result<TimerStatus> {
    let timer_path = job.timer_path();
    let enabled = Path::new(&timer_path).exists()
        && Command::new("systemctl")
            .args(["is-enabled", &format!("{}.timer", job.name)])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

    let service = format!("{}.service", job.name);
    let last_run = clean_timestamp(systemctl_property(&service, "ExecMainExitTimestamp").ok());
    // systemd reporta `Result=success` aunque el servicio nunca haya corrido.
    let last_result = last_run
        .as_ref()
        .and_then(|_| clean_timestamp(systemctl_property(&service, "Result").ok()));
    let next_run =
        systemctl_property(&format!("{}.timer", job.name), "NextElapseUSecRealtime").ok();

    Ok(TimerStatus {
        service_path: job.service_path(),
        timer_path,
        enabled,
        last_run,
        last_result,
        next_run: clean_timestamp(next_run),
    })
}

pub(crate) fn run_systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .args(args)
        .status()
        .wrap_err("ejecutando systemctl")?;
    if !status.success() {
        bail!("systemctl {} falló", args.join(" "));
    }
    Ok(())
}

fn systemctl_property(unit: &str, property: &str) -> Result<String> {
    let out = Command::new("systemctl")
        .args(["show", unit, &format!("--property={property}")])
        .output()?;
    let raw = String::from_utf8_lossy(&out.stdout);
    raw.lines()
        .find(|l| l.starts_with(property))
        .map(|l| {
            l.split_once('=')
                .map(|(_, value)| value)
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .ok_or_else(|| eyre!("property not found"))
}

fn clean_timestamp(val: Option<String>) -> Option<String> {
    let v = val?;
    if v.is_empty() || v == "0" || v == "n/a" {
        None
    } else {
        Some(v)
    }
}

fn validate_schedule(schedule: &str) -> Result<()> {
    let common = ["daily", "weekly", "hourly", "monthly"];
    if common.contains(&schedule) {
        return Ok(());
    }
    // Accept systemd OnCalendar format e.g. "*-*-* 02:00:00"
    if schedule.contains(':') || schedule.contains('*') {
        return Ok(());
    }
    bail!(
        "schedule inválido `{}`; usa: daily, weekly, hourly, monthly, o formato OnCalendar",
        schedule
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsite_jobs_yield_to_the_services() {
        let unit = service_unit(&OFFSITE_BACKUP, "/usr/local/bin/hostingctl backup run");
        assert!(unit.contains("\nNice=19\n"), "{unit}");
        assert!(unit.contains("\nIOSchedulingClass=idle\n"), "{unit}");
        assert!(service_unit(&OFFSITE_PRUNE, "x").contains("CPUWeight=20"));
        let plain = service_unit(&DOCTOR, "x");
        assert!(!plain.contains("Nice="), "{plain}");
        assert!(
            plain.ends_with("SyslogIdentifier=hostingctl-doctor\n"),
            "{plain}"
        );
    }
}
