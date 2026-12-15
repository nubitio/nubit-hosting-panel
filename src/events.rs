//! Eventos de hostingctl en el journal de systemd, con campos propios
//! (`HOSTINGCTL_*`). El colector OpenTelemetry de cada servidor ya lee el
//! journal y lo manda a SigNoz: ahí se buscan los deploys y se alerta sobre
//! ellos sin credenciales ni red desde hostingctl.
//!
//! Siempre es best-effort: un evento que no se pudo escribir no hace fallar un
//! deploy. Fuera de Linux (o sin `logger --journald`) no hace nada.

use std::{
    io::Write,
    process::{Command, Stdio},
};

/// Identificador de syslog de todos los eventos: `journalctl -t hostingctl`.
pub const IDENTIFIER: &str = "hostingctl";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Error = 3,
    Warning = 4,
    Info = 6,
}

pub struct Event {
    pub message: String,
    pub priority: Priority,
    /// Campos extra; el nombre va sin el prefijo `HOSTINGCTL_`.
    pub fields: Vec<(&'static str, String)>,
}

impl Event {
    pub fn new(kind: &str, priority: Priority, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            priority,
            fields: vec![("EVENT", kind.to_string())],
        }
    }

    pub fn field(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.fields.push((name, value.into()));
        self
    }

    /// Entrada en el formato que `logger --journald` lee por stdin: una línea
    /// `CAMPO=valor` por campo. Un salto de línea en un valor partiría el
    /// campo, así que se reemplaza por espacio.
    pub fn journal_entry(&self) -> String {
        let clean = |value: &str| value.replace(['\r', '\n'], " ");
        let mut entry = format!(
            "MESSAGE={}\nPRIORITY={}\nSYSLOG_IDENTIFIER={IDENTIFIER}\n",
            clean(&self.message),
            self.priority as u8
        );
        for (name, value) in &self.fields {
            if valid_field_name(name) {
                entry.push_str(&format!("HOSTINGCTL_{name}={}\n", clean(value)));
            }
        }
        entry
    }
}

/// journald: mayúsculas, dígitos y `_`, sin empezar por `_` (reservados).
fn valid_field_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('_')
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

pub fn emit(event: &Event) {
    if cfg!(test) || !cfg!(target_os = "linux") {
        return;
    }
    let child = Command::new("logger")
        .arg("--journald")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(event.journal_entry().as_bytes());
    }
    let _ = child.wait();
}

/// Primera línea de un error, corta: el detalle completo ya está en la salida
/// del comando y en el historial de deploys.
pub fn short(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > 300 {
        format!("{}…", line.chars().take(300).collect::<String>())
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_carry_prefixed_fields_on_single_lines() {
        let event = Event::new("deploy", Priority::Error, "deploy x\npartial")
            .field("APP", "nubit/vinka")
            .field("bad-name", "ignored")
            .field("MESSAGE_EXTRA", "a\nb");
        assert_eq!(
            event.journal_entry(),
            "MESSAGE=deploy x partial\nPRIORITY=3\nSYSLOG_IDENTIFIER=hostingctl\n\
             HOSTINGCTL_EVENT=deploy\nHOSTINGCTL_APP=nubit/vinka\nHOSTINGCTL_MESSAGE_EXTRA=a b\n"
        );
    }

    #[test]
    fn short_keeps_the_first_line_and_caps_it() {
        assert_eq!(short("boom\nstack"), "boom");
        assert_eq!(short(&"x".repeat(400)).chars().count(), 301);
    }
}
