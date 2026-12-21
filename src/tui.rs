#![allow(clippy::collapsible_if)]

mod selection;

use std::{
    fs, io,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    sync::mpsc,
};

use color_eyre::eyre::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Tabs},
};

use std::collections::HashMap;

use crate::{
    backup, caddy,
    config::Config,
    db, docker, doctor, envfile, offsite, schedule, ssh, stack,
    store::{
        App as HostingApp, Client, DatabaseGrant, DbServer, DomainAlias, SshKey, SshUser, Stack,
        Store,
    },
    wp,
};

// ── System info ───────────────────────────────────────────────────────────────

#[derive(Default, Clone)]
struct SysInfo {
    hostname: String,
    primary_ip: String,
    cpu_usage_pct: f32,
    ram_used: u64,
    ram_total: u64,
    disk_used: u64,
    disk_total: u64,
    load_avg: String,
}

fn load_sys_info() -> SysInfo {
    use sysinfo::{Disks, System};
    let mut sys = System::new();
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    let hostname = System::host_name().unwrap_or_else(|| "unknown".to_string());
    let cpu_usage = sys.global_cpu_usage();
    let ram_used = sys.used_memory();
    let ram_total = sys.total_memory();
    let disks = Disks::new_with_refreshed_list();
    let (disk_used, disk_total) = disks
        .iter()
        .find(|d| d.mount_point() == std::path::Path::new("/"))
        .map(|d| (d.total_space() - d.available_space(), d.total_space()))
        .unwrap_or((0, 0));
    let load = System::load_average();
    let load_avg = format!("{:.2} {:.2} {:.2}", load.one, load.five, load.fifteen);
    let primary_ip = std::net::UdpSocket::bind("0.0.0.0:0")
        .ok()
        .and_then(|s| {
            s.connect("8.8.8.8:80").ok()?;
            s.local_addr().ok()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    SysInfo {
        hostname,
        primary_ip,
        cpu_usage_pct: cpu_usage,
        ram_used,
        ram_total,
        disk_used,
        disk_total,
        load_avg,
    }
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

fn pct_bar(used: u64, total: u64, width: usize) -> (String, Color) {
    let pct = if total == 0 {
        0.0
    } else {
        used as f64 / total as f64 * 100.0
    };
    let filled = (pct / 100.0 * width as f64).round() as usize;
    let bar = format!(
        "[{}{}] {:.0}%",
        "█".repeat(filled.min(width)),
        "░".repeat(width.saturating_sub(filled)),
        pct
    );
    let color = if pct >= 90.0 {
        Color::Red
    } else if pct >= 75.0 {
        Color::Yellow
    } else {
        Color::Green
    };
    (bar, color)
}

// ── Tabs ──────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Dashboard,
    Clients,
    Apps,
    Databases,
    Backups,
    Ssh,
    Stacks,
}

impl ActiveTab {
    fn index(self) -> usize {
        match self {
            Self::Dashboard => 0,
            Self::Clients => 1,
            Self::Apps => 2,
            Self::Databases => 3,
            Self::Backups => 4,
            Self::Ssh => 5,
            Self::Stacks => 6,
        }
    }
    fn from_index(i: usize) -> Self {
        match i {
            1 => Self::Clients,
            2 => Self::Apps,
            3 => Self::Databases,
            4 => Self::Backups,
            5 => Self::Ssh,
            6 => Self::Stacks,
            _ => Self::Dashboard,
        }
    }
    fn next(self) -> Self {
        Self::from_index((self.index() + 1) % 7)
    }
    fn prev(self) -> Self {
        Self::from_index((self.index() + 6) % 7)
    }
}

// ── SSH tab focus ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SshFocus {
    #[default]
    Users,
    Keys,
}

// ── Apps tab focus ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum AppFocus {
    #[default]
    Apps,
    Aliases,
}

// ── DB tab focus ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum DbFocus {
    #[default]
    Servers,
    Grants,
}

// ── Form / Modal ──────────────────────────────────────────────────────────────

#[derive(Default, Clone)]
struct Input {
    pub value: String,
}

impl Input {
    fn push(&mut self, c: char) {
        self.value.push(c);
    }
    fn pop(&mut self) {
        self.value.pop();
    }
}

struct FormField {
    label: &'static str,
    input: Input,
    required: bool,
    placeholder: &'static str,
    options: Vec<String>,
    /// Se muestra enmascarado (claves, contraseñas).
    secret: bool,
}

impl FormField {
    fn req(label: &'static str, placeholder: &'static str) -> Self {
        Self {
            label,
            input: Input::default(),
            required: true,
            placeholder,
            options: vec![],
            secret: false,
        }
    }
    fn opt(label: &'static str, placeholder: &'static str) -> Self {
        Self {
            label,
            input: Input::default(),
            required: false,
            placeholder,
            options: vec![],
            secret: false,
        }
    }
    fn prefill(mut self, v: &str) -> Self {
        self.input.value = v.to_string();
        self
    }
    fn select(label: &'static str, options: Vec<String>) -> Self {
        let value = options.first().cloned().unwrap_or_default();
        Self {
            label,
            input: Input { value },
            required: true,
            placeholder: "",
            options,
            secret: false,
        }
    }
    fn secret(mut self) -> Self {
        self.secret = true;
        self
    }
    fn is_selector(&self) -> bool {
        !self.options.is_empty()
    }
    fn cycle_next(&mut self) {
        if self.options.is_empty() {
            return;
        }
        let idx = self
            .options
            .iter()
            .position(|o| *o == self.input.value)
            .unwrap_or(0);
        self.input.value = self.options[(idx + 1) % self.options.len()].clone();
    }
    fn cycle_prev(&mut self) {
        if self.options.is_empty() {
            return;
        }
        let len = self.options.len();
        let idx = self
            .options
            .iter()
            .position(|o| *o == self.input.value)
            .unwrap_or(0);
        self.input.value = self.options[(idx + len - 1) % len].clone();
    }
}

#[derive(Clone, Copy)]
enum FormKind {
    AddClient,
    AddApp,
    AddDbServer,
    Provision,
    Backup,
    ResetPassword,
    ReassignGrant,
    EditClient,
    EditApp,
    AddSshUser,
    AddSshKey,
    EditSshUser,
    AddAlias,
    WpStart,
    WpMigration,
    EnvVar,
    AddStack,
    StackVar,
    StackSecret,
    OffsiteStorage,
}

#[derive(Clone, Copy)]
enum ConfirmKind {
    DeleteClient,
    DeleteApp,
    RestoreBackup,
    CaddyApply,
    DeleteSshUser,
    DeleteSshKey,
    DeleteAlias,
    EnvUnset,
    EnvApply,
    StackUnset,
    StackApply,
    StackForget,
}

enum Modal {
    None,
    Form {
        title: &'static str,
        fields: Vec<FormField>,
        focus: usize,
        kind: FormKind,
        error: Option<String>,
        /// ID de la entidad al editar (vacío al crear)
        payload: String,
    },
    Confirm {
        message: String,
        kind: ConfirmKind,
        payload: String,
    },
    Result {
        title: String,
        lines: Vec<String>,
    },
    Job(JobModal),
    Logs(LogsModal),
    Shell(Box<ShellModal>),
    Env(Box<EnvModal>),
    Stack(Box<StackModal>),
}

enum JobEvent {
    Line(String),
    Done {
        success: bool,
        title: String,
        lines: Vec<String>,
    },
}

struct JobModal {
    title: String,
    lines: Vec<String>,
    done: bool,
    success: bool,
    rx: mpsc::Receiver<JobEvent>,
}

/// Variables de entorno de una app: el archivo de la app y uno por rol.
struct EnvModal {
    app: HostingApp,
    targets: Vec<envfile::Target>,
    idx: usize,
    vars: Vec<(String, String)>,
    warnings: Vec<String>,
    table: TableState,
    reveal: bool,
    sync: Vec<(bool, String)>,
    message: Option<String>,
}

impl EnvModal {
    fn target(&self) -> &envfile::Target {
        &self.targets[self.idx]
    }

    fn reload_file(&mut self) {
        match envfile::load(&self.target().path) {
            Ok(file) => {
                self.vars = file.vars();
                self.warnings = file.warnings();
            }
            Err(e) => {
                self.vars.clear();
                self.warnings = vec![format!("{e:#}")];
            }
        }
        self.sync = envfile::sync_lines(self.target());
        let len = self.vars.len();
        match self.table.selected() {
            _ if len == 0 => self.table.select(None),
            Some(i) if i >= len => self.table.select(Some(len - 1)),
            None => self.table.select(Some(0)),
            _ => {}
        }
    }

    fn selected_var(&self) -> Option<&(String, String)> {
        self.table.selected().and_then(|i| self.vars.get(i))
    }

    /// `cliente␟app␟rol␟clave` para formularios y confirmaciones.
    fn payload(&self, key: &str) -> String {
        [
            self.app.client_slug.as_str(),
            self.app.slug.as_str(),
            self.target().role.as_deref().unwrap_or(""),
            key,
        ]
        .join("\u{1f}")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StackView {
    Vars,
    Secrets,
    Services,
}

/// Una fila de la ventana de un stack: variable del `.env` o del yml, o secreto.
struct StackRow {
    key: String,
    /// `None`: el yml la usa y el `.env` no la tiene, o el secreto no tiene archivo.
    value: Option<String>,
    used_by: String,
    note: &'static str,
}

/// `.env`, secretos y servicios de un stack de compose.
struct StackModal {
    stack: Stack,
    view: StackView,
    rows: Vec<StackRow>,
    services: Vec<(bool, String)>,
    pending: Vec<String>,
    problems: Vec<String>,
    warnings: Vec<String>,
    model: Option<stack::Model>,
    env: stack::DotEnv,
    table: TableState,
    reveal: bool,
    message: Option<String>,
}

impl StackModal {
    fn open(stack: Stack, view: StackView, message: Option<String>) -> Self {
        let mut modal = Self {
            stack,
            view,
            rows: Vec::new(),
            services: Vec::new(),
            pending: Vec::new(),
            problems: Vec::new(),
            warnings: Vec::new(),
            model: None,
            env: stack::DotEnv::default(),
            table: TableState::default(),
            reveal: false,
            message,
        };
        modal.load();
        modal
    }

    /// Relee `.env`, yml (vía compose) y contenedores.
    fn load(&mut self) {
        self.problems.clear();
        self.env = match stack::load_env(&stack::env_path(&self.stack)) {
            Ok(env) => env,
            Err(e) => {
                self.problems.push(format!("{e:#}"));
                stack::DotEnv::default()
            }
        };
        self.warnings = self.env.warnings();
        self.model = match stack::model(&self.stack) {
            Ok(m) => Some(m),
            Err(e) => {
                self.problems.push(format!("{e:#}"));
                None
            }
        };
        match stack::validate(&self.stack) {
            Ok(w) => self.warnings.extend(w),
            Err(e) => self.problems.push(format!("{e:#}")),
        }
        match stack::status(&self.stack) {
            Ok(states) => {
                self.pending = states
                    .iter()
                    .filter(|s| s.is_pending())
                    .map(|s| s.service.clone())
                    .collect();
                self.services = states.iter().map(|s| s.line()).collect();
            }
            Err(e) => {
                self.pending.clear();
                self.services = vec![(false, format!("{e:#}"))];
            }
        }
        self.rebuild_rows();
    }

    fn rebuild_rows(&mut self) {
        self.rows = match self.view {
            StackView::Vars => stack_var_rows(&self.env, self.model.as_ref()),
            StackView::Secrets => self
                .model
                .as_ref()
                .map(|m| {
                    m.secrets
                        .iter()
                        .map(|s| {
                            let value = stack::read_secret(&s.file).ok().flatten();
                            StackRow {
                                key: s.name.clone(),
                                note: if value.is_none() { "falta archivo" } else { "" },
                                value,
                                used_by: s.services.join(", "),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
            StackView::Services => Vec::new(),
        };
        let len = self.rows.len();
        match self.table.selected() {
            _ if len == 0 => self.table.select(None),
            Some(i) if i >= len => self.table.select(Some(len - 1)),
            None => self.table.select(Some(0)),
            _ => {}
        }
    }

    fn selected(&self) -> Option<&StackRow> {
        self.table.selected().and_then(|i| self.rows.get(i))
    }

    fn payload(&self, key: &str) -> String {
        format!("{}\u{1f}{key}", self.stack.name)
    }
}

/// Las variables del `.env` (con quién las usa) y, al final, las que el yml usa
/// y el `.env` no tiene.
fn stack_var_rows(env: &stack::DotEnv, model: Option<&stack::Model>) -> Vec<StackRow> {
    let unused = model.map(|m| m.unused(env)).unwrap_or_default();
    let mut rows: Vec<StackRow> = env
        .vars()
        .into_iter()
        .map(|(key, value)| StackRow {
            used_by: model.map(|m| m.used_by(&key)).unwrap_or_default(),
            note: if unused.contains(&key) { "sin uso" } else { "" },
            key,
            value: Some(value),
        })
        .collect();
    if let Some(model) = model {
        for (key, var) in &model.refs {
            if env.get(key).is_some() {
                continue;
            }
            rows.push(StackRow {
                key: key.clone(),
                value: None,
                used_by: model.used_by(key),
                note: if var.required {
                    "FALTA: compose no arranca"
                } else if var.needs_value {
                    "falta: queda vacía"
                } else {
                    "usa el default"
                },
            });
        }
    }
    rows
}

fn decode_stack_payload(payload: &str) -> (String, String) {
    let (name, key) = payload.split_once('\u{1f}').unwrap_or((payload, ""));
    (name.to_string(), key.to_string())
}

/// A qué ventana volver tras abrir el editor externo.
enum Reopen {
    Env(String),
    Stack(String),
}

struct EnvRef {
    client: String,
    slug: String,
    role: Option<String>,
    key: String,
}

fn decode_env_payload(payload: &str) -> EnvRef {
    let mut parts = payload.split('\u{1f}');
    let mut next = || parts.next().unwrap_or("").to_string();
    let client = next();
    let slug = next();
    let role = Some(next()).filter(|r| !r.is_empty());
    EnvRef {
        client,
        slug,
        role,
        key: next(),
    }
}

struct LogsModal {
    title: String,
    container: String,
    lines: Vec<String>,
    query: String,
    filter_active: bool,
    follow: bool,
    paused: bool,
    rx: mpsc::Receiver<String>,
    child: Option<std::process::Child>,
}

struct ShellModal {
    title: String,
    parser: vt100::Parser,
    rx: mpsc::Receiver<Vec<u8>>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    rows: u16,
    cols: u16,
}

// ── Backup entry ──────────────────────────────────────────────────────────────

#[derive(Clone)]
struct BackupEntry {
    server: String,
    database: String,
    filename: String,
    size_bytes: u64,
    path: PathBuf,
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn scan_backups(dir: &std::path::Path) -> Vec<BackupEntry> {
    backup::list_backups(dir, None, None)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|path| {
            let meta = fs::metadata(&path).ok()?;
            let filename = path.file_name()?.to_str()?.to_string();
            let rel = path.strip_prefix(dir).ok()?;
            let mut parts = rel.components();
            let server = parts.next()?.as_os_str().to_str()?.to_string();
            let database = parts.next()?.as_os_str().to_str()?.to_string();
            Some(BackupEntry {
                server,
                database,
                filename,
                size_bytes: meta.len(),
                path,
            })
        })
        .collect()
}

// ── State ─────────────────────────────────────────────────────────────────────

struct TuiState {
    tab: ActiveTab,
    clients: Vec<Client>,
    apps: Vec<HostingApp>,
    aliases: Vec<DomainAlias>,
    db_servers: Vec<DbServer>,
    grants: Vec<DatabaseGrant>,
    backups: Vec<BackupEntry>,
    ssh_users: Vec<SshUser>,
    ssh_keys: Vec<SshKey>,
    doctor_checks: Vec<doctor::Check>,
    doctor_loaded: bool,
    sys_info: SysInfo,
    last_sys_refresh: std::time::Instant,
    clients_table: TableState,
    apps_table: TableState,
    aliases_table: TableState,
    db_table: TableState,
    grants_table: TableState,
    backups_table: TableState,
    ssh_users_table: TableState,
    ssh_keys_table: TableState,
    db_focus: DbFocus,
    app_focus: AppFocus,
    ssh_focus: SshFocus,
    /// app_id → estado del contenedor Docker ("running", "exited", ...)
    container_status: HashMap<String, String>,
    /// Query de filtro activo (vacío = sin filtro)
    filter_query: String,
    filter_active: bool,
    status: String,
    modal: Modal,
    /// Argumentos de `hostingctl env edit` a correr fuera de la TUI (editor externo).
    editor_request: Option<(Vec<String>, Reopen)>,
    stacks: Vec<Stack>,
    stacks_table: TableState,
    /// Respaldo fuera del servidor (`[offsite]` de config.toml) y si su timer está activo.
    offsite: Option<offsite::OffsiteConfig>,
    offsite_timer: bool,
    /// Resultado del último respaldo real (`offsite-status.toml`).
    offsite_last: offsite::LastRun,
}

impl TuiState {
    fn load(store: &Store, cfg: &Config) -> Result<Self> {
        let doctor_checks = doctor::run(cfg, store).unwrap_or_default();
        let apps = store.list_apps()?;
        let mut s = Self {
            tab: ActiveTab::Dashboard,
            clients: store.list_clients()?,
            aliases: store.list_domain_aliases()?,
            db_servers: store.list_db_servers()?,
            grants: store.list_database_grants()?,
            backups: scan_backups(&cfg.backups_root()),
            ssh_users: store.list_ssh_users()?,
            ssh_keys: store.list_ssh_keys()?,
            doctor_checks,
            doctor_loaded: true,
            sys_info: load_sys_info(),
            last_sys_refresh: std::time::Instant::now(),
            clients_table: TableState::default(),
            apps_table: TableState::default(),
            aliases_table: TableState::default(),
            db_table: TableState::default(),
            grants_table: TableState::default(),
            backups_table: TableState::default(),
            ssh_users_table: TableState::default(),
            ssh_keys_table: TableState::default(),
            db_focus: DbFocus::Servers,
            app_focus: AppFocus::Apps,
            ssh_focus: SshFocus::Users,
            container_status: HashMap::new(),
            filter_query: String::new(),
            filter_active: false,
            status: String::new(),
            modal: Modal::None,
            editor_request: None,
            stacks: store.list_stacks()?,
            stacks_table: TableState::default(),
            offsite: cfg.offsite.clone(),
            offsite_timer: offsite_timer_enabled(),
            offsite_last: offsite::LastRun::load(&cfg.data_dir),
            apps,
        };
        s.refresh_container_status();
        Ok(s)
    }

    fn reload(&mut self, store: &Store, cfg: &Config) -> Result<()> {
        self.clients = store.list_clients()?;
        self.apps = store.list_apps()?;
        self.aliases = store.list_domain_aliases()?;
        self.db_servers = store.list_db_servers()?;
        self.grants = store.list_database_grants()?;
        self.backups = scan_backups(&cfg.backups_root());
        self.ssh_users = store.list_ssh_users()?;
        self.ssh_keys = store.list_ssh_keys()?;
        self.stacks = store.list_stacks()?;
        self.doctor_checks = doctor::run(cfg, store).unwrap_or_default();
        self.doctor_loaded = true;
        self.sys_info = load_sys_info();
        self.last_sys_refresh = std::time::Instant::now();
        self.refresh_container_status();
        self.refresh_offsite();
        Ok(())
    }

    /// Relee `[offsite]` del disco: `backup init` (un proceso aparte) guarda la contraseña.
    fn refresh_offsite(&mut self) {
        if let Ok(cfg) = Config::load_or_create() {
            self.offsite_last = offsite::LastRun::load(&cfg.data_dir);
            self.offsite = cfg.offsite;
        }
        self.offsite_timer = offsite_timer_enabled();
    }

    fn open_offsite_storage(&mut self) {
        let current = self.offsite.clone().unwrap_or_default();
        let host = sysinfo::System::host_name().unwrap_or_default();
        let prefix = if current.prefix.is_empty() {
            host
        } else {
            current.prefix.clone()
        };
        let mut kind = FormField::select("Tipo", vec!["s3".into(), "local".into()]);
        kind.input.value = current.kind.as_str().to_string();
        let mut style =
            FormField::select("Direcciones", vec![PATH_STYLE.into(), VIRTUAL_HOST.into()]);
        style.input.value = if current.path_style {
            PATH_STYLE
        } else {
            VIRTUAL_HOST
        }
        .to_string();
        let secret_hint = if current.secret_access_key.is_empty() {
            "la secret key del bucket"
        } else {
            "vacío: se mantiene la guardada"
        };
        self.modal = Modal::Form {
            title: " Almacenamiento de respaldos (S3: Wasabi, SeaweedFS…) ",
            fields: vec![
                kind,
                FormField::opt("Endpoint", "https://s3.us-central-1.wasabisys.com")
                    .prefill(&current.endpoint),
                FormField::opt("Región", "us-central-1").prefill(&current.region),
                FormField::opt("Bucket", "nubit-backups").prefill(&current.bucket),
                FormField::opt("Prefijo (carpeta en el bucket)", "nombre del servidor")
                    .prefill(&prefix),
                FormField::opt("Access key", "").prefill(&current.access_key_id),
                FormField::opt("Secret key", secret_hint).secret(),
                style,
                FormField::opt("Carpeta (tipo local)", "/mnt/backups/hostingctl")
                    .prefill(&current.local_path),
                FormField::req(
                    "Carpetas a respaldar",
                    "/var/vmail, /var/www, /etc, /var/backups/hostingctl",
                )
                .prefill(&current.paths.join(", ")),
                FormField::opt("Excluir", "xapian-indexes, *.tmp")
                    .prefill(&current.excludes.join(", ")),
                FormField::req("Retención diarios/semanales/mensuales", "7/4/6").prefill(&format!(
                    "{}/{}/{}",
                    current.keep_daily, current.keep_weekly, current.keep_monthly
                )),
                FormField::req("Tope de subida MB/s (0 = sin tope)", "20")
                    .prefill(&current.upload_limit_mb.to_string()),
                FormField::opt("Antes de respaldar (comando)", PRE_COMMAND_HINT)
                    .prefill(&current.pre_command),
            ],
            focus: 0,
            kind: FormKind::OffsiteStorage,
            error: None,
            payload: String::new(),
        };
    }

    fn switch_tab(&mut self, tab: ActiveTab) {
        self.tab = tab;
        self.status.clear();
        self.filter_query.clear();
        self.filter_active = false;
    }

    /// Actualiza el estado de contenedores Docker parseando el upstream de cada app.
    fn refresh_container_status(&mut self) {
        self.container_status.clear();
        for app in &self.apps {
            let Some(host) = docker::app_container(&app.upstream) else {
                continue;
            };
            if let Ok(out) = std::process::Command::new("docker")
                .args(["inspect", "--format", "{{.State.Status}}", &host])
                .output()
            {
                if out.status.success() {
                    let status = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    self.container_status.insert(app.id.clone(), status);
                }
            }
        }
    }

    // ── Filtered views (aplica filter_query) ─────────────────────────────

    fn filtered_clients(&self) -> Vec<&Client> {
        let q = self.filter_query.to_lowercase();
        self.clients
            .iter()
            .filter(|c| {
                q.is_empty()
                    || c.slug.to_lowercase().contains(&q)
                    || c.name.to_lowercase().contains(&q)
                    || c.email.as_deref().unwrap_or("").to_lowercase().contains(&q)
                    || c.notes.as_deref().unwrap_or("").to_lowercase().contains(&q)
            })
            .collect()
    }

    fn selected_client(&self) -> Option<&Client> {
        let clients = self.filtered_clients();
        selection::selected(&clients, self.clients_table.selected())
    }

    fn filtered_apps_view(&self) -> Vec<&HostingApp> {
        let q = self.filter_query.to_lowercase();
        self.apps
            .iter()
            .filter(|a| {
                q.is_empty()
                    || a.client_slug.to_lowercase().contains(&q)
                    || a.slug.to_lowercase().contains(&q)
                    || a.domain.to_lowercase().contains(&q)
                    || a.upstream.to_lowercase().contains(&q)
                    || a.notes.as_deref().unwrap_or("").to_lowercase().contains(&q)
            })
            .collect()
    }

    fn filtered_ssh_users_view(&self) -> Vec<&SshUser> {
        let q = self.filter_query.to_lowercase();
        self.ssh_users
            .iter()
            .filter(|u| {
                q.is_empty()
                    || u.username.to_lowercase().contains(&q)
                    || u.client_slug.to_lowercase().contains(&q)
                    || u.app_slug
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&q)
            })
            .collect()
    }

    fn nav_down(&mut self) {
        match (self.tab, self.db_focus) {
            (ActiveTab::Clients, _) => {
                let len = self.filtered_clients().len();
                nav_down(&mut self.clients_table, len);
            }
            (ActiveTab::Stacks, _) => nav_down(&mut self.stacks_table, self.stacks.len()),
            (ActiveTab::Apps, _) => match self.app_focus {
                AppFocus::Apps => {
                    let len = self.filtered_apps_view().len();
                    nav_down(&mut self.apps_table, len);
                }
                AppFocus::Aliases => {
                    let len = self.filtered_aliases().len();
                    nav_down(&mut self.aliases_table, len);
                }
            },
            (ActiveTab::Databases, DbFocus::Servers) => {
                nav_down(&mut self.db_table, self.db_servers.len())
            }
            (ActiveTab::Databases, DbFocus::Grants) => {
                let len = self.filtered_grants().len();
                nav_down(&mut self.grants_table, len);
            }
            (ActiveTab::Backups, _) => nav_down(&mut self.backups_table, self.backups.len()),
            (ActiveTab::Ssh, _) => match self.ssh_focus {
                SshFocus::Users => {
                    let len = self.filtered_ssh_users_view().len();
                    nav_down(&mut self.ssh_users_table, len);
                }
                SshFocus::Keys => {
                    let len = self.filtered_ssh_keys().len();
                    nav_down(&mut self.ssh_keys_table, len);
                }
            },
            _ => {}
        }
    }

    fn nav_up(&mut self) {
        match (self.tab, self.db_focus) {
            (ActiveTab::Clients, _) => {
                let len = self.filtered_clients().len();
                nav_up(&mut self.clients_table, len);
            }
            (ActiveTab::Stacks, _) => nav_up(&mut self.stacks_table, self.stacks.len()),
            (ActiveTab::Apps, _) => match self.app_focus {
                AppFocus::Apps => {
                    let len = self.filtered_apps_view().len();
                    nav_up(&mut self.apps_table, len);
                }
                AppFocus::Aliases => {
                    let len = self.filtered_aliases().len();
                    nav_up(&mut self.aliases_table, len);
                }
            },
            (ActiveTab::Databases, DbFocus::Servers) => {
                nav_up(&mut self.db_table, self.db_servers.len())
            }
            (ActiveTab::Databases, DbFocus::Grants) => {
                let len = self.filtered_grants().len();
                nav_up(&mut self.grants_table, len);
            }
            (ActiveTab::Backups, _) => nav_up(&mut self.backups_table, self.backups.len()),
            (ActiveTab::Ssh, _) => match self.ssh_focus {
                SshFocus::Users => {
                    let len = self.filtered_ssh_users_view().len();
                    nav_up(&mut self.ssh_users_table, len);
                }
                SshFocus::Keys => {
                    let len = self.filtered_ssh_keys().len();
                    nav_up(&mut self.ssh_keys_table, len);
                }
            },
            _ => {}
        }
    }

    fn filtered_grants(&self) -> Vec<&DatabaseGrant> {
        let selected = self
            .db_table
            .selected()
            .and_then(|i| self.db_servers.get(i))
            .map(|s| s.name.clone());
        self.grants
            .iter()
            .filter(|g| {
                selected
                    .as_deref()
                    .map(|n| g.server_name == n)
                    .unwrap_or(true)
            })
            .collect()
    }

    fn filtered_ssh_keys(&self) -> Vec<&SshKey> {
        let selected_user_id = self
            .ssh_users_table
            .selected()
            .and_then(|i| self.ssh_users.get(i))
            .map(|u| u.id.clone());
        self.ssh_keys
            .iter()
            .filter(|k| {
                selected_user_id
                    .as_deref()
                    .map(|id| k.user_id == id)
                    .unwrap_or(false)
            })
            .collect()
    }

    fn selected_ssh_user(&self) -> Option<&SshUser> {
        let users = self.filtered_ssh_users_view();
        selection::selected(&users, self.ssh_users_table.selected())
    }

    /// Recalcula las opciones del selector "App" basándose en el valor actual del campo Cliente.
    /// basándose en el valor actual del campo Cliente (campo 0).
    fn refresh_ssh_app_options(&mut self) {
        let is_ssh_user_form = if let Modal::Form { kind, .. } = &self.modal {
            matches!(
                kind,
                FormKind::AddSshUser | FormKind::EditSshUser | FormKind::ReassignGrant
            )
        } else {
            false
        };
        if !is_ssh_user_form {
            return;
        }

        let client_slug = if let Modal::Form { fields, .. } = &self.modal {
            fields
                .first()
                .map(|f| f.input.value.clone())
                .unwrap_or_default()
        } else {
            return;
        };

        let mut new_opts = vec!["(ninguna)".to_string()];
        new_opts.extend(
            self.apps
                .iter()
                .filter(|a| a.client_slug == client_slug)
                .map(|a| a.slug.clone()),
        );

        if let Modal::Form { fields, .. } = &mut self.modal {
            if let Some(app_field) = fields.last_mut() {
                if app_field.is_selector() {
                    let current = app_field.input.value.clone();
                    app_field.options = new_opts.clone();
                    if !new_opts.contains(&current) {
                        app_field.input.value = new_opts.first().cloned().unwrap_or_default();
                    }
                }
            }
        }
    }

    fn filtered_aliases(&self) -> Vec<&DomainAlias> {
        let selected_app_id = self
            .apps_table
            .selected()
            .and_then(|i| self.apps.get(i))
            .map(|a| a.id.clone());
        self.aliases
            .iter()
            .filter(|al| {
                selected_app_id
                    .as_deref()
                    .map(|id| al.app_id == id)
                    .unwrap_or(false)
            })
            .collect()
    }

    fn selected_app(&self) -> Option<&HostingApp> {
        let apps = self.filtered_apps_view();
        selection::selected(&apps, self.apps_table.selected())
    }

    fn selected_server(&self) -> Option<&DbServer> {
        self.db_table
            .selected()
            .and_then(|i| self.db_servers.get(i))
    }

    fn server_options(&self) -> Vec<String> {
        self.db_servers.iter().map(|s| s.name.clone()).collect()
    }

    fn client_options(&self) -> Vec<String> {
        self.clients.iter().map(|c| c.slug.clone()).collect()
    }

    /// Opciones de app para un cliente: "(ninguna)" + slugs filtrados.
    fn app_options_for_client(&self, client_slug: &str) -> Vec<String> {
        let mut opts = vec!["(ninguna)".to_string()];
        opts.extend(
            self.apps
                .iter()
                .filter(|a| a.client_slug == client_slug)
                .map(|a| a.slug.clone()),
        );
        opts
    }

    fn open_add(&mut self) {
        let server_opts = self.server_options();
        let client_opts = self.client_options();
        let prefill_server = self
            .selected_server()
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let prefill_client = self
            .selected_client()
            .map(|c| c.slug.clone())
            .unwrap_or_default();

        match self.tab {
            ActiveTab::Clients => {
                self.modal = Modal::Form {
                    title: " Agregar Cliente ",
                    fields: vec![
                        FormField::req("Slug", "ej: acme-corp"),
                        FormField::req("Nombre", "ej: Acme Corp"),
                        FormField::opt("Email", "ej: ops@acme.com"),
                    ],
                    focus: 0,
                    kind: FormKind::AddClient,
                    error: None,
                    payload: String::new(),
                };
            }
            ActiveTab::Apps => {
                let prefill = if prefill_client.is_empty() {
                    "".to_string()
                } else {
                    prefill_client
                };
                match self.app_focus {
                    AppFocus::Apps => {
                        let mut client_field = if client_opts.is_empty() {
                            FormField::req("Cliente (slug)", "ej: acme-corp")
                        } else {
                            FormField::select("Cliente", client_opts)
                        };
                        if !prefill.is_empty() {
                            client_field = client_field.prefill(&prefill);
                        }
                        self.modal = Modal::Form {
                            title: " Agregar App ",
                            fields: vec![
                                client_field,
                                FormField::req("App slug", "ej: web"),
                                FormField::req("Dominio", "ej: acme.nubit.site"),
                                FormField::req("Upstream", "ej: container:8080"),
                            ],
                            focus: 0,
                            kind: FormKind::AddApp,
                            error: None,
                            payload: String::new(),
                        };
                    }
                    AppFocus::Aliases => {
                        if let Some(app) = self.selected_app() {
                            let app_id = app.id.clone();
                            let app_name = format!("{}/{}", app.client_slug, app.slug);
                            self.modal = Modal::Form {
                                title: " Agregar Dominio Alias ",
                                fields: vec![FormField::req(
                                    "Dominio",
                                    "ej: marriott.tttracking.com",
                                )],
                                focus: 0,
                                kind: FormKind::AddAlias,
                                error: None,
                                payload: app_id,
                            };
                            self.status = format!("agregando alias para {app_name}");
                        } else {
                            self.status =
                                "Selecciona una app primero (↑↓ en panel superior)".to_string();
                        }
                    }
                }
            }
            ActiveTab::Databases => {
                self.modal = Modal::Form {
                    title: " Agregar DB Server ",
                    fields: vec![
                        FormField::req("Nombre", "ej: mariadb"),
                        FormField::select("Kind", vec!["mariadb".to_string(), "mssql".to_string()]),
                        FormField::req("Host", "127.0.0.1").prefill("127.0.0.1"),
                        FormField::req("Port", "3306").prefill("3306"),
                    ],
                    focus: 0,
                    kind: FormKind::AddDbServer,
                    error: None,
                    payload: String::new(),
                };
            }
            ActiveTab::Backups => {
                let server_field = if server_opts.is_empty() {
                    FormField::req("DB Server", "ej: mariadb").prefill(&prefill_server)
                } else {
                    let mut f = FormField::select("DB Server", server_opts);
                    if !prefill_server.is_empty() {
                        f = f.prefill(&prefill_server);
                    }
                    f
                };
                self.modal = Modal::Form {
                    title: " Nuevo Backup ",
                    fields: vec![
                        server_field,
                        FormField::req("Database", "ej: acme_web_prod"),
                    ],
                    focus: 0,
                    kind: FormKind::Backup,
                    error: None,
                    payload: String::new(),
                };
            }
            ActiveTab::Ssh => {
                let shell_opts = ssh::SHELLS.iter().map(|s| s.to_string()).collect();
                match self.ssh_focus {
                    SshFocus::Users => {
                        let mut client_field = if client_opts.is_empty() {
                            FormField::req("Cliente", "ej: acme-corp")
                        } else {
                            FormField::select("Cliente", client_opts.clone())
                        };
                        if !prefill_client.is_empty() {
                            client_field = client_field.prefill(&prefill_client);
                        }
                        let app_opts = self.app_options_for_client(if prefill_client.is_empty() {
                            client_opts.first().map(String::as_str).unwrap_or("")
                        } else {
                            &prefill_client
                        });
                        self.modal = Modal::Form {
                            title: " Agregar Usuario SSH ",
                            fields: vec![
                                client_field,
                                FormField::req("Username", "ej: acme-deploy"),
                                FormField::select("Shell", shell_opts),
                                FormField::opt("Home Dir", "vacío = /home/{username}"),
                                FormField::select("App (opcional)", app_opts),
                            ],
                            focus: 0,
                            kind: FormKind::AddSshUser,
                            error: None,
                            payload: String::new(),
                        };
                    }
                    SshFocus::Keys => {
                        if let Some(user) = self.selected_ssh_user() {
                            let user_id = user.id.clone();
                            self.modal = Modal::Form {
                                title: " Agregar Clave SSH ",
                                fields: vec![
                                    FormField::req("Etiqueta", "ej: laptop, trabajo"),
                                    FormField::req("Clave pública", "ssh-ed25519 AAAA..."),
                                ],
                                focus: 0,
                                kind: FormKind::AddSshKey,
                                error: None,
                                payload: user_id,
                            };
                        } else {
                            self.status =
                                "Selecciona un usuario primero (↑↓ en panel superior)".to_string();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn open_provision(&mut self) {
        let server_opts = self.server_options();
        let client_opts = self.client_options();
        let prefill_server = self
            .selected_server()
            .map(|s| s.name.clone())
            .unwrap_or_default();

        let server_field = if server_opts.is_empty() {
            FormField::req("DB Server", "ej: mariadb").prefill(&prefill_server)
        } else {
            let mut f = FormField::select("DB Server", server_opts);
            if !prefill_server.is_empty() {
                f = f.prefill(&prefill_server);
            }
            f
        };
        let client_field = if client_opts.is_empty() {
            FormField::req("Cliente (slug)", "ej: acme-corp")
        } else {
            FormField::select("Cliente", client_opts)
        };

        self.modal = Modal::Form {
            title: " Provisionar DB ",
            fields: vec![
                server_field,
                client_field,
                FormField::req("App (slug)", "ej: web"),
                FormField::select(
                    "Env",
                    vec!["prod".to_string(), "staging".to_string(), "dev".to_string()],
                ),
                FormField::opt("Password", "vacío = auto-generar"),
            ],
            focus: 0,
            kind: FormKind::Provision,
            error: None,
            payload: String::new(),
        };
    }

    fn open_wp_provision(&mut self) {
        let server_opts = self.server_options();
        let client_opts = self.client_options();
        let prefill_client = self
            .selected_app()
            .map(|a| a.client_slug.clone())
            .or_else(|| self.selected_client().map(|c| c.slug.clone()))
            .unwrap_or_default();
        let prefill_server = self
            .selected_server()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| server_opts.first().cloned().unwrap_or_default());

        let mut client_field = if client_opts.is_empty() {
            FormField::req("Cliente", "ej: acme-corp")
        } else {
            FormField::select("Cliente", client_opts)
        };
        if !prefill_client.is_empty() {
            client_field = client_field.prefill(&prefill_client);
        }

        let mut server_field = if server_opts.is_empty() {
            FormField::req("DB Server", "ej: mariadb")
        } else {
            FormField::select("DB Server", server_opts)
        };
        if !prefill_server.is_empty() {
            server_field = server_field.prefill(&prefill_server);
        }

        self.modal = Modal::Form {
            title: " Provisionar WordPress ",
            fields: vec![
                client_field,
                FormField::req("App slug", "ej: web"),
                FormField::req("Dominio", "ej: cliente.com"),
                server_field,
                FormField::select("Mode", vec!["fresh".to_string(), "existing".to_string()]),
            ],
            focus: 0,
            kind: FormKind::WpStart,
            error: None,
            payload: String::new(),
        };
    }

    fn open_reset_password(&mut self) {
        let grants = self.filtered_grants();
        let grant = self
            .grants_table
            .selected()
            .and_then(|i| grants.get(i))
            .copied();
        if let Some(grant) = grant {
            let server_opts = self.server_options();
            let server_field = if server_opts.is_empty() {
                FormField::req("DB Server", "ej: mariadb").prefill(&grant.server_name)
            } else {
                FormField::select("DB Server", server_opts).prefill(&grant.server_name)
            };
            self.modal = Modal::Form {
                title: " Reset Password ",
                fields: vec![
                    server_field,
                    FormField::req("Usuario", "username").prefill(&grant.username),
                    FormField::req("Host", "%").prefill(&grant.host),
                    FormField::opt("Password", "vacío = auto-generar"),
                ],
                focus: 0,
                kind: FormKind::ResetPassword,
                error: None,
                payload: String::new(),
            };
        } else {
            self.status = "Selecciona un grant en la tabla inferior primero".to_string();
        }
    }

    fn open_reassign_grant(&mut self) {
        let grants = self.filtered_grants();
        let grant = self
            .grants_table
            .selected()
            .and_then(|i| grants.get(i))
            .copied();
        if let Some(grant) = grant {
            let client_opts = self.client_options();
            let mut client_field = if client_opts.is_empty() {
                FormField::req("Cliente", "ej: acme-corp")
            } else {
                FormField::select("Cliente", client_opts)
            };
            client_field = client_field.prefill(&grant.client_slug);
            let mut app_field = FormField::select(
                "App (opcional)",
                self.app_options_for_client(&grant.client_slug),
            );
            if let Some(app) = &grant.app_slug {
                app_field = app_field.prefill(app);
            }
            self.modal = Modal::Form {
                title: " Reasignar Grant DB ",
                fields: vec![
                    client_field,
                    FormField::req("Env", "prod").prefill(&grant.env),
                    app_field,
                ],
                focus: 0,
                kind: FormKind::ReassignGrant,
                error: None,
                payload: grant.id.clone(),
            };
        } else {
            self.status = "Selecciona un grant en la tabla inferior primero".to_string();
        }
    }

    fn open_logs(&mut self) {
        if self.tab != ActiveTab::Apps || self.app_focus != AppFocus::Apps {
            self.status = "Selecciona una app con upstream de contenedor".to_string();
            return;
        }
        let Some(app) = self.selected_app() else {
            self.status = "Selecciona una app primero (↑↓)".to_string();
            return;
        };
        match spawn_logs_modal(app) {
            Ok(modal) => self.modal = Modal::Logs(modal),
            Err(e) => self.status = format!("logs: {e}"),
        }
    }

    fn open_env(&mut self, store: &Store, cfg: &Config) {
        if self.tab != ActiveTab::Apps || self.app_focus != AppFocus::Apps {
            self.status = "Selecciona una app (pestaña Apps)".to_string();
            return;
        }
        let Some(app) = self.selected_app().cloned() else {
            self.status = "Selecciona una app primero (↑↓)".to_string();
            return;
        };
        self.show_env(store, cfg, &app.client_slug, &app.slug, None, None);
    }

    /// Abre (o reabre tras un formulario) la ventana de variables en el archivo `role`.
    fn show_env(
        &mut self,
        store: &Store,
        cfg: &Config,
        client: &str,
        slug: &str,
        role: Option<&str>,
        message: Option<String>,
    ) {
        let Some(app) = self
            .apps
            .iter()
            .find(|a| a.client_slug == client && a.slug == slug)
            .cloned()
        else {
            self.modal = Modal::None;
            self.status = format!("app no encontrada: {client}/{slug}");
            return;
        };
        let targets = match envfile::targets(cfg, store, &app) {
            Ok(t) => t,
            Err(e) => {
                self.modal = Modal::None;
                self.status = format!("variables: {e:#}");
                return;
            }
        };
        let idx = targets
            .iter()
            .position(|t| t.role.as_deref() == role)
            .unwrap_or(0);
        let mut modal = EnvModal {
            app,
            targets,
            idx,
            vars: Vec::new(),
            warnings: Vec::new(),
            table: TableState::default(),
            reveal: false,
            sync: Vec::new(),
            message,
        };
        modal.reload_file();
        self.modal = Modal::Env(Box::new(modal));
    }

    fn open_stack(&mut self) {
        if self.stacks_table.selected().is_none() && !self.stacks.is_empty() {
            self.stacks_table.select(Some(0));
        }
        let Some(st) = self
            .stacks_table
            .selected()
            .and_then(|i| self.stacks.get(i))
            .cloned()
        else {
            self.status = "Selecciona un stack (↑↓) o agrega uno con a".to_string();
            return;
        };
        self.modal = Modal::Stack(Box::new(StackModal::open(st, StackView::Vars, None)));
    }

    /// Reabre la ventana de un stack tras un formulario o el editor.
    fn show_stack(&mut self, store: &Store, name: &str, view: StackView, message: Option<String>) {
        match store.stack(name) {
            Ok(st) => self.modal = Modal::Stack(Box::new(StackModal::open(st, view, message))),
            Err(e) => {
                self.modal = Modal::None;
                self.status = format!("{e:#}");
            }
        }
    }

    fn open_shell(&mut self, area: Rect) {
        if self.tab != ActiveTab::Apps || self.app_focus != AppFocus::Apps {
            self.status = "Selecciona una app con upstream de contenedor".to_string();
            return;
        }
        let Some(app) = self.selected_app() else {
            self.status = "Selecciona una app primero (↑↓)".to_string();
            return;
        };
        match spawn_shell_modal(app, area) {
            Ok(modal) => self.modal = Modal::Shell(Box::new(modal)),
            Err(e) => self.status = format!("shell: {e}"),
        }
    }

    fn poll_modal_streams(&mut self, store: &Store, cfg: &Config) {
        let mut should_reload = false;
        match &mut self.modal {
            Modal::Job(job) => {
                while let Ok(event) = job.rx.try_recv() {
                    match event {
                        JobEvent::Line(line) => job.lines.push(line),
                        JobEvent::Done {
                            success,
                            title,
                            lines,
                        } => {
                            job.done = true;
                            job.success = success;
                            job.title = title;
                            job.lines.extend(lines);
                            should_reload = success;
                        }
                    }
                }
            }
            Modal::Logs(logs) => {
                if !logs.paused {
                    while let Ok(line) = logs.rx.try_recv() {
                        logs.lines.push(line);
                        if logs.lines.len() > 5_000 {
                            logs.lines.drain(0..1_000);
                        }
                    }
                }
            }
            Modal::Shell(shell) => {
                while let Ok(chunk) = shell.rx.try_recv() {
                    shell.parser.process(&chunk);
                }
            }
            _ => {}
        }
        if should_reload {
            let _ = self.reload(store, cfg);
            // Un job de stack vuelve a Stacks y uno de respaldo se queda en Backups;
            // los demás (WordPress, variables) van a Apps.
            if !matches!(self.tab, ActiveTab::Stacks | ActiveTab::Backups) {
                self.switch_tab(ActiveTab::Apps);
            }
        }
    }

    fn open_restore(&mut self) {
        if let Some(backup) = self
            .backups_table
            .selected()
            .and_then(|i| self.backups.get(i))
        {
            let msg = format!(
                "Restaurar '{}'\nen server '{}' database '{}'?\n\nEsto REEMPLAZARÁ la base de datos.",
                backup.filename, backup.server, backup.database
            );
            self.modal = Modal::Confirm {
                message: msg,
                kind: ConfirmKind::RestoreBackup,
                payload: backup.path.to_string_lossy().to_string(),
            };
        } else {
            self.status = "Selecciona un backup primero (↑↓)".to_string();
        }
    }

    fn open_delete(&mut self) {
        match self.tab {
            ActiveTab::Clients => {
                if let Some(client) = self.selected_client() {
                    self.modal = Modal::Confirm {
                        message: format!(
                            "Eliminar cliente '{}'?\nSe eliminarán también todas sus apps.",
                            client.slug
                        ),
                        kind: ConfirmKind::DeleteClient,
                        payload: client.id.clone(),
                    };
                }
            }
            ActiveTab::Apps => match self.app_focus {
                AppFocus::Apps => {
                    if let Some(app) = self.selected_app() {
                        let alias_count =
                            self.aliases.iter().filter(|al| al.app_id == app.id).count();
                        let alias_note = if alias_count > 0 {
                            format!(" ({alias_count} alias también serán eliminados)")
                        } else {
                            String::new()
                        };
                        self.modal = Modal::Confirm {
                            message: format!(
                                "Eliminar app '{}/{}'?{}",
                                app.client_slug, app.slug, alias_note
                            ),
                            kind: ConfirmKind::DeleteApp,
                            payload: app.id.clone(),
                        };
                    }
                }
                AppFocus::Aliases => {
                    let aliases = self.filtered_aliases();
                    if let Some(alias) = self
                        .aliases_table
                        .selected()
                        .and_then(|i| aliases.get(i))
                        .copied()
                    {
                        let app_name = self
                            .selected_app()
                            .map(|a| format!("{}/{}", a.client_slug, a.slug))
                            .unwrap_or_default();
                        self.modal = Modal::Confirm {
                            message: format!(
                                "Eliminar alias '{}' de '{}'?",
                                alias.domain, app_name
                            ),
                            kind: ConfirmKind::DeleteAlias,
                            payload: alias.id.clone(),
                        };
                    } else {
                        self.status = "Selecciona un alias primero (↑↓)".to_string();
                    }
                }
            },
            ActiveTab::Ssh => match self.ssh_focus {
                SshFocus::Users => {
                    if let Some(user) = self.selected_ssh_user() {
                        self.modal = Modal::Confirm {
                            message: format!(
                                "Eliminar usuario SSH '{}'?\nSe eliminarán sus claves del panel.\nEl home dir ({}) se conserva.\n\nEsto ejecuta userdel en el sistema.",
                                user.username, user.home_dir
                            ),
                            kind: ConfirmKind::DeleteSshUser,
                            payload: user.id.clone(),
                        };
                    } else {
                        self.status = "Selecciona un usuario primero (↑↓)".to_string();
                    }
                }
                SshFocus::Keys => {
                    let keys = self.filtered_ssh_keys();
                    if let Some(key) = self
                        .ssh_keys_table
                        .selected()
                        .and_then(|i| keys.get(i))
                        .copied()
                    {
                        let user_name = self
                            .selected_ssh_user()
                            .map(|u| u.username.as_str())
                            .unwrap_or("?");
                        self.modal = Modal::Confirm {
                            message: format!("Eliminar clave '{}' de '{}'?", key.label, user_name),
                            kind: ConfirmKind::DeleteSshKey,
                            payload: key.id.clone(),
                        };
                    } else {
                        self.status = "Selecciona una clave primero (↑↓)".to_string();
                    }
                }
            },
            _ => {}
        }
    }

    fn open_edit(&mut self) {
        let client_opts = self.client_options();
        match self.tab {
            ActiveTab::Clients => {
                if let Some(client) = self.selected_client() {
                    let id = client.id.clone();
                    self.modal = Modal::Form {
                        title: " Editar Cliente ",
                        fields: vec![
                            FormField::req("Slug", "ej: acme-corp").prefill(&client.slug),
                            FormField::req("Nombre", "ej: Acme Corp").prefill(&client.name),
                            FormField::opt("Email", "ej: ops@acme.com")
                                .prefill(&client.email.clone().unwrap_or_default()),
                            FormField::opt("Notas", "contacto, proveedor, observaciones...")
                                .prefill(&client.notes.clone().unwrap_or_default()),
                        ],
                        focus: 0,
                        kind: FormKind::EditClient,
                        error: None,
                        payload: id,
                    };
                } else {
                    self.status = "Selecciona un cliente primero (↑↓)".to_string();
                }
            }
            ActiveTab::Apps => match self.app_focus {
                AppFocus::Apps => {
                    if let Some(app) = self.selected_app() {
                        let id = app.id.clone();
                        let current_client = app.client_slug.clone();
                        let mut client_field = if client_opts.is_empty() {
                            FormField::req("Cliente (slug)", "ej: acme-corp")
                        } else {
                            FormField::select("Cliente", client_opts)
                        };
                        client_field = client_field.prefill(&current_client);
                        self.modal = Modal::Form {
                            title: " Editar App ",
                            fields: vec![
                                client_field,
                                FormField::req("App slug", "ej: web").prefill(&app.slug),
                                FormField::req("Dominio", "ej: acme.nubit.site")
                                    .prefill(&app.domain),
                                FormField::req("Upstream", "ej: container:8080")
                                    .prefill(&app.upstream),
                                FormField::opt("Notas", "observaciones internas...")
                                    .prefill(&app.notes.clone().unwrap_or_default()),
                            ],
                            focus: 0,
                            kind: FormKind::EditApp,
                            error: None,
                            payload: id,
                        };
                    } else {
                        self.status = "Selecciona una app primero (↑↓)".to_string();
                    }
                }
                AppFocus::Aliases => {
                    self.status =
                        "Los alias no se editan — elimínalo y agrega uno nuevo (d / a)".to_string();
                }
            },
            ActiveTab::Ssh => match self.ssh_focus {
                SshFocus::Users => {
                    if let Some(user) = self.selected_ssh_user() {
                        let id = user.id.clone();
                        let current_client = user.client_slug.clone();
                        let current_app = user.app_slug.clone();
                        let shell_opts = ssh::SHELLS.iter().map(|s| s.to_string()).collect();
                        let mut client_field = if client_opts.is_empty() {
                            FormField::req("Cliente", "ej: acme-corp")
                        } else {
                            FormField::select("Cliente", client_opts)
                        };
                        client_field = client_field.prefill(&current_client);
                        let app_opts = self.app_options_for_client(&current_client);
                        let mut app_field = FormField::select("App (opcional)", app_opts);
                        if let Some(ref a) = current_app {
                            app_field = app_field.prefill(a);
                        }
                        self.modal = Modal::Form {
                            title: " Editar Usuario SSH ",
                            fields: vec![
                                client_field,
                                FormField::select("Shell", shell_opts).prefill(&user.shell),
                                app_field,
                            ],
                            focus: 0,
                            kind: FormKind::EditSshUser,
                            error: None,
                            payload: id,
                        };
                    } else {
                        self.status = "Selecciona un usuario primero (↑↓)".to_string();
                    }
                }
                SshFocus::Keys => {
                    self.status =
                        "Las claves no se editan — elimínala y agrega una nueva".to_string();
                }
            },
            _ => {}
        }
    }
}

fn nav_down(state: &mut TableState, len: usize) {
    if len == 0 {
        return;
    }
    let next = state.selected().map(|i| (i + 1) % len).unwrap_or(0);
    state.select(Some(next));
}

fn nav_up(state: &mut TableState, len: usize) {
    if len == 0 {
        return;
    }
    let prev = state
        .selected()
        .map(|i| if i == 0 { len - 1 } else { i - 1 })
        .unwrap_or(0);
    state.select(Some(prev));
}

// ── Event handling ────────────────────────────────────────────────────────────

fn handle_filter_key(state: &mut TuiState, code: KeyCode) {
    match code {
        KeyCode::Esc => {
            state.filter_query.clear();
            state.filter_active = false;
            // Reset selecciones para evitar índice fuera de rango
            state.clients_table.select(None);
            state.apps_table.select(None);
            state.ssh_users_table.select(None);
        }
        KeyCode::Enter => {
            // Confirmar filtro pero mantenerlo activo
            state.filter_active = false;
        }
        KeyCode::Backspace => {
            state.filter_query.pop();
        }
        KeyCode::Char(c) => {
            state.filter_query.push(c);
        }
        _ => {}
    }
}

fn handle_main_key(
    state: &mut TuiState,
    code: KeyCode,
    store: &Store,
    cfg: &Config,
    area: Rect,
) -> Result<()> {
    match code {
        KeyCode::Tab => {
            if state.tab == ActiveTab::Databases {
                state.db_focus = match state.db_focus {
                    DbFocus::Servers => DbFocus::Grants,
                    DbFocus::Grants => DbFocus::Servers,
                };
            } else if state.tab == ActiveTab::Apps {
                state.app_focus = match state.app_focus {
                    AppFocus::Apps => AppFocus::Aliases,
                    AppFocus::Aliases => AppFocus::Apps,
                };
            } else if state.tab == ActiveTab::Ssh {
                state.ssh_focus = match state.ssh_focus {
                    SshFocus::Users => SshFocus::Keys,
                    SshFocus::Keys => SshFocus::Users,
                };
            } else {
                state.switch_tab(state.tab.next());
            }
        }
        KeyCode::BackTab => state.switch_tab(state.tab.prev()),
        KeyCode::Char('1') => state.switch_tab(ActiveTab::Dashboard),
        KeyCode::Char('2') => state.switch_tab(ActiveTab::Clients),
        KeyCode::Char('3') => state.switch_tab(ActiveTab::Apps),
        KeyCode::Char('4') => state.switch_tab(ActiveTab::Databases),
        KeyCode::Char('5') => state.switch_tab(ActiveTab::Backups),
        KeyCode::Char('6') => state.switch_tab(ActiveTab::Ssh),
        KeyCode::Char('7') => state.switch_tab(ActiveTab::Stacks),
        KeyCode::Down | KeyCode::Char('j') => state.nav_down(),
        KeyCode::Up | KeyCode::Char('k') => state.nav_up(),
        KeyCode::Char('a') if state.tab == ActiveTab::Stacks => {
            state.modal = Modal::Form {
                title: " Registrar stack de compose (no toca el yml) ",
                fields: vec![
                    FormField::req("Nombre", "efact-infra"),
                    FormField::req("Carpeta", "/opt/stacks/efact"),
                    FormField::opt("Proyecto", "vacío: el de sus contenedores"),
                ],
                focus: 0,
                kind: FormKind::AddStack,
                error: None,
                payload: String::new(),
            };
        }
        KeyCode::Char('d') if state.tab == ActiveTab::Stacks => {
            if let Some(st) = state
                .stacks_table
                .selected()
                .and_then(|i| state.stacks.get(i))
            {
                state.modal = Modal::Confirm {
                    message: format!(
                        "Olvidar el stack {}?\nNo toca archivos ni contenedores.",
                        st.name
                    ),
                    kind: ConfirmKind::StackForget,
                    payload: st.name.clone(),
                };
            }
        }
        KeyCode::Enter | KeyCode::Char('v') if state.tab == ActiveTab::Stacks => state.open_stack(),
        KeyCode::Char('a') => state.open_add(),
        KeyCode::Char('d') => state.open_delete(),
        KeyCode::Char('e') if state.tab == ActiveTab::Apps || state.tab == ActiveTab::Clients => {
            state.open_edit()
        }
        KeyCode::Char('e') if state.tab == ActiveTab::Databases => state.open_reset_password(),
        KeyCode::Char('m') if state.tab == ActiveTab::Databases => state.open_reassign_grant(),
        KeyCode::Char('c') if state.tab == ActiveTab::Apps || state.tab == ActiveTab::Dashboard => {
            state.modal = Modal::Confirm {
                message: format!(
                    "Aplicar Caddyfile y recargar Caddy?\n{} apps serán publicadas.",
                    state.apps.len()
                ),
                kind: ConfirmKind::CaddyApply,
                payload: String::new(),
            };
        }
        KeyCode::Char('l') if state.tab == ActiveTab::Apps => state.open_logs(),
        KeyCode::Char('v') if state.tab == ActiveTab::Apps => state.open_env(store, cfg),
        KeyCode::Char('s') if state.tab == ActiveTab::Apps => state.open_shell(area),
        KeyCode::Char('w') if state.tab == ActiveTab::Apps => state.open_wp_provision(),
        KeyCode::Char('p') if state.tab == ActiveTab::Databases => state.open_provision(),
        KeyCode::Enter if state.tab == ActiveTab::Backups => state.open_restore(),
        KeyCode::Char('o') if state.tab == ActiveTab::Backups => state.open_offsite_storage(),
        KeyCode::Char('i') if state.tab == ActiveTab::Backups => {
            state.modal = spawn_cli_job(
                vec!["backup".into(), "init".into()],
                " Inicializando el repositorio ".into(),
                " ✓ Repositorio creado: guarda la contraseña ",
                " ✗ No se pudo inicializar ",
            );
        }
        KeyCode::Char('b') if state.tab == ActiveTab::Backups => {
            state.modal = spawn_cli_job(
                vec!["backup".into(), "run".into()],
                " Respaldando (la primera vez puede tardar horas) ".into(),
                " ✓ Respaldo terminado ",
                " ✗ Respaldo fallido ",
            );
        }
        KeyCode::Char('s') if state.tab == ActiveTab::Backups => {
            state.modal = spawn_cli_job(
                vec!["backup".into(), "snapshots".into()],
                " Snapshots ".into(),
                " Snapshots ",
                " ✗ No se pudieron listar ",
            );
        }
        KeyCode::Char('t') if state.tab == ActiveTab::Backups => {
            let (args, title): (Vec<String>, &str) = if state.offsite_timer {
                (
                    vec!["backup".into(), "auto".into(), "disable".into()],
                    " Desactivando el respaldo automático ",
                )
            } else {
                (
                    vec!["backup".into(), "auto".into(), "enable".into()],
                    " Activando el respaldo automático ",
                )
            };
            state.modal = spawn_cli_job(args, title.into(), " ✓ Listo ", " ✗ Falló ");
        }
        KeyCode::Char('r') => {
            state.reload(store, cfg)?;
            let ok = state.doctor_checks.iter().filter(|c| c.ok).count();
            let fail = state.doctor_checks.iter().filter(|c| !c.ok).count();
            state.status = format!(
                "actualizado — clients:{} apps:{} doctor:{} ok/{} fail",
                state.clients.len(),
                state.apps.len(),
                ok,
                fail
            );
        }
        KeyCode::Char('/') => {
            state.filter_query.clear();
            state.filter_active = true;
            state.status.clear();
        }
        _ => {}
    }
    Ok(())
}

fn handle_form_key(state: &mut TuiState, code: KeyCode, store: &Store, cfg: &Config) -> Result<()> {
    match code {
        KeyCode::Esc => {
            if let Modal::Form {
                kind: FormKind::EnvVar,
                payload,
                ..
            } = &state.modal
            {
                let env = decode_env_payload(payload);
                state.show_env(
                    store,
                    cfg,
                    &env.client,
                    &env.slug,
                    env.role.as_deref(),
                    None,
                );
            } else if let Modal::Form {
                kind: kind @ (FormKind::StackVar | FormKind::StackSecret),
                payload,
                ..
            } = &state.modal
            {
                let view = if matches!(kind, FormKind::StackSecret) {
                    StackView::Secrets
                } else {
                    StackView::Vars
                };
                let (name, _) = decode_stack_payload(payload);
                state.show_stack(store, &name, view, None);
            } else {
                state.modal = Modal::None;
            }
        }
        KeyCode::Tab => {
            // Guardar foco anterior para detectar si salimos del campo Cliente
            let prev_focus = if let Modal::Form { focus, .. } = &state.modal {
                *focus
            } else {
                0
            };
            let is_ssh_form = if let Modal::Form { kind, .. } = &state.modal {
                matches!(kind, FormKind::AddSshUser | FormKind::EditSshUser)
            } else {
                false
            };
            if let Modal::Form { focus, fields, .. } = &mut state.modal {
                *focus = (*focus + 1) % fields.len();
            }
            // Si avanzamos desde el campo Cliente (0), refrescar apps
            if is_ssh_form && prev_focus == 0 {
                state.refresh_ssh_app_options();
            }
        }
        KeyCode::BackTab => {
            if let Modal::Form { focus, fields, .. } = &mut state.modal {
                *focus = (*focus + fields.len() - 1) % fields.len();
            }
        }
        // Selector cycling: ←→ or ↑↓
        KeyCode::Left | KeyCode::Up => {
            let (is_ssh_form, cur_focus) = if let Modal::Form { kind, focus, .. } = &state.modal {
                (
                    matches!(kind, FormKind::AddSshUser | FormKind::EditSshUser),
                    *focus,
                )
            } else {
                (false, 0)
            };
            if let Modal::Form { focus, fields, .. } = &mut state.modal {
                if fields[*focus].is_selector() {
                    fields[*focus].cycle_prev();
                }
            }
            if is_ssh_form && cur_focus == 0 {
                state.refresh_ssh_app_options();
            }
        }
        KeyCode::Right | KeyCode::Down => {
            let (is_ssh_form, cur_focus) = if let Modal::Form { kind, focus, .. } = &state.modal {
                (
                    matches!(kind, FormKind::AddSshUser | FormKind::EditSshUser),
                    *focus,
                )
            } else {
                (false, 0)
            };
            if let Modal::Form { focus, fields, .. } = &mut state.modal {
                if fields[*focus].is_selector() {
                    fields[*focus].cycle_next();
                }
            }
            if is_ssh_form && cur_focus == 0 {
                state.refresh_ssh_app_options();
            }
        }
        KeyCode::Char(c) => {
            if let Modal::Form {
                focus,
                fields,
                error,
                ..
            } = &mut state.modal
            {
                if !fields[*focus].is_selector() {
                    fields[*focus].input.push(c);
                    *error = None;
                }
            }
        }
        KeyCode::Backspace => {
            if let Modal::Form {
                focus,
                fields,
                error,
                ..
            } = &mut state.modal
            {
                if !fields[*focus].is_selector() {
                    fields[*focus].input.pop();
                    *error = None;
                }
            }
        }
        KeyCode::Enter => try_submit(state, store, cfg)?,
        _ => {}
    }
    Ok(())
}

fn handle_confirm_key(
    state: &mut TuiState,
    code: KeyCode,
    store: &Store,
    cfg: &Config,
) -> Result<()> {
    match code {
        KeyCode::Esc => {
            if let Modal::Confirm {
                kind: ConfirmKind::EnvUnset | ConfirmKind::EnvApply,
                payload,
                ..
            } = &state.modal
            {
                let env = decode_env_payload(payload);
                state.show_env(
                    store,
                    cfg,
                    &env.client,
                    &env.slug,
                    env.role.as_deref(),
                    None,
                );
            } else if let Modal::Confirm {
                kind: ConfirmKind::StackUnset | ConfirmKind::StackApply,
                payload,
                ..
            } = &state.modal
            {
                let (name, _) = decode_stack_payload(payload);
                state.show_stack(store, &name, StackView::Vars, None);
            } else {
                state.modal = Modal::None;
            }
        }
        KeyCode::Enter => try_confirm(state, store, cfg)?,
        _ => {}
    }
    Ok(())
}

fn handle_result_key(state: &mut TuiState, code: KeyCode) {
    if matches!(code, KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q')) {
        state.modal = Modal::None;
    }
}

fn handle_job_key(state: &mut TuiState, code: KeyCode) {
    if let Modal::Job(job) = &state.modal {
        if job.done && matches!(code, KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q')) {
            state.modal = Modal::None;
            if state.tab == ActiveTab::Backups {
                state.refresh_offsite();
            }
        }
    }
}

fn handle_logs_key(state: &mut TuiState, code: KeyCode) {
    if let Modal::Logs(logs) = &mut state.modal {
        if logs.filter_active {
            match code {
                KeyCode::Esc => {
                    logs.query.clear();
                    logs.filter_active = false;
                }
                KeyCode::Enter => logs.filter_active = false,
                KeyCode::Backspace => {
                    logs.query.pop();
                }
                KeyCode::Char(c) => logs.query.push(c),
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if let Some(mut child) = logs.child.take() {
                    let _ = child.kill();
                }
                state.modal = Modal::None;
            }
            KeyCode::Char('/') => logs.filter_active = true,
            KeyCode::Char('p') => logs.paused = !logs.paused,
            KeyCode::Char('f') => logs.follow = !logs.follow,
            KeyCode::Char('c') => clear_logs_modal(logs),
            _ => {}
        }
    }
}

fn handle_shell_key(state: &mut TuiState, key: KeyEvent) -> Result<()> {
    if let Modal::Shell(shell) = &mut state.modal {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q') {
            let _ = shell.child.kill();
            state.modal = Modal::None;
            return Ok(());
        }
        let bytes: Vec<u8> = match key.code {
            KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => {
                match c.to_ascii_lowercase() {
                    'c' => vec![0x03],
                    'd' => vec![0x04],
                    'l' => vec![0x0c],
                    _ => return Ok(()),
                }
            }
            KeyCode::Char(c) => c.to_string().into_bytes(),
            KeyCode::Enter => b"\r".to_vec(),
            KeyCode::Backspace => vec![0x7f],
            KeyCode::Tab => b"\t".to_vec(),
            KeyCode::Left => b"\x1b[D".to_vec(),
            KeyCode::Right => b"\x1b[C".to_vec(),
            KeyCode::Up => b"\x1b[A".to_vec(),
            KeyCode::Down => b"\x1b[B".to_vec(),
            KeyCode::Esc => b"\x1b".to_vec(),
            _ => Vec::new(),
        };
        if !bytes.is_empty() {
            shell.writer.write_all(&bytes)?;
            shell.writer.flush()?;
        }
    }
    Ok(())
}

fn try_submit(state: &mut TuiState, store: &Store, cfg: &Config) -> Result<()> {
    let (kind, data, payload, first_empty) = match &state.modal {
        Modal::Form {
            kind,
            fields,
            payload,
            ..
        } => {
            let data: Vec<String> = fields
                .iter()
                .map(|f| f.input.value.trim().to_string())
                .collect();
            let first_empty = fields
                .iter()
                .enumerate()
                .find(|(i, f)| f.required && data[*i].is_empty())
                .map(|(i, f)| (i, f.label));
            (*kind, data, payload.clone(), first_empty)
        }
        _ => return Ok(()),
    };

    if let Some((idx, label)) = first_empty {
        if let Modal::Form { error, focus, .. } = &mut state.modal {
            *error = Some(format!("{} es requerido", label));
            *focus = idx;
        }
        return Ok(());
    }

    match kind {
        FormKind::AddClient => {
            let slug = data[0].clone();
            let name = data[1].clone();
            let email = if data[2].is_empty() {
                None
            } else {
                Some(data[2].as_str())
            };
            match store.add_client(&slug, &name, email) {
                Ok(c) => {
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    state.status = format!("✓ cliente '{}' creado", c.slug);
                    state.switch_tab(ActiveTab::Clients);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            }
        }
        FormKind::AddApp => match store.add_app(&data[0], &data[1], &data[2], &data[3]) {
            Ok(a) => {
                state.modal = Modal::None;
                state.reload(store, cfg)?;
                state.status = format!("✓ app '{}/{}' creada", a.client_slug, a.slug);
                state.switch_tab(ActiveTab::Apps);
            }
            Err(e) => set_modal_error(&mut state.modal, e.to_string()),
        },
        FormKind::WpStart => {
            let mode = match wp::ProvisionMode::parse(&data[4]) {
                Ok(mode) => mode,
                Err(e) => {
                    set_modal_error(&mut state.modal, e.to_string());
                    return Ok(());
                }
            };
            match mode {
                wp::ProvisionMode::Fresh => {
                    let opts =
                        wp_options_from_base(cfg, &data[0], &data[1], &data[2], &data[3], mode);
                    let title = format!(" WordPress {}/{} ", opts.client, opts.slug);
                    state.modal = spawn_wp_job(opts, title);
                }
                wp::ProvisionMode::Existing => {
                    state.modal = Modal::Form {
                        title: " Migrar WordPress ",
                        fields: vec![
                            FormField::opt("Bundle", "backup.tar.gz/.zip recomendado"),
                            FormField::opt("Archive", "files.tar.gz/.zip override"),
                            FormField::opt("Dump", "database.sql.gz override"),
                            FormField::select(
                                "Reuse existing files",
                                vec!["no".to_string(), "yes".to_string()],
                            ),
                            FormField::opt("Old domain", "viejo.com opcional"),
                        ],
                        focus: 0,
                        kind: FormKind::WpMigration,
                        error: None,
                        payload: encode_wp_base(&data[0], &data[1], &data[2], &data[3]),
                    };
                }
            }
        }
        FormKind::AddStack => {
            let project = optional_string(&data[2]);
            match register_stack(store, &data[0], &data[1], project) {
                Ok(message) => {
                    state.reload(store, cfg)?;
                    state.switch_tab(ActiveTab::Stacks);
                    state.status = message;
                    if let Some(i) = state.stacks.iter().position(|s| s.name == data[0]) {
                        state.stacks_table.select(Some(i));
                    }
                    state.open_stack();
                }
                Err(e) => set_modal_error(&mut state.modal, format!("{e:#}")),
            }
        }
        FormKind::StackVar => {
            let (name, old_key) = decode_stack_payload(&payload);
            let result = store.stack(&name).and_then(|st| {
                let path = stack::env_path(&st);
                let mut env = stack::load_env(&path)?;
                if !old_key.is_empty() && old_key != data[0] {
                    env.unset(&old_key);
                }
                env.set(&data[0], &data[1])?;
                stack::save_env(&path, &env)
            });
            match result {
                Ok(changes) => {
                    state.show_stack(store, &name, StackView::Vars, Some(saved_message(&changes)))
                }
                Err(e) => set_modal_error(&mut state.modal, format!("{e:#}")),
            }
        }
        FormKind::StackSecret => {
            let (name, secret) = decode_stack_payload(&payload);
            let result = store.stack(&name).and_then(|st| {
                if data[1].is_empty() {
                    color_eyre::eyre::bail!("el secreto no puede quedar vacío");
                }
                let model = stack::model(&st)?;
                let file = model.secret(&secret)?.file.clone();
                stack::write_secret(&file, &data[1])?;
                Ok(stack::secret_permission_warning(&file))
            });
            match result {
                Ok(warning) => {
                    let mut message = format!("✓ secreto {secret} guardado — A: aplicar");
                    if let Some(w) = warning {
                        message = format!("{message}   aviso: {w}");
                    }
                    state.show_stack(store, &name, StackView::Secrets, Some(message))
                }
                Err(e) => set_modal_error(&mut state.modal, format!("{e:#}")),
            }
        }
        FormKind::EnvVar => {
            let env = decode_env_payload(&payload);
            let (key, value) = (data[0].clone(), data[1].clone());
            match save_env_var(store, cfg, &env, &key, &value) {
                Ok(summary) => state.show_env(
                    store,
                    cfg,
                    &env.client,
                    &env.slug,
                    env.role.as_deref(),
                    Some(summary),
                ),
                Err(e) => set_modal_error(&mut state.modal, format!("{e:#}")),
            }
        }
        FormKind::WpMigration => {
            let Some((client, slug, domain, db_server)) = decode_wp_base(&payload) else {
                set_modal_error(
                    &mut state.modal,
                    "payload inválido para migración WP".to_string(),
                );
                return Ok(());
            };
            let mut opts = wp_options_from_base(
                cfg,
                &client,
                &slug,
                &domain,
                &db_server,
                wp::ProvisionMode::Existing,
            );
            opts.bundle = optional_path(&data[0]);
            opts.archive = optional_path(&data[1]);
            opts.dump = optional_path(&data[2]);
            opts.reuse_existing_files = data[3] == "yes";
            opts.old_domain = optional_string(&data[4]);
            let title = format!(" WordPress {}/{} ", opts.client, opts.slug);
            state.modal = spawn_wp_job(opts, title);
        }
        FormKind::AddDbServer => {
            let port: u16 = data[3]
                .parse()
                .unwrap_or(if data[1] == "mssql" { 1433 } else { 3306 });
            match store.add_db_server(&data[0], &data[1], &data[2], port) {
                Ok(s) => {
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    state.status = format!(
                        "✓ db server '{}' ({}) agregado — define HOSTINGCTL_DB_{}_URL",
                        s.name,
                        s.kind,
                        s.name.to_ascii_uppercase().replace('-', "_")
                    );
                    state.switch_tab(ActiveTab::Databases);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            }
        }
        FormKind::Provision => {
            let password = if data[4].is_empty() {
                rand_password()
            } else {
                data[4].clone()
            };
            match store.db_server(&data[0]) {
                Err(e) => set_modal_error(&mut state.modal, format!("server no encontrado: {e}")),
                Ok(server) => match db::provision(
                    cfg, store, &server, &data[1], &data[2], &data[3], "%", None, None, password,
                ) {
                    Ok(p) => {
                        state.reload(store, cfg)?;
                        state.modal = Modal::Result {
                            title: "✓ DB Provisionada".to_string(),
                            lines: vec![
                                format!("Database: {}", p.database),
                                format!("Usuario:  {}", p.username),
                                format!("Host:     {}", p.host),
                                String::new(),
                                format!("Password: {}", p.password),
                                String::new(),
                                "Guarda el password, no se mostrará de nuevo.".to_string(),
                            ],
                        };
                        state.switch_tab(ActiveTab::Databases);
                    }
                    Err(e) => set_modal_error(&mut state.modal, e.to_string()),
                },
            }
        }
        FormKind::OffsiteStorage => match offsite_from_form(&data, state.offsite.as_ref()) {
            Err(e) => set_modal_error(&mut state.modal, e),
            Ok(off) => {
                let mut next = Config::load_or_create()?;
                next.offsite = Some(off.clone());
                match next.save() {
                    Err(e) => set_modal_error(&mut state.modal, e.to_string()),
                    Ok(()) => {
                        state.offsite = Some(off);
                        state.modal = spawn_cli_job(
                            vec!["backup".into(), "storage".into(), "test".into()],
                            " Probando el almacenamiento ".into(),
                            " ✓ Guardado y conectado ",
                            " ✗ Guardado, pero no conecta ",
                        );
                    }
                }
            }
        },
        FormKind::Backup => match store.db_server(&data[0]) {
            Err(e) => set_modal_error(&mut state.modal, format!("server no encontrado: {e}")),
            Ok(server) => match backup::backup(cfg, &server, &data[1], &cfg.backups_root()) {
                Ok(path) => {
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    state.status = format!("✓ backup: {}", path.display());
                    state.switch_tab(ActiveTab::Backups);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            },
        },
        FormKind::ResetPassword => {
            let password = if data[3].is_empty() {
                rand_password()
            } else {
                data[3].clone()
            };
            match store.db_server(&data[0]) {
                Err(e) => set_modal_error(&mut state.modal, format!("server no encontrado: {e}")),
                Ok(server) => match db::reset_password(cfg, &server, &data[1], &data[2], &password)
                {
                    Ok(()) => {
                        state.modal = Modal::Result {
                            title: "✓ Password Actualizado".to_string(),
                            lines: vec![
                                format!("Server:   {}", data[0]),
                                format!("Usuario:  {}", data[1]),
                                format!("Host:     {}", data[2]),
                                String::new(),
                                format!("Password: {}", password),
                                String::new(),
                                "Guarda el password, no se mostrará de nuevo.".to_string(),
                            ],
                        };
                    }
                    Err(e) => set_modal_error(&mut state.modal, e.to_string()),
                },
            }
        }
        FormKind::ReassignGrant => {
            let app_slug = if data[2] == "(ninguna)" || data[2].is_empty() {
                None
            } else {
                Some(data[2].as_str())
            };
            match store.reassign_database_grant(&payload, &data[0], app_slug, Some(&data[1])) {
                Ok(()) => {
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    state.status = format!("✓ grant reasignado a {}", data[0]);
                    state.switch_tab(ActiveTab::Databases);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            }
        }
        FormKind::EditClient => {
            let email = if data[2].is_empty() {
                None
            } else {
                Some(data[2].as_str())
            };
            let notes = if data[3].is_empty() {
                None
            } else {
                Some(data[3].as_str())
            };
            match store.update_client(&payload, &data[0], &data[1], email, notes) {
                Ok(()) => {
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    state.status = format!("✓ cliente '{}' actualizado", data[0]);
                    state.switch_tab(ActiveTab::Clients);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            }
        }
        FormKind::EditApp => {
            let notes = if data[4].is_empty() {
                None
            } else {
                Some(data[4].as_str())
            };
            match store.update_app(&payload, &data[0], &data[1], &data[2], &data[3], notes) {
                Ok(()) => {
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    state.status = format!("✓ app '{}/{}' actualizada", data[0], data[1]);
                    state.switch_tab(ActiveTab::Apps);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            }
        }
        FormKind::AddAlias => {
            // payload = app_id
            match store.add_domain_alias(&payload, &data[0]) {
                Ok(alias) => {
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    state.status = format!("✓ alias '{}' agregado", alias.domain);
                    state.switch_tab(ActiveTab::Apps);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            }
        }
        FormKind::AddSshUser => {
            let home_dir = if data[3].is_empty() {
                format!("/home/{}", data[1])
            } else {
                data[3].clone()
            };
            // data[4] = app slug ("(ninguna)" → None)
            let app_slug = if data[4] == "(ninguna)" || data[4].is_empty() {
                None
            } else {
                Some(data[4].as_str())
            };
            match ssh::create_user(&data[1], &data[2], &home_dir) {
                Err(e) => set_modal_error(&mut state.modal, format!("useradd: {e}")),
                Ok(()) => {
                    match store.add_ssh_user(&data[1], &data[0], &data[2], &home_dir, app_slug) {
                        Ok(u) => {
                            state.modal = Modal::None;
                            state.reload(store, cfg)?;
                            state.status = format!("✓ usuario SSH '{}' creado", u.username);
                            state.switch_tab(ActiveTab::Ssh);
                        }
                        Err(e) => {
                            let _ = ssh::delete_user(&data[1]);
                            set_modal_error(&mut state.modal, e.to_string());
                        }
                    }
                }
            }
        }
        FormKind::AddSshKey => {
            // payload = user_id
            let user_info = state
                .ssh_users
                .iter()
                .find(|u| u.id == payload)
                .map(|u| (u.username.clone(), u.home_dir.clone()));
            match store.add_ssh_key(&payload, &data[0], &data[1]) {
                Ok(_) => {
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    let status = if let Some((uname, home)) = user_info {
                        let keys = store.keys_for_user(&payload).unwrap_or_default();
                        match ssh::sync_authorized_keys(&uname, &home, &keys) {
                            Ok(()) => format!("✓ clave '{}' agregada a '{}'", data[0], uname),
                            Err(e) => format!("✓ clave guardada, sync falló: {e}"),
                        }
                    } else {
                        format!("✓ clave '{}' agregada", data[0])
                    };
                    state.status = status;
                    state.switch_tab(ActiveTab::Ssh);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            }
        }
        FormKind::EditSshUser => {
            // payload = user_id; data[0]=client, data[1]=shell, data[2]=app
            let old_shell_and_name = state
                .ssh_users
                .iter()
                .find(|u| u.id == payload)
                .map(|u| (u.shell.clone(), u.username.clone()));
            let app_slug = if data[2] == "(ninguna)" || data[2].is_empty() {
                None
            } else {
                Some(data[2].as_str())
            };
            match store.update_ssh_user(&payload, &data[0], &data[1], app_slug) {
                Ok(()) => {
                    if let Some((old_shell, uname)) = old_shell_and_name {
                        if old_shell != data[1] {
                            if let Err(e) = ssh::set_shell(&uname, &data[1]) {
                                state.modal = Modal::None;
                                state.reload(store, cfg)?;
                                state.status = format!("✓ DB ok, usermod falló: {e}");
                                return Ok(());
                            }
                        }
                    }
                    state.modal = Modal::None;
                    state.reload(store, cfg)?;
                    state.status = "✓ usuario SSH actualizado".to_string();
                    state.switch_tab(ActiveTab::Ssh);
                }
                Err(e) => set_modal_error(&mut state.modal, e.to_string()),
            }
        }
    }
    Ok(())
}

fn try_confirm(state: &mut TuiState, store: &Store, cfg: &Config) -> Result<()> {
    let (kind, payload) = match &state.modal {
        Modal::Confirm { kind, payload, .. } => (*kind, payload.clone()),
        _ => return Ok(()),
    };
    match kind {
        ConfirmKind::DeleteClient => {
            store.delete_client(&payload)?;
            state.modal = Modal::None;
            state.reload(store, cfg)?;
            state.clients_table.select(None);
            state.status = "✓ cliente eliminado".to_string();
        }
        ConfirmKind::DeleteApp => {
            store.delete_app(&payload)?;
            state.modal = Modal::None;
            state.reload(store, cfg)?;
            state.apps_table.select(None);
            state.aliases_table.select(None);
            state.status = "✓ app eliminada".to_string();
        }
        ConfirmKind::EnvUnset => {
            let env = decode_env_payload(&payload);
            let message = match unset_env_var(store, cfg, &env) {
                Ok(summary) => summary,
                Err(e) => format!("error: {e:#}"),
            };
            state.show_env(
                store,
                cfg,
                &env.client,
                &env.slug,
                env.role.as_deref(),
                Some(message),
            );
        }
        ConfirmKind::StackUnset => {
            let (name, key) = decode_stack_payload(&payload);
            let message = store
                .stack(&name)
                .and_then(|st| {
                    let path = stack::env_path(&st);
                    let mut env = stack::load_env(&path)?;
                    env.unset(&key);
                    stack::save_env(&path, &env)
                })
                .map(|c| saved_message(&c))
                .unwrap_or_else(|e| format!("error: {e:#}"));
            state.show_stack(store, &name, StackView::Vars, Some(message));
        }
        ConfirmKind::StackApply => {
            let (name, _) = decode_stack_payload(&payload);
            state.modal = spawn_cli_job(
                vec!["stack".into(), "apply".into(), name.clone(), "--yes".into()],
                format!(" Aplicando stack {name} "),
                "✓ Stack aplicado",
                "✗ docker compose up falló",
            );
        }
        ConfirmKind::StackForget => {
            store.delete_stack(&payload)?;
            state.modal = Modal::None;
            state.reload(store, cfg)?;
            state.stacks_table.select(None);
            state.status = format!("✓ stack {payload} olvidado");
        }
        ConfirmKind::EnvApply => {
            let env = decode_env_payload(&payload);
            state.modal = spawn_cli_job(
                vec![
                    "env".into(),
                    "apply".into(),
                    env.client.clone(),
                    env.slug.clone(),
                ],
                format!(" Aplicando variables: {}/{} ", env.client, env.slug),
                "✓ Variables aplicadas",
                "✗ El redeploy falló (la versión anterior sigue sirviendo)",
            );
        }
        ConfirmKind::DeleteAlias => {
            store.delete_domain_alias(&payload)?;
            state.modal = Modal::None;
            state.reload(store, cfg)?;
            state.aliases_table.select(None);
            state.status = "✓ alias eliminado".to_string();
        }
        ConfirmKind::DeleteSshUser => {
            // Extraer info antes de borrar
            let username = state
                .ssh_users
                .iter()
                .find(|u| u.id == payload)
                .map(|u| u.username.clone());
            store.delete_ssh_user(&payload)?;
            state.modal = Modal::None;
            state.reload(store, cfg)?;
            state.ssh_users_table.select(None);
            state.ssh_keys_table.select(None);
            let mut msg = "✓ usuario SSH eliminado del panel".to_string();
            if let Some(uname) = username {
                if let Err(e) = ssh::delete_user(&uname) {
                    msg = format!("✓ eliminado del panel (userdel: {e})");
                }
            }
            state.status = msg;
        }
        ConfirmKind::DeleteSshKey => {
            // Extraer user_id y home_dir antes de borrar
            let user_info = state
                .ssh_keys
                .iter()
                .find(|k| k.id == payload)
                .and_then(|k| state.ssh_users.iter().find(|u| u.id == k.user_id))
                .map(|u| (u.id.clone(), u.username.clone(), u.home_dir.clone()));
            store.delete_ssh_key(&payload)?;
            state.modal = Modal::None;
            state.reload(store, cfg)?;
            state.ssh_keys_table.select(None);
            let mut msg = "✓ clave SSH eliminada".to_string();
            if let Some((uid, uname, home)) = user_info {
                let remaining = store.keys_for_user(&uid).unwrap_or_default();
                if let Err(e) = ssh::sync_authorized_keys(&uname, &home, &remaining) {
                    msg = format!("✓ clave eliminada, sync falló: {e}");
                }
            }
            state.status = msg;
        }
        ConfirmKind::CaddyApply => match caddy::apply(cfg, &state.apps, &state.aliases, true) {
            Ok(()) => {
                state.modal = Modal::Result {
                    title: "✓ Caddy Aplicado".to_string(),
                    lines: vec![
                        format!(
                            "{} apps ({} aliases) aplicados.",
                            state.apps.len(),
                            state.aliases.len()
                        ),
                        String::new(),
                        format!("Managed: {}", cfg.caddy_managed_path.display()),
                    ],
                };
            }
            Err(e) => {
                state.modal = Modal::None;
                state.status = format!("error caddy apply: {e}");
            }
        },
        ConfirmKind::RestoreBackup => {
            let path = std::path::Path::new(&payload);
            let rel = path.strip_prefix(cfg.backups_root()).unwrap_or(path);
            let mut parts = rel.components();
            let server_name = parts
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .unwrap_or("")
                .to_string();
            let database = parts
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .unwrap_or("")
                .to_string();
            match store.db_server(&server_name) {
                Err(e) => {
                    state.modal = Modal::None;
                    state.status = format!("error: server no encontrado: {e}");
                }
                Ok(server) => match backup::restore(cfg, &server, &database, path) {
                    Ok(()) => {
                        state.modal = Modal::None;
                        state.status = format!("✓ restore aplicado: {database}");
                    }
                    Err(e) => {
                        state.modal = Modal::None;
                        state.status = format!("error restore: {e}");
                    }
                },
            }
        }
    }
    Ok(())
}

fn handle_env_key(state: &mut TuiState, code: KeyCode, store: &Store, cfg: &Config) -> Result<()> {
    let Modal::Env(env) = &mut state.modal else {
        return Ok(());
    };
    env.message = None;
    match code {
        KeyCode::Esc | KeyCode::Char('q') => state.modal = Modal::None,
        KeyCode::Down | KeyCode::Char('j') => nav_down(&mut env.table, env.vars.len()),
        KeyCode::Up | KeyCode::Char('k') => nav_up(&mut env.table, env.vars.len()),
        KeyCode::Tab | KeyCode::Right => {
            env.idx = (env.idx + 1) % env.targets.len();
            env.table.select(None);
            env.reload_file();
        }
        KeyCode::BackTab | KeyCode::Left => {
            env.idx = (env.idx + env.targets.len() - 1) % env.targets.len();
            env.table.select(None);
            env.reload_file();
        }
        KeyCode::Char('v') => env.reveal = !env.reveal,
        KeyCode::Char('a') => {
            let payload = env.payload("");
            state.modal = Modal::Form {
                title: " Nueva variable ",
                fields: vec![
                    FormField::req("Clave", "APP_SECRET"),
                    FormField::opt("Valor", "tal cual, sin comillas"),
                ],
                focus: 0,
                kind: FormKind::EnvVar,
                error: None,
                payload,
            };
        }
        KeyCode::Char('e') | KeyCode::Enter => {
            if let Some((key, value)) = env.selected_var().cloned() {
                let payload = env.payload(&key);
                state.modal = Modal::Form {
                    title: " Editar variable ",
                    fields: vec![
                        FormField::req("Clave", "APP_SECRET").prefill(&key),
                        FormField::opt("Valor", "tal cual, sin comillas").prefill(&value),
                    ],
                    focus: 1,
                    kind: FormKind::EnvVar,
                    error: None,
                    payload,
                };
            }
        }
        KeyCode::Char('g') => {
            if let Some((key, _)) = env.selected_var().cloned() {
                let payload = env.payload(&key);
                state.modal = Modal::Form {
                    title: " Generar secreto (no se muestra después) ",
                    fields: vec![
                        FormField::req("Clave", "APP_SECRET").prefill(&key),
                        FormField::opt("Valor", "").prefill(&rand_secret()),
                    ],
                    focus: 1,
                    kind: FormKind::EnvVar,
                    error: None,
                    payload,
                };
            }
        }
        KeyCode::Char('d') => {
            if let Some((key, _)) = env.selected_var().cloned() {
                state.modal = Modal::Confirm {
                    message: format!("Quitar {key} de\n{}?", env.target().path.display()),
                    kind: ConfirmKind::EnvUnset,
                    payload: env.payload(&key),
                };
            }
        }
        KeyCode::Char('E') => {
            let mut args = vec![
                "env".to_string(),
                "edit".to_string(),
                env.app.client_slug.clone(),
                env.app.slug.clone(),
            ];
            if let Some(role) = &env.target().role {
                args.push("--role".into());
                args.push(role.clone());
            }
            state.editor_request = Some((args, Reopen::Env(env.payload(""))));
        }
        KeyCode::Char('A') => {
            let image = crate::deploy::current_image(store, &env.app.id)
                .unwrap_or_else(|e| format!("? ({e})"));
            state.modal = Modal::Confirm {
                message: format!(
                    "Redesplegar {}/{} para aplicar las variables?\n\
                     Imagen: {image}\n\
                     Blue/green: corren las tareas, la web nueva\n\
                     pasa el health check y luego toma el tráfico.",
                    env.app.client_slug, env.app.slug
                ),
                kind: ConfirmKind::EnvApply,
                payload: env.payload(""),
            };
        }
        KeyCode::Char('r') => {
            let (client, slug) = (env.app.client_slug.clone(), env.app.slug.clone());
            let role = env.target().role.clone();
            state.show_env(store, cfg, &client, &slug, role.as_deref(), None);
        }
        _ => {}
    }
    Ok(())
}

fn handle_stack_key(state: &mut TuiState, code: KeyCode, store: &Store) -> Result<()> {
    let Modal::Stack(st) = &mut state.modal else {
        return Ok(());
    };
    st.message = None;
    let views = [StackView::Vars, StackView::Secrets, StackView::Services];
    let idx = views.iter().position(|v| *v == st.view).unwrap_or(0);
    match code {
        KeyCode::Esc | KeyCode::Char('q') => state.modal = Modal::None,
        KeyCode::Down | KeyCode::Char('j') => nav_down(&mut st.table, st.rows.len()),
        KeyCode::Up | KeyCode::Char('k') => nav_up(&mut st.table, st.rows.len()),
        KeyCode::Tab | KeyCode::Right => {
            st.view = views[(idx + 1) % views.len()];
            st.table.select(None);
            st.rebuild_rows();
        }
        KeyCode::BackTab | KeyCode::Left => {
            st.view = views[(idx + views.len() - 1) % views.len()];
            st.table.select(None);
            st.rebuild_rows();
        }
        KeyCode::Char('v') => st.reveal = !st.reveal,
        KeyCode::Char('r') => {
            st.load();
            st.message = Some("actualizado".into());
        }
        KeyCode::Char('a') if st.view == StackView::Vars => {
            let payload = st.payload("");
            state.modal = stack_var_form(" Nueva variable ", "", "", 0, payload);
        }
        KeyCode::Char('e') | KeyCode::Enter if st.view == StackView::Vars => {
            if let Some(row) = st.selected() {
                let payload = st.payload(&row.key);
                let value = row.value.clone().unwrap_or_default();
                let key = row.key.clone();
                state.modal = stack_var_form(" Editar variable ", &key, &value, 1, payload);
            }
        }
        KeyCode::Char('g') if st.view == StackView::Vars => {
            if let Some(row) = st.selected() {
                let payload = st.payload(&row.key);
                let key = row.key.clone();
                state.modal = stack_var_form(
                    " Generar secreto (no se muestra después) ",
                    &key,
                    &rand_secret(),
                    1,
                    payload,
                );
            }
        }
        KeyCode::Char('d') if st.view == StackView::Vars => {
            if let Some(row) = st.selected().filter(|r| r.value.is_some()) {
                let note = if row.used_by.is_empty() {
                    String::new()
                } else {
                    format!("\nLa usa: {}", row.used_by)
                };
                state.modal = Modal::Confirm {
                    message: format!("Quitar {} del .env de {}?{note}", row.key, st.stack.name),
                    kind: ConfirmKind::StackUnset,
                    payload: st.payload(&row.key),
                };
            }
        }
        KeyCode::Char('e') | KeyCode::Enter | KeyCode::Char('g')
            if st.view == StackView::Secrets =>
        {
            if let Some(row) = st.selected() {
                let generated = if code == KeyCode::Char('g') {
                    rand_secret()
                } else {
                    String::new()
                };
                state.modal = Modal::Form {
                    title: " Secreto (reemplaza el archivo; se guarda la versión anterior) ",
                    fields: vec![
                        FormField::select("Secreto", vec![row.key.clone()]),
                        FormField::req("Valor nuevo", "se escribe tal cual, sin salto de línea")
                            .prefill(&generated),
                    ],
                    focus: 1,
                    kind: FormKind::StackSecret,
                    error: None,
                    payload: st.payload(&row.key),
                };
            }
        }
        KeyCode::Char('E') => {
            state.editor_request = Some((
                vec![
                    "stack".into(),
                    "env".into(),
                    "edit".into(),
                    st.stack.name.clone(),
                ],
                Reopen::Stack(st.stack.name.clone()),
            ));
        }
        KeyCode::Char('A') => {
            if st.pending.is_empty() {
                st.message = Some("nada pendiente: todos los servicios están al día".into());
                return Ok(());
            }
            let plan = stack::plan(&st.stack, &st.pending, false)
                .unwrap_or_else(|e| vec![format!("no se pudo calcular el plan: {e:#}")]);
            let mut lines = vec![format!(
                "Recrear en {}: {}",
                st.stack.name,
                st.pending.join(", ")
            )];
            lines.extend(plan.into_iter().take(10).map(|l| format!("  {l}")));
            lines.push("Esos servicios se reinician unos segundos.".into());
            state.modal = Modal::Confirm {
                message: lines.join("\n"),
                kind: ConfirmKind::StackApply,
                payload: st.payload(""),
            };
        }
        _ => {}
    }
    let _ = store;
    Ok(())
}

fn stack_var_form(
    title: &'static str,
    key: &str,
    value: &str,
    focus: usize,
    payload: String,
) -> Modal {
    Modal::Form {
        title,
        fields: vec![
            FormField::req("Clave", "DB_ROOT_PASSWORD").prefill(key),
            FormField::opt("Valor", "literal; se cita solo si hace falta").prefill(value),
        ],
        focus,
        kind: FormKind::StackVar,
        error: None,
        payload,
    }
}

/// Registra un stack desde la TUI con las mismas comprobaciones que `stack add`.
fn register_stack(store: &Store, name: &str, dir: &str, project: Option<String>) -> Result<String> {
    let dir = fs::canonicalize(dir).map_err(|e| color_eyre::eyre::eyre!("{dir}: {e}"))?;
    let project = project.unwrap_or_else(|| stack::guess_project(&dir));
    let files = stack::detect_compose_files(&project);
    let added = store.add_stack(name, &dir, &project, &files, None)?;
    if let Err(e) = stack::model(&added) {
        store.delete_stack(name)?;
        return Err(e.wrap_err("compose no pudo leer el proyecto; no se registró"));
    }
    let containers = stack::container_count(&project);
    Ok(if containers == 0 {
        format!("✓ stack {name} registrado — aviso: ningún contenedor usa el proyecto '{project}'")
    } else {
        format!("✓ stack {name} registrado (proyecto {project}, {containers} contenedores)")
    })
}

fn env_target_for(store: &Store, cfg: &Config, env: &EnvRef) -> Result<envfile::Target> {
    let app = store
        .list_apps()?
        .into_iter()
        .find(|a| a.client_slug == env.client && a.slug == env.slug)
        .ok_or_else(|| color_eyre::eyre::eyre!("app no encontrada"))?;
    envfile::target(cfg, store, &app, env.role.as_deref())
}

/// Guarda una variable (renombrándola si cambió la clave) y resume el cambio.
fn save_env_var(
    store: &Store,
    cfg: &Config,
    env: &EnvRef,
    key: &str,
    value: &str,
) -> Result<String> {
    let target = env_target_for(store, cfg, env)?;
    let mut file = envfile::load(&target.path)?;
    if !env.key.is_empty() && env.key != key {
        file.unset(&env.key);
    }
    file.set(key, value)?;
    let changes = envfile::save(&target.path, &file)?;
    Ok(saved_message(&changes))
}

fn unset_env_var(store: &Store, cfg: &Config, env: &EnvRef) -> Result<String> {
    let target = env_target_for(store, cfg, env)?;
    let mut file = envfile::load(&target.path)?;
    file.unset(&env.key);
    let changes = envfile::save(&target.path, &file)?;
    Ok(saved_message(&changes))
}

fn saved_message(changes: &envfile::Diff) -> String {
    if changes.is_empty() {
        "sin cambios".to_string()
    } else {
        format!("✓ guardado ({}) — A: aplicar", changes.summary())
    }
}

/// Volcado de MariaDB/MySQL (bases de ISPConfig incluidas) a una carpeta que
/// entra en el respaldo.
const PRE_COMMAND_HINT: &str = "mkdir -p /var/backups/hostingctl && mysqldump --defaults-file=/etc/mysql/debian.cnf --single-transaction --routines --events --all-databases > /var/backups/hostingctl/mysql.sql";

const PATH_STYLE: &str = "endpoint/bucket (SeaweedFS, MinIO, Wasabi)";
const VIRTUAL_HOST: &str = "bucket.endpoint";

fn offsite_timer_enabled() -> bool {
    schedule::job_status(&schedule::OFFSITE_BACKUP)
        .map(|s| s.enabled)
        .unwrap_or(false)
}

/// `7/4/6` → (diarios, semanales, mensuales).
fn parse_retention(value: &str) -> Option<(u32, u32, u32)> {
    let parts: Vec<u32> = value
        .split('/')
        .map(|p| p.trim().parse().ok())
        .collect::<Option<_>>()?;
    match parts.as_slice() {
        [d, w, m] => Some((*d, *w, *m)),
        _ => None,
    }
}

/// El formulario de almacenamiento → configuración; la secret vacía y la
/// contraseña del repositorio se conservan de la actual.
fn offsite_from_form(
    data: &[String],
    current: Option<&offsite::OffsiteConfig>,
) -> std::result::Result<offsite::OffsiteConfig, String> {
    let current = current.cloned().unwrap_or_default();
    let kind = offsite::StorageKind::parse(&data[0]).map_err(|e| e.to_string())?;
    let (keep_daily, keep_weekly, keep_monthly) = parse_retention(&data[11])
        .ok_or_else(|| "retención: tres números, p. ej. 7/4/6".to_string())?;
    let upload_limit_mb = data[12]
        .trim()
        .parse()
        .map_err(|_| "tope de subida: un número de MB/s, 0 = sin tope".to_string())?;
    let off = offsite::OffsiteConfig {
        kind,
        endpoint: data[1].clone(),
        region: if data[2].is_empty() {
            current.region.clone()
        } else {
            data[2].clone()
        },
        bucket: data[3].clone(),
        prefix: data[4].clone(),
        access_key_id: data[5].clone(),
        secret_access_key: if data[6].is_empty() {
            current.secret_access_key.clone()
        } else {
            data[6].clone()
        },
        path_style: data[7] == PATH_STYLE,
        local_path: data[8].clone(),
        password: current.password.clone(),
        paths: offsite::split_list(&data[9]),
        excludes: offsite::split_list(&data[10]),
        keep_daily,
        keep_weekly,
        keep_monthly,
        upload_limit_mb,
        pre_command: data[13].trim().to_string(),
    };
    // backup_problems ya incluye los del almacenamiento; sin inicializar es normal aquí.
    let problems: Vec<String> = off
        .backup_problems()
        .into_iter()
        .filter(|p| !p.contains("inicializado"))
        .collect();
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    Ok(off)
}

fn rand_secret() -> String {
    use rand::distr::{Alphanumeric, SampleString};
    Alphanumeric.sample_string(&mut rand::rng(), 48)
}

/// Corre `hostingctl <args>` con la terminal real (fuera de la TUI) y devuelve
/// un resumen para mostrar al volver.
fn run_outside_tui(args: &[String]) -> String {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return format!("error: {e}"),
    };
    let output = std::process::Command::new(exe)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stdin(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .output();
    match output {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let first = text.lines().next().unwrap_or("").to_string();
            if !out.status.success() {
                format!("error: el editor terminó con {}", out.status)
            } else if first.is_empty() || first == "sin cambios" {
                "sin cambios".to_string()
            } else {
                // `<ruta>: + A ~ B`
                let summary = first.split_once(": ").map(|(_, s)| s).unwrap_or(&first);
                format!("✓ guardado ({summary}) — A: aplicar")
            }
        }
        Err(e) => format!("error: {e}"),
    }
}

/// Corre `hostingctl <args>` en segundo plano y muestra su salida línea a línea.
fn spawn_cli_job(args: Vec<String>, title: String, ok: &str, fail: &str) -> Modal {
    let (tx, rx) = mpsc::channel();
    let (ok, fail) = (ok.to_string(), fail.to_string());
    std::thread::spawn(move || {
        let spawned = std::env::current_exe().and_then(|exe| {
            std::process::Command::new(exe)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
        });
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                let _ = tx.send(JobEvent::Done {
                    success: false,
                    title: fail,
                    lines: vec![format!("no se pudo ejecutar hostingctl: {e}")],
                });
                return;
            }
        };
        let stderr = child.stderr.take();
        let err_tx = tx.clone();
        let err_thread = std::thread::spawn(move || {
            if let Some(stderr) = stderr {
                for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
                    let _ = err_tx.send(JobEvent::Line(line));
                }
            }
        });
        if let Some(stdout) = child.stdout.take() {
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                let _ = tx.send(JobEvent::Line(line));
            }
        }
        let _ = err_thread.join();
        let status = child.wait();
        let success = status.as_ref().is_ok_and(|s| s.success());
        let _ = tx.send(JobEvent::Done {
            success,
            title: if success { ok } else { fail },
            lines: vec![
                String::new(),
                match status {
                    Ok(s) => s.to_string(),
                    Err(e) => format!("error: {e}"),
                },
            ],
        });
    });
    Modal::Job(JobModal {
        title,
        lines: Vec::new(),
        done: false,
        success: false,
        rx,
    })
}

fn set_modal_error(modal: &mut Modal, err: String) {
    if let Modal::Form { error, .. } = modal {
        *error = Some(err);
    }
}

fn rand_password() -> String {
    use rand::distr::{Alphanumeric, SampleString};
    Alphanumeric.sample_string(&mut rand::rng(), 32)
}

fn optional_path(value: &str) -> Option<PathBuf> {
    if value.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(value.trim()))
    }
}

fn optional_string(value: &str) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value.trim().to_string())
    }
}

fn wp_options_from_base(
    cfg: &Config,
    client: &str,
    slug: &str,
    domain: &str,
    db_server: &str,
    mode: wp::ProvisionMode,
) -> wp::ProvisionOptions {
    wp::ProvisionOptions {
        client: client.to_string(),
        slug: slug.to_string(),
        domain: domain.to_string(),
        db_server: db_server.to_string(),
        mode,
        bundle: None,
        archive: None,
        dump: None,
        reuse_existing_files: false,
        old_domain: None,
        sites_dir: cfg.wp_sites_dir.clone(),
        network: cfg.wp_network.clone(),
        image: cfg.wp_image.clone(),
        cli_image: cfg.wp_cli_image.clone(),
        db_user_host: "%".to_string(),
        wp_db_host: None,
        apply_caddy: true,
        reload_caddy: true,
    }
}

fn encode_wp_base(client: &str, slug: &str, domain: &str, db_server: &str) -> String {
    [client, slug, domain, db_server].join("\n")
}

fn decode_wp_base(payload: &str) -> Option<(String, String, String, String)> {
    let mut parts = payload.lines();
    Some((
        parts.next()?.to_string(),
        parts.next()?.to_string(),
        parts.next()?.to_string(),
        parts.next()?.to_string(),
    ))
}

fn spawn_wp_job(opts: wp::ProvisionOptions, title: String) -> Modal {
    let (tx, rx) = mpsc::channel();
    let args = wp_provision_args(&opts);
    let initial_lines = vec![
        format!("cliente/app: {}/{}", opts.client, opts.slug),
        format!("domain:      {}", opts.domain),
        format!("db server:   {}", opts.db_server),
        format!("mode:        {:?}", opts.mode),
        format!("image:       {}", opts.image),
        "iniciando provision async con salida capturada...".to_string(),
    ];
    std::thread::spawn(move || {
        let _ = tx.send(JobEvent::Line(
            "ejecutando hostingctl wp provision...".to_string(),
        ));
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                let _ = tx.send(JobEvent::Done {
                    success: false,
                    title: "✗ WordPress falló".to_string(),
                    lines: vec![format!("no se pudo resolver executable actual: {e}")],
                });
                return;
            }
        };

        let output = match std::process::Command::new(exe)
            .args(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
        {
            Ok(output) => output,
            Err(e) => {
                let _ = tx.send(JobEvent::Done {
                    success: false,
                    title: "✗ WordPress falló".to_string(),
                    lines: vec![format!("no se pudo ejecutar hostingctl: {e}")],
                });
                return;
            }
        };

        let mut lines = Vec::new();
        push_output_lines(&mut lines, "stdout", &output.stdout);
        push_output_lines(&mut lines, "stderr", &output.stderr);
        if lines.is_empty() {
            lines.push("sin output".to_string());
        }
        let success = output.status.success();
        lines.push(String::new());
        lines.push(format!("exit status: {}", output.status));
        let _ = tx.send(JobEvent::Done {
            success,
            title: if success {
                "✓ WordPress Provisionado".to_string()
            } else {
                "✗ WordPress falló".to_string()
            },
            lines,
        });
    });
    Modal::Job(JobModal {
        title,
        lines: initial_lines,
        done: false,
        success: false,
        rx,
    })
}

fn wp_provision_args(opts: &wp::ProvisionOptions) -> Vec<String> {
    let mut args = vec![
        "wp".to_string(),
        "provision".to_string(),
        opts.client.clone(),
        opts.slug.clone(),
        "--domain".to_string(),
        opts.domain.clone(),
        "--db-server".to_string(),
        opts.db_server.clone(),
        "--mode".to_string(),
        match opts.mode {
            wp::ProvisionMode::Fresh => "fresh".to_string(),
            wp::ProvisionMode::Existing => "existing".to_string(),
        },
    ];

    push_optional_path_arg(&mut args, "--bundle", opts.bundle.as_ref());
    push_optional_path_arg(&mut args, "--archive", opts.archive.as_ref());
    push_optional_path_arg(&mut args, "--dump", opts.dump.as_ref());
    if opts.reuse_existing_files {
        args.push("--reuse-existing-files".to_string());
    }
    if let Some(old_domain) = &opts.old_domain {
        args.push("--old-domain".to_string());
        args.push(old_domain.clone());
    }
    args.push("--sites-dir".to_string());
    args.push(opts.sites_dir.display().to_string());
    args.push("--network".to_string());
    args.push(opts.network.clone());
    args.push("--image".to_string());
    args.push(opts.image.clone());
    args.push("--cli-image".to_string());
    args.push(opts.cli_image.clone());
    args.push("--db-user-host".to_string());
    args.push(opts.db_user_host.clone());
    if let Some(wp_db_host) = &opts.wp_db_host {
        args.push("--wp-db-host".to_string());
        args.push(wp_db_host.clone());
    }
    if !opts.apply_caddy {
        args.push("--no-apply-caddy".to_string());
    }
    if !opts.reload_caddy {
        args.push("--no-reload-caddy".to_string());
    }
    args
}

fn push_optional_path_arg(args: &mut Vec<String>, flag: &str, path: Option<&PathBuf>) {
    if let Some(path) = path {
        args.push(flag.to_string());
        args.push(path.display().to_string());
    }
}

fn push_output_lines(lines: &mut Vec<String>, label: &str, bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines.push(format!("[{label}]"));
    for line in text.lines() {
        push_wrapped_line(lines, line, 140);
    }
}

fn push_wrapped_line(lines: &mut Vec<String>, line: &str, width: usize) {
    if line.chars().count() <= width {
        lines.push(line.to_string());
        return;
    }
    let mut current = String::new();
    for ch in line.chars() {
        current.push(ch);
        if current.chars().count() >= width {
            lines.push(current);
            current = String::new();
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
}

fn spawn_logs_modal(app: &HostingApp) -> Result<LogsModal> {
    let container = docker::app_container(&app.upstream)
        .ok_or_else(|| color_eyre::eyre::eyre!("app no apunta a contenedor local"))?;
    let (child, rx) = spawn_log_stream(&container, 300)?;
    Ok(LogsModal {
        title: format!(" Logs {}/{} — {} ", app.client_slug, app.slug, container),
        container,
        lines: Vec::new(),
        query: String::new(),
        filter_active: false,
        follow: true,
        paused: false,
        rx,
        child: Some(child),
    })
}

fn spawn_log_stream(
    container: &str,
    tail: usize,
) -> Result<(std::process::Child, mpsc::Receiver<String>)> {
    let mut child = docker::spawn_logs(container, tail, true)?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel();
    if let Some(out) = stdout {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
    }
    if let Some(err) = stderr {
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
    }
    Ok((child, rx))
}

fn clear_logs_modal(logs: &mut LogsModal) {
    logs.lines.clear();
    while logs.rx.try_recv().is_ok() {}
    if let Some(mut child) = logs.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    match spawn_log_stream(&logs.container, 0) {
        Ok((child, rx)) => {
            logs.child = Some(child);
            logs.rx = rx;
        }
        Err(e) => logs.lines.push(format!("error reiniciando logs: {e}")),
    }
}

fn spawn_shell_modal(app: &HostingApp, area: Rect) -> Result<ShellModal> {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let container = docker::app_container(&app.upstream)
        .ok_or_else(|| color_eyre::eyre::eyre!("app no apunta a contenedor local"))?;
    let rows = area.height.saturating_sub(4).max(5);
    let cols = area.width.saturating_sub(4).max(20);
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| color_eyre::eyre::eyre!(e.to_string()))?;
    let mut cmd = CommandBuilder::new("docker");
    cmd.args([
        "exec",
        "-it",
        "-e",
        "TERM=xterm-256color",
        "-e",
        "COLORTERM=truecolor",
        &container,
        "sh",
        "-lc",
        "if command -v bash >/dev/null 2>&1; then exec bash -il; else exec sh -i; fi",
    ]);
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| color_eyre::eyre::eyre!(e.to_string()))?;
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| color_eyre::eyre::eyre!(e.to_string()))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|e| color_eyre::eyre::eyre!(e.to_string()))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = tx.send(buf[..n].to_vec());
                }
            }
        }
    });
    Ok(ShellModal {
        title: format!(
            " Shell {}/{} — {}  Ctrl+Q: salir ",
            app.client_slug, app.slug, container
        ),
        parser: vt100::Parser::new(rows, cols, 2_000),
        rx,
        master: pair.master,
        writer,
        child,
        rows,
        cols,
    })
}

struct TerminalRestoreGuard {
    active: bool,
}

impl TerminalRestoreGuard {
    fn new() -> Self {
        Self { active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
        }
    }
}

// ── Main loop ─────────────────────────────────────────────────────────────────

pub fn run(store: &Store, cfg: &Config) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut restore_guard = TerminalRestoreGuard::new();
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let mut state = TuiState::load(store, cfg)?;

    let result = loop {
        let now = std::time::Instant::now();
        if now.duration_since(state.last_sys_refresh) >= std::time::Duration::from_secs(3) {
            state.sys_info = load_sys_info();
            state.last_sys_refresh = now;
        }
        state.poll_modal_streams(store, cfg);

        terminal.draw(|frame| draw(frame, &mut state))?;

        if event::poll(std::time::Duration::from_millis(250))? {
            if let Event::Key(key) = event::read()? {
                // q/Esc solo sale si no hay modal ni filtro activo
                if (key.code == KeyCode::Char('q') || key.code == KeyCode::Esc)
                    && matches!(state.modal, Modal::None)
                    && !state.filter_active
                {
                    break Ok(());
                }
                let result = if state.filter_active && matches!(state.modal, Modal::None) {
                    handle_filter_key(&mut state, key.code);
                    Ok(())
                } else {
                    match &state.modal {
                        Modal::None => {
                            let (w, h) = crossterm::terminal::size()?;
                            handle_main_key(&mut state, key.code, store, cfg, Rect::new(0, 0, w, h))
                        }
                        Modal::Form { .. } => handle_form_key(&mut state, key.code, store, cfg),
                        Modal::Confirm { .. } => {
                            handle_confirm_key(&mut state, key.code, store, cfg)
                        }
                        Modal::Result { .. } => {
                            handle_result_key(&mut state, key.code);
                            Ok(())
                        }
                        Modal::Job(_) => {
                            handle_job_key(&mut state, key.code);
                            Ok(())
                        }
                        Modal::Logs(_) => {
                            handle_logs_key(&mut state, key.code);
                            Ok(())
                        }
                        Modal::Shell(_) => handle_shell_key(&mut state, key),
                        Modal::Env(_) => handle_env_key(&mut state, key.code, store, cfg),
                        Modal::Stack(_) => handle_stack_key(&mut state, key.code, store),
                    }
                };
                if let Err(e) = result {
                    state.status = format!("error: {e}");
                }
                if let Some((args, reopen)) = state.editor_request.take() {
                    disable_raw_mode()?;
                    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
                    let outcome = run_outside_tui(&args);
                    enable_raw_mode()?;
                    execute!(terminal.backend_mut(), EnterAlternateScreen)?;
                    terminal.clear()?;
                    match reopen {
                        Reopen::Env(payload) => {
                            let env = decode_env_payload(&payload);
                            state.show_env(
                                store,
                                cfg,
                                &env.client,
                                &env.slug,
                                env.role.as_deref(),
                                Some(outcome),
                            );
                        }
                        Reopen::Stack(name) => {
                            state.show_stack(store, &name, StackView::Vars, Some(outcome))
                        }
                    }
                }
            }
        }
    };

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    restore_guard.disarm();
    result
}

// ── Drawing ───────────────────────────────────────────────────────────────────

fn draw(frame: &mut Frame, state: &mut TuiState) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);
    draw_tabs(frame, state, chunks[0]);
    match state.tab {
        ActiveTab::Dashboard => draw_dashboard(frame, state, chunks[1]),
        ActiveTab::Clients => draw_clients(frame, state, chunks[1]),
        ActiveTab::Apps => draw_apps(frame, state, chunks[1]),
        ActiveTab::Databases => draw_databases(frame, state, chunks[1]),
        ActiveTab::Backups => draw_backups(frame, state, chunks[1]),
        ActiveTab::Ssh => draw_ssh(frame, state, chunks[1]),
        ActiveTab::Stacks => draw_stacks(frame, state, chunks[1]),
    }
    draw_statusbar(frame, state, chunks[2]);
    draw_modal(frame, &mut state.modal, area);
}

fn draw_tabs(frame: &mut Frame, state: &TuiState, area: Rect) {
    let ok = state.doctor_checks.iter().filter(|c| c.ok).count();
    let fail = state.doctor_checks.iter().filter(|c| !c.ok).count();
    let d_label = if !state.doctor_loaded {
        "1 Dashboard".to_string()
    } else if fail > 0 {
        format!("1 Dashboard ✗{fail}")
    } else {
        format!("1 Dashboard ✓{ok}")
    };
    let titles: Vec<Line> = vec![
        Line::from(d_label),
        Line::from("2 Clients"),
        Line::from("3 Apps"),
        Line::from("4 Databases"),
        Line::from("5 Backups"),
        Line::from(format!("6 SSH ({})", state.ssh_users.len())),
        Line::from(format!("7 Stacks ({})", state.stacks.len())),
    ];
    frame.render_widget(
        Tabs::new(titles)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Nubit Hosting Panel "),
            )
            .select(state.tab.index())
            .style(Style::default().fg(Color::White))
            .highlight_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        area,
    );
}

fn draw_statusbar(frame: &mut Frame, state: &TuiState, area: Rect) {
    let (msg, style) = if state.filter_active {
        (
            format!(
                "  / filtrar: {}▌   Enter: confirmar   Esc: limpiar",
                state.filter_query
            ),
            Style::default().fg(Color::Cyan),
        )
    } else if !state.filter_query.is_empty() {
        (
            format!(
                "  Filtro activo: '{}'   / para cambiar   Esc para limpiar   {}",
                state.filter_query,
                match state.tab {
                    ActiveTab::Clients => "↑↓: nav   a/e/d   q: quit",
                    ActiveTab::Apps => "↑↓: nav   a/e/d   Tab: aliases   q: quit",
                    _ => "↑↓: nav   q: quit",
                }
            ),
            Style::default().fg(Color::Yellow),
        )
    } else if !state.status.is_empty() {
        (state.status.clone(), Style::default().fg(Color::DarkGray))
    } else {
        let hint = match state.tab {
            ActiveTab::Clients => {
                "  1-7: tab   ↑↓: nav   a: add   e: edit   d: delete   /: filtrar   r: refresh   q: quit"
            }
            ActiveTab::Apps => match state.app_focus {
                AppFocus::Apps => {
                    "  Tab: aliases   ↑↓: nav   a/e/d   v: variables   w: wp   l: logs   s: shell   /: filtrar   c: caddy   r: refresh   q: quit"
                }
                AppFocus::Aliases => {
                    "  Tab: apps   ↑↓: nav   a: add alias   d: delete alias   c: caddy   r: refresh   q: quit"
                }
            },
            ActiveTab::Databases => match state.db_focus {
                DbFocus::Servers => {
                    "  Tab: foco grants   ↑↓: nav   a: add server   p: provisionar   r: refresh   q: quit"
                }
                DbFocus::Grants => {
                    "  Tab: foco servers   ↑↓: nav   e: reset password   m: mover/reasignar   r: refresh   q: quit"
                }
            },
            ActiveTab::Backups => {
                "  a: backup de DB   Enter: restaurar   o: almacenamiento   i: inicializar   b: respaldar   s: snapshots   t: auto on/off   q: quit"
            }
            ActiveTab::Dashboard => "  1-7: tab   r: refresh   q: quit",
            ActiveTab::Stacks => {
                "  ↑↓: nav   Enter/v: variables y secretos   a: registrar stack   d: olvidar   r: refresh   q: quit"
            }
            ActiveTab::Ssh => match state.ssh_focus {
                SshFocus::Users => {
                    "  Tab: claves   ↑↓: nav   a: add user   e: edit   d: delete   /: filtrar   r: refresh   q: quit"
                }
                SshFocus::Keys => {
                    "  Tab: users   ↑↓: nav   a: add clave   d: delete clave   r: refresh   q: quit"
                }
            },
        };
        (hint.to_string(), Style::default().fg(Color::DarkGray))
    };
    frame.render_widget(Paragraph::new(msg).style(style), area);
}

fn draw_dashboard(frame: &mut Frame, state: &TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(area);

    let si = &state.sys_info;
    let (cpu_bar, cpu_color) = pct_bar(si.cpu_usage_pct as u64, 100, 14);
    let (ram_bar, ram_color) = pct_bar(si.ram_used, si.ram_total, 14);
    let (disk_bar, disk_color) = pct_bar(si.disk_used, si.disk_total, 14);

    let mut left: Vec<Line> = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  Host:  ", Style::default().fg(Color::Gray)),
            Span::styled(
                si.hostname.clone(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("  IP:    ", Style::default().fg(Color::Gray)),
            Span::styled(si.primary_ip.clone(), Style::default().fg(Color::Cyan)),
        ]),
        Line::from(vec![
            Span::styled("  Load:  ", Style::default().fg(Color::Gray)),
            Span::styled(si.load_avg.clone(), Style::default().fg(Color::White)),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("  CPU:   ", Style::default().fg(Color::Gray)),
            Span::styled(cpu_bar, Style::default().fg(cpu_color)),
        ]),
        Line::from(vec![
            Span::styled("  RAM:   ", Style::default().fg(Color::Gray)),
            Span::styled(ram_bar, Style::default().fg(ram_color)),
            Span::styled(
                format!(" {}/{}", fmt_bytes(si.ram_used), fmt_bytes(si.ram_total)),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Disk:  ", Style::default().fg(Color::Gray)),
            Span::styled(disk_bar, Style::default().fg(disk_color)),
            Span::styled(
                format!(" {}/{}", fmt_bytes(si.disk_used), fmt_bytes(si.disk_total)),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled(
            "  Panel:",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )]),
        Line::from(""),
        Line::from(vec![
            Span::styled("  Clients:    ", Style::default().fg(Color::Gray)),
            Span::styled(
                state.clients.len().to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Apps:       ", Style::default().fg(Color::Gray)),
            Span::styled(
                state.apps.len().to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("  DB Servers: ", Style::default().fg(Color::Gray)),
            Span::styled(
                state.db_servers.len().to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Backups:    ", Style::default().fg(Color::Gray)),
            Span::styled(
                state.backups.len().to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
    ];
    if !state.db_servers.is_empty() {
        left.push(Line::from(""));
        for s in &state.db_servers {
            left.push(Line::from(format!(
                "    {} ({}) {}:{}",
                s.name, s.kind, s.host, s.port
            )));
        }
    }
    frame.render_widget(
        Paragraph::new(left).block(Block::default().borders(Borders::ALL).title(" Sistema ")),
        chunks[0],
    );

    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(10), Constraint::Min(0)])
        .split(chunks[1]);

    let container_apps: Vec<(&HostingApp, String)> = state
        .apps
        .iter()
        .filter_map(|app| docker::app_container(&app.upstream).map(|name| (app, name)))
        .collect();
    let running = container_apps
        .iter()
        .filter(|(app, _)| {
            state
                .container_status
                .get(&app.id)
                .is_some_and(|status| status == "running")
        })
        .count();
    let known_down = container_apps
        .iter()
        .filter(|(app, _)| {
            state
                .container_status
                .get(&app.id)
                .is_some_and(|status| status != "running")
        })
        .count();
    let unknown = container_apps.len().saturating_sub(running + known_down);
    let mut container_lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  Running: ", Style::default().fg(Color::Gray)),
            Span::styled(
                running.to_string(),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  Down: ", Style::default().fg(Color::Gray)),
            Span::styled(
                known_down.to_string(),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  Unknown: ", Style::default().fg(Color::Gray)),
            Span::styled(
                unknown.to_string(),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
    ];
    for (app, container) in container_apps.iter().take(5) {
        let status = state
            .container_status
            .get(&app.id)
            .map(String::as_str)
            .unwrap_or("unknown");
        let (marker, color) = match status {
            "running" => ("●", Color::Green),
            "unknown" => ("?", Color::Yellow),
            _ => ("●", Color::Red),
        };
        container_lines.push(Line::from(vec![
            Span::styled(format!("  {marker} "), Style::default().fg(color)),
            Span::styled(
                format!("{}/{}", app.client_slug, app.slug),
                Style::default().fg(Color::White),
            ),
            Span::styled(
                format!(" — {container} ({status})"),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    if container_apps.len() > 5 {
        container_lines.push(Line::from(format!("  … {} más", container_apps.len() - 5)));
    }
    if container_apps.is_empty() {
        container_lines.push(Line::from("  Sin apps con upstream de contenedor local"));
    }
    frame.render_widget(
        Paragraph::new(container_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Contenedores "),
        ),
        right_chunks[0],
    );

    let doctor_lines: Vec<Line> = if !state.doctor_loaded {
        vec![Line::from("  Ejecutando checks...")]
    } else {
        std::iter::once(Line::from(""))
            .chain(state.doctor_checks.iter().map(|c| {
                let (m, color) = if c.ok {
                    ("✓", Color::Green)
                } else {
                    ("✗", Color::Red)
                };
                Line::from(vec![
                    Span::styled(
                        format!("  {m} "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(c.name.clone(), Style::default().fg(Color::White)),
                    Span::styled(
                        format!(" — {}", c.detail),
                        Style::default().fg(Color::DarkGray),
                    ),
                ])
            }))
            .collect()
    };
    let ok = state.doctor_checks.iter().filter(|c| c.ok).count();
    let fail = state.doctor_checks.iter().filter(|c| !c.ok).count();
    let dtitle = if state.doctor_loaded {
        format!(" Doctor — {ok} ok / {fail} fail ")
    } else {
        " Doctor ".to_string()
    };
    frame.render_widget(
        Paragraph::new(doctor_lines).block(Block::default().borders(Borders::ALL).title(dtitle)),
        right_chunks[1],
    );
}

fn draw_clients(frame: &mut Frame, state: &mut TuiState, area: Rect) {
    let clients = state.filtered_clients();
    let filter_indicator = if !state.filter_query.is_empty() {
        format!(" [{}/{}]", clients.len(), state.clients.len())
    } else {
        String::new()
    };
    let header = Row::new(vec!["Slug", "Name", "Email", "Notas", "Created"])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);
    let rows: Vec<Row> = clients
        .iter()
        .map(|c| {
            let notes_preview = c.notes.as_deref().unwrap_or("");
            let notes_display = if notes_preview.len() > 22 {
                format!("{}…", &notes_preview[..21])
            } else {
                notes_preview.to_string()
            };
            Row::new(vec![
                Cell::from(c.slug.clone()),
                Cell::from(c.name.clone()),
                Cell::from(c.email.clone().unwrap_or_default()),
                Cell::from(notes_display).style(Style::default().fg(Color::DarkGray)),
                Cell::from(c.created_at.format("%Y-%m-%d").to_string()),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(18),
            Constraint::Percentage(28),
            Constraint::Percentage(25),
            Constraint::Percentage(20),
            Constraint::Percentage(9),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(format!(
        " Clients ({}){}  / para filtrar ",
        state.clients.len(),
        filter_indicator
    )))
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(table, area, &mut state.clients_table);
}

fn draw_apps(frame: &mut Frame, state: &mut TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(area);

    let apps_focused = state.app_focus == AppFocus::Apps;
    let focused_style = Style::default().fg(Color::Cyan);
    let normal_style = Style::default().fg(Color::DarkGray);

    // ── Panel apps ────────────────────────────────────────────────
    let filtered_apps = state.filtered_apps_view();
    let filter_indicator = if !state.filter_query.is_empty() {
        format!(" [{}/{}]", filtered_apps.len(), state.apps.len())
    } else {
        String::new()
    };
    let header = Row::new(vec!["", "Client", "App", "Domain", "Upstream", "Created"])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);
    let rows: Vec<Row> = filtered_apps
        .iter()
        .map(|a| {
            let alias_count = state.aliases.iter().filter(|al| al.app_id == a.id).count();
            let domain_cell = if alias_count > 0 {
                format!("{} +{}", a.domain, alias_count)
            } else {
                a.domain.clone()
            };
            let (status_sym, status_color) =
                match state.container_status.get(&a.id).map(String::as_str) {
                    Some("running") => ("▲", Color::Green),
                    Some("exited") | Some("dead") => ("▼", Color::Red),
                    Some(_) => ("●", Color::Yellow),
                    None => (" ", Color::DarkGray),
                };
            Row::new(vec![
                Cell::from(status_sym).style(Style::default().fg(status_color)),
                Cell::from(a.client_slug.clone()),
                Cell::from(a.slug.clone()),
                Cell::from(domain_cell),
                Cell::from(a.upstream.clone()),
                Cell::from(a.created_at.format("%Y-%m-%d").to_string()),
            ])
        })
        .collect();
    let apps_title = if apps_focused {
        format!(
            " Apps ({}){}  ● — a: add  e: edit  d: delete  Tab: aliases ",
            state.apps.len(),
            filter_indicator
        )
    } else {
        format!(
            " Apps ({}){}  — Tab: focus  /: filtrar ",
            state.apps.len(),
            filter_indicator
        )
    };
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(3),
            Constraint::Percentage(13),
            Constraint::Percentage(11),
            Constraint::Percentage(33),
            Constraint::Percentage(27),
            Constraint::Percentage(10),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(apps_title)
            .border_style(if apps_focused {
                focused_style
            } else {
                normal_style
            }),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(table, chunks[0], &mut state.apps_table);

    // ── Panel aliases ──────────────────────────────────────────────
    let filtered_aliases: Vec<&DomainAlias> = state.filtered_aliases();
    let aliases_focused = state.app_focus == AppFocus::Aliases;
    let selected_app_name = state
        .selected_app()
        .map(|a| format!("{}/{}", a.client_slug, a.slug));

    let aliases_title = match (&selected_app_name, aliases_focused) {
        (Some(name), true) => format!(
            " Dominios Alias ● {} ({}) — a: add  d: delete ",
            name,
            filtered_aliases.len()
        ),
        (Some(name), false) => format!(
            " Dominios Alias {} ({}) — Tab: focus ",
            name,
            filtered_aliases.len()
        ),
        (None, _) => " Dominios Alias — selecciona una app ↑↓ ".to_string(),
    };

    let alias_header = Row::new(vec!["Dominio Alias", "Agregado"])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);
    let alias_rows: Vec<Row> = filtered_aliases
        .iter()
        .map(|al| {
            Row::new(vec![
                Cell::from(al.domain.clone()),
                Cell::from(al.created_at.format("%Y-%m-%d").to_string()),
            ])
        })
        .collect();
    let aliases_table = Table::new(
        alias_rows,
        [Constraint::Percentage(82), Constraint::Percentage(18)],
    )
    .header(alias_header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(aliases_title)
            .border_style(if aliases_focused {
                focused_style
            } else {
                normal_style
            }),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(aliases_table, chunks[1], &mut state.aliases_table);
}

fn draw_databases(frame: &mut Frame, state: &mut TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(area);

    let servers_focused = state.db_focus == DbFocus::Servers;
    let focused_style = Style::default().fg(Color::Cyan);
    let normal_style = Style::default().fg(Color::DarkGray);

    let server_header = Row::new(vec!["Name", "Kind", "Host", "Port"])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);
    let server_rows: Vec<Row> = state
        .db_servers
        .iter()
        .map(|s| {
            Row::new(vec![
                Cell::from(s.name.clone()),
                Cell::from(s.kind.clone()),
                Cell::from(s.host.clone()),
                Cell::from(s.port.to_string()),
            ])
        })
        .collect();
    let servers_title = if servers_focused {
        " DB Servers ● — a: add  p: provision "
    } else {
        " DB Servers — Tab: focus "
    };
    let servers_table = Table::new(
        server_rows,
        [
            Constraint::Percentage(30),
            Constraint::Percentage(20),
            Constraint::Percentage(35),
            Constraint::Percentage(15),
        ],
    )
    .header(server_header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(servers_title)
            .border_style(if servers_focused {
                focused_style
            } else {
                normal_style
            }),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(servers_table, chunks[0], &mut state.db_table);

    let filtered_grants: Vec<&DatabaseGrant> = state.filtered_grants();
    let grants_focused = state.db_focus == DbFocus::Grants;
    let selected_server_name = state
        .db_table
        .selected()
        .and_then(|i| state.db_servers.get(i))
        .map(|s| s.name.clone());
    let grants_title_str = match (&selected_server_name, grants_focused) {
        (Some(name), true) => format!(
            " Grants ● {} ({}) — e: reset pw ",
            name,
            filtered_grants.len()
        ),
        (Some(name), false) => {
            format!(" Grants {} ({}) — Tab: focus ", name, filtered_grants.len())
        }
        (None, _) => format!(" Grants ({}) ", filtered_grants.len()),
    };
    let grant_header = Row::new(vec!["Client", "App", "Env", "Database", "User", "Host"])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);
    let grant_rows: Vec<Row> = filtered_grants
        .iter()
        .map(|g| {
            Row::new(vec![
                Cell::from(g.client_slug.clone()),
                Cell::from(g.app_slug.clone().unwrap_or_default()),
                Cell::from(g.env.clone()),
                Cell::from(g.db_name.clone()),
                Cell::from(g.username.clone()),
                Cell::from(g.host.clone()),
            ])
        })
        .collect();
    let grants_table = Table::new(
        grant_rows,
        [
            Constraint::Percentage(15),
            Constraint::Percentage(15),
            Constraint::Percentage(10),
            Constraint::Percentage(25),
            Constraint::Percentage(20),
            Constraint::Percentage(15),
        ],
    )
    .header(grant_header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(grants_title_str)
            .border_style(if grants_focused {
                focused_style
            } else {
                normal_style
            }),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(grants_table, chunks[1], &mut state.grants_table);
}

fn draw_backups(frame: &mut Frame, state: &mut TuiState, area: Rect) {
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(6), Constraint::Min(0)])
        .split(area);
    draw_offsite_summary(frame, state, parts[0]);
    let area = parts[1];
    let header = Row::new(vec!["Server", "Database", "File", "Size"])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);
    let rows: Vec<Row> = state
        .backups
        .iter()
        .map(|b| {
            Row::new(vec![
                Cell::from(b.server.clone()),
                Cell::from(b.database.clone()),
                Cell::from(b.filename.clone()),
                Cell::from(format_size(b.size_bytes)),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(15),
            Constraint::Percentage(30),
            Constraint::Percentage(40),
            Constraint::Percentage(15),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(format!(
        " Backups ({}) — a: nuevo   Enter: restaurar ",
        state.backups.len()
    )))
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(table, area, &mut state.backups_table);
}

fn draw_offsite_summary(frame: &mut Frame, state: &TuiState, area: Rect) {
    let dim = Style::default().fg(Color::DarkGray);
    let lines: Vec<Line> = match &state.offsite {
        None => vec![
            Line::from("Sin configurar: los archivos de este servidor no tienen copia afuera."),
            Line::from(Span::styled(
                "o: configurar el almacenamiento (Wasabi, SeaweedFS u otro S3, o un disco)",
                dim,
            )),
        ],
        Some(off) => {
            let (estado, color) = if !off.storage_problems().is_empty() {
                ("almacenamiento incompleto — o: completar", Color::Red)
            } else if off.password.is_empty() {
                ("sin inicializar — i: crear el repositorio", Color::Yellow)
            } else if !state.offsite_timer {
                (
                    "listo, sin respaldo automático — t: activarlo",
                    Color::Yellow,
                )
            } else {
                (
                    "respaldo automático activo (diario 02:30, poda los domingos)",
                    Color::Green,
                )
            };
            vec![
                Line::from(vec![
                    Span::raw(off.location()),
                    Span::raw("   "),
                    Span::styled(estado, Style::default().fg(color)),
                ]),
                Line::from(vec![
                    Span::styled("carpetas: ", dim),
                    Span::raw(if off.paths.is_empty() {
                        "-".to_string()
                    } else {
                        off.paths.join(", ")
                    }),
                    Span::styled("   excluir: ", dim),
                    Span::raw(if off.excludes.is_empty() {
                        "-".to_string()
                    } else {
                        off.excludes.join(", ")
                    }),
                ]),
                Line::from(vec![
                    Span::styled("retención: ", dim),
                    Span::raw(format!(
                        "{} diarios, {} semanales, {} mensuales",
                        off.keep_daily, off.keep_weekly, off.keep_monthly
                    )),
                    Span::styled("   b: respaldar ahora   s: snapshots", dim),
                ]),
                last_run_line(&state.offsite_last, !off.password.is_empty()),
            ]
        }
    };
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Respaldo fuera del servidor (rustic) "),
        ),
        area,
    );
}

/// El último respaldo: verde si es reciente, rojo si pasó una noche sin uno.
fn last_run_line(last: &offsite::LastRun, initialized: bool) -> Line<'static> {
    let health = last.health(chrono::Utc::now());
    let color = match health {
        offsite::Health::Fresh { .. } => Color::Green,
        offsite::Health::Stale { .. } => Color::Red,
        offsite::Health::NoRunsYet => Color::DarkGray,
    };
    if !initialized && health == offsite::Health::NoRunsYet {
        return Line::from("");
    }
    Line::from(Span::styled(health.describe(), Style::default().fg(color)))
}

fn draw_ssh(frame: &mut Frame, state: &mut TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(area);

    let users_focused = state.ssh_focus == SshFocus::Users;
    let focused_style = Style::default().fg(Color::Cyan);
    let normal_style = Style::default().fg(Color::DarkGray);

    let user_header = Row::new(vec![
        "Cliente", "App", "Username", "Shell", "Home Dir", "Creado",
    ])
    .style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )
    .height(1);
    let user_rows: Vec<Row> = state
        .ssh_users
        .iter()
        .map(|u| {
            Row::new(vec![
                Cell::from(u.client_slug.clone()),
                Cell::from(u.app_slug.clone().unwrap_or_else(|| "—".to_string())),
                Cell::from(u.username.clone()),
                Cell::from(u.shell.clone()),
                Cell::from(u.home_dir.clone()),
                Cell::from(u.created_at.format("%Y-%m-%d").to_string()),
            ])
        })
        .collect();
    let users_title = if users_focused {
        format!(
            " SSH Users ● ({}) — a: add  e: edit  d: delete ",
            state.ssh_users.len()
        )
    } else {
        format!(" SSH Users ({}) — Tab: focus ", state.ssh_users.len())
    };
    let users_table = Table::new(
        user_rows,
        [
            Constraint::Percentage(12),
            Constraint::Percentage(12),
            Constraint::Percentage(16),
            Constraint::Percentage(20),
            Constraint::Percentage(30),
            Constraint::Percentage(10),
        ],
    )
    .header(user_header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(users_title)
            .border_style(if users_focused {
                focused_style
            } else {
                normal_style
            }),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(users_table, chunks[0], &mut state.ssh_users_table);

    let filtered_keys: Vec<&SshKey> = state.filtered_ssh_keys();
    let keys_focused = state.ssh_focus == SshFocus::Keys;
    let selected_user_name = state.selected_ssh_user().map(|u| u.username.clone());

    let keys_title = match (&selected_user_name, keys_focused) {
        (Some(name), true) => format!(
            " SSH Keys ● {} ({}) — a: add  d: delete ",
            name,
            filtered_keys.len()
        ),
        (Some(name), false) => {
            format!(" SSH Keys {} ({}) — Tab: focus ", name, filtered_keys.len())
        }
        (None, _) => " SSH Keys — selecciona un usuario ↑↓ ".to_string(),
    };

    let key_header = Row::new(vec!["Etiqueta", "Tipo", "Comentario", "Creada"])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);
    let key_rows: Vec<Row> = filtered_keys
        .iter()
        .map(|k| {
            let parts: Vec<&str> = k.public_key.split_whitespace().collect();
            let key_type = parts.first().copied().unwrap_or("?");
            let comment = parts.get(2).copied().unwrap_or("");
            Row::new(vec![
                Cell::from(k.label.clone()),
                Cell::from(key_type.to_string()),
                Cell::from(comment.to_string()),
                Cell::from(k.created_at.format("%Y-%m-%d").to_string()),
            ])
        })
        .collect();
    let keys_table = Table::new(
        key_rows,
        [
            Constraint::Percentage(20),
            Constraint::Percentage(20),
            Constraint::Percentage(45),
            Constraint::Percentage(15),
        ],
    )
    .header(key_header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(keys_title)
            .border_style(if keys_focused {
                focused_style
            } else {
                normal_style
            }),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(keys_table, chunks[1], &mut state.ssh_keys_table);
}

// ── Modal rendering ───────────────────────────────────────────────────────────

fn draw_modal(frame: &mut Frame, modal: &mut Modal, area: Rect) {
    match modal {
        Modal::None => {}
        Modal::Form {
            title,
            fields,
            focus,
            error,
            ..
        } => {
            let full = (fields.len() * 4 + 4 + usize::from(error.is_some())) as u16;
            // Si no cabe, una línea por campo (draw_form lo detecta por la altura).
            let height = if full > area.height {
                (fields.len() + 5 + usize::from(error.is_some())) as u16
            } else {
                full
            };
            let popup = centered_rect(if full > area.height { 80 } else { 62 }, height, area);
            frame.render_widget(Clear, popup);
            draw_form(frame, title, fields, *focus, error.as_deref(), popup);
        }
        Modal::Confirm { message, .. } => {
            let lines = message.lines().count() as u16;
            let popup = centered_rect(54, lines + 5, area);
            frame.render_widget(Clear, popup);
            draw_confirm(frame, message, popup);
        }
        Modal::Result { title, lines } => {
            let height = (lines.len() + 5) as u16;
            let popup = centered_rect(60, height, area);
            frame.render_widget(Clear, popup);
            draw_result(frame, title, lines, popup);
        }
        Modal::Job(job) => draw_job_modal(frame, job, area),
        Modal::Logs(logs) => draw_logs_modal(frame, logs, area),
        Modal::Shell(shell) => draw_shell_modal(frame, shell, area),
        Modal::Env(env) => draw_env_modal(frame, env, area),
        Modal::Stack(st) => draw_stack_modal(frame, st, area),
    }
}

fn draw_env_modal(frame: &mut Frame, env: &mut EnvModal, area: Rect) {
    let popup = centered_rect(94, area.height.saturating_sub(2).max(12), area);
    frame.render_widget(Clear, popup);
    let pending = env.sync.iter().any(|(ok, _)| !ok);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(
            " Variables · {}/{} ",
            env.app.client_slug, env.app.slug
        ))
        .border_style(Style::default().fg(if pending { Color::Yellow } else { Color::Cyan }));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let footer_len = (env.sync.len() + env.warnings.len()) as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(footer_len),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let mut tabs: Vec<Span> = Vec::new();
    for (i, t) in env.targets.iter().enumerate() {
        let style = if i == env.idx {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        tabs.push(Span::styled(format!(" {} ", t.label), style));
        tabs.push(Span::raw(" "));
    }
    frame.render_widget(Paragraph::new(Line::from(tabs)), chunks[0]);
    let target = env.target();
    let exists = target.path.exists();
    frame.render_widget(
        Paragraph::new(format!(
            " {}{}",
            target.path.display(),
            if exists {
                ""
            } else {
                "  (no existe: se crea al guardar)"
            }
        ))
        .style(Style::default().fg(Color::DarkGray)),
        chunks[1],
    );

    let key_width = env
        .vars
        .iter()
        .map(|(k, _)| k.len())
        .max()
        .unwrap_or(5)
        .clamp(5, 40) as u16;
    let rows: Vec<Row> = env
        .vars
        .iter()
        .map(|(key, value)| {
            let shown = if env.reveal {
                value.clone()
            } else {
                envfile::masked(key, value)
            };
            let secret = envfile::is_secret(key, value);
            Row::new(vec![
                Cell::from(key.clone()).style(Style::default().fg(Color::White)),
                Cell::from(shown).style(Style::default().fg(if secret {
                    Color::Magenta
                } else {
                    Color::Gray
                })),
            ])
        })
        .collect();
    let empty = rows.is_empty();
    let table = Table::new(
        rows,
        [Constraint::Length(key_width + 2), Constraint::Min(10)],
    )
    .header(
        Row::new(vec![
            "Clave",
            if env.reveal {
                "Valor (visible)"
            } else {
                "Valor"
            },
        ])
        .style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("▶ ");
    frame.render_stateful_widget(table, chunks[2], &mut env.table);
    if empty {
        let hint = Rect {
            y: chunks[2].y + 1,
            height: 1,
            ..chunks[2]
        };
        frame.render_widget(
            Paragraph::new("  sin variables — a: agregar   E: abrir en editor")
                .style(Style::default().fg(Color::DarkGray)),
            hint,
        );
    }

    let mut footer: Vec<Line> = env
        .sync
        .iter()
        .map(|(ok, line)| {
            Line::from(Span::styled(
                format!(" {} {line}", if *ok { "✓" } else { "!" }),
                Style::default().fg(if *ok { Color::Green } else { Color::Yellow }),
            ))
        })
        .collect();
    footer.extend(env.warnings.iter().map(|w| {
        Line::from(Span::styled(
            format!(" aviso: {w}"),
            Style::default().fg(Color::Yellow),
        ))
    }));
    frame.render_widget(Paragraph::new(footer), chunks[3]);
    if let Some(message) = &env.message {
        let color = if message.starts_with("error") {
            Color::Red
        } else {
            Color::Green
        };
        frame.render_widget(
            Paragraph::new(format!(" {message}")).style(Style::default().fg(color)),
            chunks[4],
        );
    }
    let hint = if env.targets.len() > 1 {
        " ←→/Tab: archivo   ↑↓   a: agregar   e: editar   g: generar secreto   d: quitar   v: ver valores   E: $EDITOR   A: aplicar   Esc"
    } else {
        " ↑↓   a: agregar   e: editar   g: generar secreto   d: quitar   v: ver valores   E: $EDITOR   A: aplicar   Esc"
    };
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
        chunks[5],
    );
}

fn draw_stacks(frame: &mut Frame, state: &mut TuiState, area: Rect) {
    let header = Row::new(vec!["Stack", "Proyecto", "Carpeta"]).style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    let rows: Vec<Row> = state
        .stacks
        .iter()
        .map(|s| {
            Row::new(vec![
                Cell::from(s.name.clone()),
                Cell::from(s.project.clone()),
                Cell::from(s.dir.display().to_string()).style(Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();
    let empty = rows.is_empty();
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(22),
            Constraint::Percentage(22),
            Constraint::Percentage(56),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(format!(
        " Stacks de compose ({}) — .env, placeholders y secretos ",
        state.stacks.len()
    )))
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(table, area, &mut state.stacks_table);
    if empty {
        let hint = Rect {
            x: area.x + 2,
            y: area.y + 2,
            width: area.width.saturating_sub(4),
            height: 1,
        };
        frame.render_widget(
            Paragraph::new("sin stacks — a: registrar uno (p. ej. /opt/stacks/efact)")
                .style(Style::default().fg(Color::DarkGray)),
            hint,
        );
    }
}

fn draw_stack_modal(frame: &mut Frame, st: &mut StackModal, area: Rect) {
    let popup = centered_rect(94, area.height.saturating_sub(2).max(12), area);
    frame.render_widget(Clear, popup);
    let attention = !st.pending.is_empty() || !st.problems.is_empty();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(
            " Stack · {} ({}) ",
            st.stack.name, st.stack.project
        ))
        .border_style(Style::default().fg(if attention {
            Color::Yellow
        } else {
            Color::Cyan
        }));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let footer: Vec<Line> = st
        .problems
        .iter()
        .map(|p| {
            Line::from(Span::styled(
                format!(" ✗ {p}"),
                Style::default().fg(Color::Red),
            ))
        })
        .chain(st.warnings.iter().map(|w| {
            Line::from(Span::styled(
                format!(" aviso: {w}"),
                Style::default().fg(Color::Yellow),
            ))
        }))
        .collect();
    let footer_len = (footer.len() as u16).min(inner.height / 3);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(footer_len),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let missing = st
        .model
        .as_ref()
        .map(|m| m.missing(&st.env).len())
        .unwrap_or(0);
    let labels = [
        (
            StackView::Vars,
            if missing > 0 {
                format!("Variables ({} · faltan {missing})", st.env.vars().len())
            } else {
                format!("Variables ({})", st.env.vars().len())
            },
        ),
        (
            StackView::Secrets,
            format!(
                "Secretos ({})",
                st.model.as_ref().map(|m| m.secrets.len()).unwrap_or(0)
            ),
        ),
        (
            StackView::Services,
            if st.pending.is_empty() {
                format!("Servicios ({})", st.services.len())
            } else {
                format!("Servicios ({} sin aplicar)", st.pending.len())
            },
        ),
    ];
    let mut tabs: Vec<Span> = Vec::new();
    for (view, label) in labels {
        let style = if view == st.view {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        tabs.push(Span::styled(format!(" {label} "), style));
        tabs.push(Span::raw(" "));
    }
    frame.render_widget(Paragraph::new(Line::from(tabs)), chunks[0]);
    let path = match st.view {
        StackView::Vars => stack::env_path(&st.stack).display().to_string(),
        _ => stack::compose_files_label(&st.stack).unwrap_or_default(),
    };
    frame.render_widget(
        Paragraph::new(format!(" {path}")).style(Style::default().fg(Color::DarkGray)),
        chunks[1],
    );

    if st.view == StackView::Services {
        let lines: Vec<Line> = st
            .services
            .iter()
            .map(|(ok, line)| {
                Line::from(Span::styled(
                    format!(" {} {line}", if *ok { "✓" } else { "!" }),
                    Style::default().fg(if *ok { Color::Green } else { Color::Yellow }),
                ))
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), chunks[2]);
    } else {
        let key_width = st
            .rows
            .iter()
            .map(|r| r.key.len())
            .max()
            .unwrap_or(5)
            .clamp(5, 36) as u16;
        let secrets_view = st.view == StackView::Secrets;
        let rows: Vec<Row> = st
            .rows
            .iter()
            .map(|r| {
                let shown = match &r.value {
                    None => String::new(),
                    Some(v) if st.reveal => v.clone(),
                    Some(v) if secrets_view => format!("•••••• ({} car.)", v.chars().count()),
                    Some(v) => envfile::masked(&r.key, v),
                };
                let secret = secrets_view
                    || r.value
                        .as_deref()
                        .is_some_and(|v| envfile::is_secret(&r.key, v));
                let note_color = if r.note.starts_with("FALTA") || r.note.starts_with("falta") {
                    Color::Red
                } else {
                    Color::DarkGray
                };
                Row::new(vec![
                    Cell::from(r.key.clone()).style(Style::default().fg(Color::White)),
                    Cell::from(shown).style(Style::default().fg(if secret {
                        Color::Magenta
                    } else {
                        Color::Gray
                    })),
                    Cell::from(r.used_by.clone()).style(Style::default().fg(Color::Cyan)),
                    Cell::from(r.note).style(Style::default().fg(note_color)),
                ])
            })
            .collect();
        let empty = rows.is_empty();
        let table = Table::new(
            rows,
            [
                Constraint::Length(key_width + 2),
                Constraint::Min(16),
                Constraint::Percentage(28),
                Constraint::Length(26),
            ],
        )
        .header(
            Row::new(vec![
                if secrets_view { "Secreto" } else { "Clave" },
                if st.reveal {
                    "Valor (visible)"
                } else {
                    "Valor"
                },
                if secrets_view { "Lo montan" } else { "La usa" },
                "",
            ])
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        )
        .row_highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
        frame.render_stateful_widget(table, chunks[2], &mut st.table);
        if empty {
            let hint = Rect {
                y: chunks[2].y + 1,
                height: 1,
                ..chunks[2]
            };
            let text = if secrets_view {
                "  el yml no declara secretos de archivo (secrets: <nombre>: file: ./ruta)"
            } else {
                "  sin variables — a: agregar   E: abrir en editor"
            };
            frame.render_widget(
                Paragraph::new(text).style(Style::default().fg(Color::DarkGray)),
                hint,
            );
        }
    }
    frame.render_widget(Paragraph::new(footer), chunks[3]);
    if let Some(message) = &st.message {
        let color = if message.starts_with("error") {
            Color::Red
        } else {
            Color::Green
        };
        frame.render_widget(
            Paragraph::new(format!(" {message}")).style(Style::default().fg(color)),
            chunks[4],
        );
    }
    let hint = match st.view {
        StackView::Vars => {
            " ←→/Tab: vista   ↑↓   a: agregar   e: editar   g: generar   d: quitar   v: ver valores   E: $EDITOR   A: aplicar   r   Esc"
        }
        StackView::Secrets => {
            " ←→/Tab: vista   ↑↓   e: escribir   g: generar   v: ver valores   A: aplicar   r   Esc"
        }
        StackView::Services => {
            " ←→/Tab: vista   A: aplicar (recrea los pendientes)   r: actualizar   Esc"
        }
    };
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
        chunks[5],
    );
}

fn draw_job_modal(frame: &mut Frame, job: &JobModal, area: Rect) {
    let popup = centered_rect(76, area.height.saturating_sub(8).max(12), area);
    frame.render_widget(Clear, popup);
    let border = if job.done {
        if job.success {
            Color::Green
        } else {
            Color::Red
        }
    } else {
        Color::Yellow
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(job.title.clone())
        .border_style(Style::default().fg(border));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);
    let visible: Vec<Line> = job
        .lines
        .iter()
        .rev()
        .take(chunks[0].height as usize)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| {
            if line.starts_with("Password:") {
                Line::from(vec![
                    Span::styled("Password: ", Style::default().fg(Color::White)),
                    Span::styled(
                        line.trim_start_matches("Password: ").to_string(),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                ])
            } else {
                Line::from(line.clone())
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(visible), chunks[0]);
    let hint = if job.done {
        " Enter/Esc/q: cerrar"
    } else {
        " ejecutando... la TUI sigue viva; espera a que termine"
    };
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
        chunks[1],
    );
}

fn draw_logs_modal(frame: &mut Frame, logs: &LogsModal, area: Rect) {
    let popup = centered_rect(92, area.height.saturating_sub(4).max(10), area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(logs.title.clone())
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);
    let query = logs.query.to_lowercase();
    let visible: Vec<Line> = logs
        .lines
        .iter()
        .filter(|line| query.is_empty() || line.to_lowercase().contains(&query))
        .rev()
        .take(chunks[0].height as usize)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| styled_log_line(line, &query))
        .collect();
    frame.render_widget(Clear, chunks[0]);
    frame.render_widget(Paragraph::new(visible), chunks[0]);
    let hint = if logs.filter_active {
        format!(" /{}▌  Enter: aplicar  Esc: limpiar", logs.query)
    } else {
        format!(
            " /: buscar  p: pause={}  f: follow={}  c: clear  q/Esc: volver  container={}",
            logs.paused, logs.follow, logs.container
        )
    };
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
        chunks[1],
    );
}

fn styled_log_line(line: &str, query: &str) -> Line<'static> {
    let lower = line.to_lowercase();
    let color = if lower.contains("error") || lower.contains("fatal") || lower.contains("panic") {
        Color::Red
    } else if lower.contains("warn") {
        Color::Yellow
    } else if lower.contains("info") {
        Color::Green
    } else {
        Color::White
    };
    let style = if !query.is_empty() && lower.contains(query) {
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(color)
    };
    Line::from(Span::styled(line.to_string(), style))
}

fn draw_shell_modal(frame: &mut Frame, shell: &mut ShellModal, area: Rect) {
    use portable_pty::PtySize;

    let popup = centered_rect(96, area.height.saturating_sub(2).max(10), area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(shell.title.clone())
        .border_style(Style::default().fg(Color::Green));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if shell.rows != inner.height || shell.cols != inner.width {
        shell.rows = inner.height;
        shell.cols = inner.width;
        let _ = shell.master.resize(PtySize {
            rows: shell.rows,
            cols: shell.cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        shell.parser.set_size(shell.rows, shell.cols);
    }
    let screen = shell.parser.screen();
    let (rows, cols) = screen.size();
    let mut lines: Vec<Line> = (0..rows)
        .map(|row| {
            let spans: Vec<Span> = (0..cols)
                .filter_map(|col| {
                    let cell = screen.cell(row, col)?;
                    if cell.is_wide_continuation() {
                        return None;
                    }
                    let text = if cell.has_contents() {
                        cell.contents()
                    } else {
                        " ".to_string()
                    };
                    Some(Span::styled(text, vt_cell_style(cell)))
                })
                .collect();
            Line::from(spans)
        })
        .collect();
    if lines.len() < inner.height as usize {
        lines.resize(inner.height as usize, Line::from(""));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn vt_cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default();
    let fg = vt_color(cell.fgcolor());
    let bg = vt_color(cell.bgcolor());
    if cell.inverse() {
        if let Some(fg) = bg {
            style = style.fg(fg);
        }
        if let Some(bg) = fg {
            style = style.bg(bg);
        }
    } else {
        if let Some(fg) = fg {
            style = style.fg(fg);
        }
        if let Some(bg) = bg {
            style = style.bg(bg);
        }
    }
    if cell.bold() {
        style = style.add_modifier(Modifier::BOLD);
    }
    if cell.italic() {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if cell.underline() {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

fn vt_color(color: vt100::Color) -> Option<Color> {
    match color {
        vt100::Color::Default => None,
        vt100::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
        vt100::Color::Idx(idx) => Some(match idx {
            0 => Color::Black,
            1 => Color::Red,
            2 => Color::Green,
            3 => Color::Yellow,
            4 => Color::Blue,
            5 => Color::Magenta,
            6 => Color::Cyan,
            7 => Color::Gray,
            8 => Color::DarkGray,
            9 => Color::LightRed,
            10 => Color::LightGreen,
            11 => Color::LightYellow,
            12 => Color::LightBlue,
            13 => Color::LightMagenta,
            14 => Color::LightCyan,
            15 => Color::White,
            other => Color::Indexed(other),
        }),
    }
}

fn draw_form(
    frame: &mut Frame,
    title: &str,
    fields: &[FormField],
    focus: usize,
    error: Option<&str>,
    area: Rect,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title.to_string())
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let has_selector = fields.get(focus).map(|f| f.is_selector()).unwrap_or(false);
    let hint = if has_selector {
        "  ←→/↑↓: seleccionar   Tab: sig. campo   Enter: confirmar   Esc: cancelar"
    } else {
        "  Tab: sig. campo   Shift+Tab: ant.   Enter: confirmar   Esc: cancelar"
    };

    if usize::from(inner.height) < fields.len() * 4 + 1 {
        draw_form_compact(frame, fields, focus, error, hint, inner);
        return;
    }

    let mut constraints: Vec<Constraint> = Vec::new();
    for _ in fields {
        constraints.push(Constraint::Length(1));
        constraints.push(Constraint::Length(3));
    }
    if error.is_some() {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(1));
    constraints.push(Constraint::Min(0));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);
    let mut idx = 0;

    for (i, field) in fields.iter().enumerate() {
        let focused = i == focus;
        let req_mark = if field.required { " *" } else { "" };
        let label_style = if focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        frame.render_widget(
            Paragraph::new(format!(" {}{}", field.label, req_mark)).style(label_style),
            chunks[idx],
        );
        idx += 1;

        let (display, value_style, border_style) = if field.is_selector() && focused {
            let n = field.options.len();
            let cur = field
                .options
                .iter()
                .position(|o| o == &field.input.value)
                .unwrap_or(0);
            (
                format!(" ◀ {} ▶  ({}/{})", field.input.value, cur + 1, n),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                Style::default().fg(Color::Cyan),
            )
        } else if field.is_selector() {
            (
                format!("  {}", field.input.value),
                Style::default().fg(Color::White),
                Style::default().fg(Color::DarkGray),
            )
        } else if field.input.value.is_empty() && !focused {
            (
                field.placeholder.to_string(),
                Style::default().fg(Color::DarkGray),
                Style::default().fg(Color::DarkGray),
            )
        } else {
            let shown = if field.secret {
                "•".repeat(field.input.value.chars().count())
            } else {
                field.input.value.clone()
            };
            (
                format!(" {}{}", shown, if focused { "_" } else { "" }),
                Style::default().fg(Color::White),
                if focused {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                },
            )
        };

        frame.render_widget(
            Paragraph::new(display).style(value_style).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border_style),
            ),
            chunks[idx],
        );
        idx += 1;
    }

    if let Some(err) = error {
        frame.render_widget(
            Paragraph::new(format!(" ⚠ {err}")).style(Style::default().fg(Color::Red)),
            chunks[idx],
        );
        idx += 1;
    }
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
        chunks[idx],
    );
}

fn draw_confirm(frame: &mut Frame, message: &str, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Confirmar ")
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let lines = message.lines().count() as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(lines),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(inner);
    frame.render_widget(
        Paragraph::new(message.to_string()).style(Style::default().fg(Color::Yellow)),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new("  Enter: confirmar   Esc: cancelar")
            .style(Style::default().fg(Color::DarkGray)),
        chunks[2],
    );
}

fn draw_result(frame: &mut Frame, title: &str, lines: &[String], area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title.to_string())
        .border_style(Style::default().fg(Color::Green));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let lc = lines.len() as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(lc),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(inner);
    let content: Vec<Line> = lines
        .iter()
        .map(|l| {
            if l.starts_with("Password:") {
                Line::from(vec![
                    Span::styled("Password: ", Style::default().fg(Color::White)),
                    Span::styled(
                        l.trim_start_matches("Password: ").to_string(),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                ])
            } else {
                Line::from(l.clone())
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(content), chunks[0]);
    frame.render_widget(
        Paragraph::new("  Enter/Esc: cerrar").style(Style::default().fg(Color::DarkGray)),
        chunks[2],
    );
}

/// Formulario de una línea por campo, para los que no caben en la pantalla.
fn draw_form_compact(
    frame: &mut Frame,
    fields: &[FormField],
    focus: usize,
    error: Option<&str>,
    hint: &str,
    area: Rect,
) {
    let width = fields
        .iter()
        .map(|f| f.label.chars().count() + 2)
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line> = Vec::new();
    for (i, field) in fields.iter().enumerate() {
        let focused = i == focus;
        let label = format!(
            "{:<width$}",
            format!("{}{}", field.label, if field.required { " *" } else { "" })
        );
        let label_style = if focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let value = if field.is_selector() {
            if focused {
                format!("◀ {} ▶", field.input.value)
            } else {
                field.input.value.clone()
            }
        } else if field.input.value.is_empty() && !focused {
            field.placeholder.to_string()
        } else if field.secret {
            format!(
                "{}{}",
                "•".repeat(field.input.value.chars().count()),
                if focused { "_" } else { "" }
            )
        } else {
            format!("{}{}", field.input.value, if focused { "_" } else { "" })
        };
        let value_style = if field.input.value.is_empty() && !focused && !field.is_selector() {
            Style::default().fg(Color::DarkGray)
        } else if focused {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {label} "), label_style),
            Span::styled(value, value_style),
        ]));
    }
    lines.push(Line::from(""));
    if let Some(err) = error {
        lines.push(Line::from(Span::styled(
            format!(" ✗ {err}"),
            Style::default().fg(Color::Red),
        )));
    }
    lines.push(Line::from(Span::styled(
        hint.to_string(),
        Style::default().fg(Color::DarkGray),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let w = (area.width * percent_x / 100).min(area.width);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let h = height.min(area.height);
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage_form(secret: &str) -> Vec<String> {
        [
            "s3",
            "https://s3.us-central-1.wasabisys.com",
            "us-central-1",
            "nubit-backups",
            "innves",
            "AK",
            secret,
            PATH_STYLE,
            "",
            "/var/vmail, /etc",
            "xapian-indexes",
            "7/4/6",
            "0",
            "",
        ]
        .iter()
        .map(|v| v.to_string())
        .collect()
    }

    #[test]
    fn retention_needs_three_numbers() {
        assert_eq!(parse_retention("7/4/6"), Some((7, 4, 6)));
        assert_eq!(parse_retention(" 14 / 0 / 12 "), Some((14, 0, 12)));
        assert_eq!(parse_retention("7/4"), None);
        assert_eq!(parse_retention("7/x/6"), None);
    }

    #[test]
    fn storage_form_keeps_saved_secret_and_password() {
        let current = offsite::OffsiteConfig {
            secret_access_key: "saved-secret".into(),
            password: "repo-pass".into(),
            ..offsite::OffsiteConfig::default()
        };
        let off = offsite_from_form(&storage_form(""), Some(&current)).unwrap();
        assert_eq!(off.secret_access_key, "saved-secret");
        assert_eq!(off.password, "repo-pass");
        assert_eq!(
            off.paths,
            vec!["/var/vmail".to_string(), "/etc".to_string()]
        );
        assert!(off.path_style);
        let off = offsite_from_form(&storage_form("new-secret"), Some(&current)).unwrap();
        assert_eq!(off.secret_access_key, "new-secret");
    }

    #[test]
    fn storage_form_explains_what_is_missing() {
        let err = offsite_from_form(&storage_form(""), None).unwrap_err();
        assert!(err.contains("secret key"), "{err}");
        assert!(!err.contains("inicializado"), "{err}");
        let mut data = storage_form("s");
        data[11] = "7-4-6".into();
        assert!(
            offsite_from_form(&data, None)
                .unwrap_err()
                .contains("retención")
        );
        data[11] = "7/4/6".into();
        data[12] = "rápido".into();
        assert!(
            offsite_from_form(&data, None)
                .unwrap_err()
                .contains("tope de subida")
        );
    }

    #[test]
    fn storage_form_reads_upload_limit_and_pre_command() {
        let mut data = storage_form("s");
        data[12] = " 20 ".into();
        data[13] = "  mysqldump --all-databases > /var/backups/hostingctl/mysql.sql ".into();
        let off = offsite_from_form(&data, None).unwrap();
        assert_eq!(off.upload_limit_mb, 20);
        assert_eq!(
            off.pre_command,
            "mysqldump --all-databases > /var/backups/hostingctl/mysql.sql"
        );
    }

    fn env_modal(path: PathBuf) -> EnvModal {
        let app = HostingApp {
            id: "id".into(),
            client_slug: "nubit".into(),
            slug: "efact".into(),
            domain: "efact.test".into(),
            upstream: "nubit_efact_live:80".into(),
            notes: None,
            created_at: chrono::Utc::now(),
        };
        let mut modal = EnvModal {
            app,
            targets: vec![envfile::Target {
                label: "app".into(),
                role: None,
                path,
                containers: Vec::new(),
                tasks: vec!["migrate".into()],
            }],
            idx: 0,
            vars: Vec::new(),
            warnings: Vec::new(),
            table: TableState::default(),
            reveal: false,
            sync: Vec::new(),
            message: None,
        };
        modal.reload_file();
        modal
    }

    fn render(modal: &mut EnvModal) -> String {
        let backend = ratatui::backend::TestBackend::new(140, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_env_modal(f, modal, f.area()))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        buffer
            .content()
            .chunks(buffer.area.width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn env_window_hides_secrets_until_revealed() {
        let dir = std::env::temp_dir().join(format!("hostingctl-tui-env-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nubit/efact.env");
        let file = envfile::EnvFile::parse(
            "APP_ENV=prod\nAPP_SECRET=supersecreto\nDATABASE_URL=mysql://u:clave1@db/efact\n",
        )
        .unwrap();
        envfile::save(&path, &file).unwrap();

        let mut modal = env_modal(path.clone());
        let screen = render(&mut modal);
        assert!(screen.contains("APP_ENV"));
        assert!(screen.contains("prod"));
        assert!(screen.contains("mysql://u:••••@db/efact"));
        assert!(!screen.contains("supersecreto"));
        assert!(!screen.contains("clave1"));
        assert!(screen.contains("tarea migrate"));

        modal.reveal = true;
        let screen = render(&mut modal);
        assert!(screen.contains("supersecreto"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stack_window_lists_vars_with_users_and_missing_without_secrets() {
        let env = stack::DotEnv::parse("DB_ROOT_PASSWORD=r00tpw\nDB_NAME=efact\nOLD=1\n").unwrap();
        let config = serde_json::json!({
            "services": {
                "db": {"environment": {
                    "ROOT": "${DB_ROOT_PASSWORD:?x}",
                    "NAME": "${DB_NAME}",
                    "HOST": "${DB_HOST:?y}"
                }},
                "redis": {"command": "redis-server --requirepass ${REDIS_PASSWORD}"}
            }
        });
        let model = stack::Model::from_json(&config, std::path::Path::new("/s/.env"));
        let rows = stack_var_rows(&env, Some(&model));
        let summary: Vec<(String, bool, String, &str)> = rows
            .iter()
            .map(|r| (r.key.clone(), r.value.is_some(), r.used_by.clone(), r.note))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("DB_ROOT_PASSWORD".into(), true, "db".into(), ""),
                ("DB_NAME".into(), true, "db".into(), ""),
                ("OLD".into(), true, "".into(), "sin uso"),
                (
                    "DB_HOST".into(),
                    false,
                    "db".into(),
                    "FALTA: compose no arranca"
                ),
                (
                    "REDIS_PASSWORD".into(),
                    false,
                    "redis".into(),
                    "falta: queda vacía"
                ),
            ]
        );

        let mut modal = StackModal {
            stack: Stack {
                id: "id".into(),
                name: "efact".into(),
                dir: "/nonexistent".into(),
                project: "efact".into(),
                compose_files: vec!["/nonexistent/compose.yml".into()],
                env_file: None,
                created_at: chrono::Utc::now(),
            },
            view: StackView::Vars,
            rows,
            services: vec![(false, "db: sin aplicar → ~ ROOT".into())],
            pending: vec!["db".into()],
            problems: Vec::new(),
            warnings: Vec::new(),
            model: Some(model),
            env,
            table: TableState::default(),
            reveal: false,
            message: None,
        };
        let backend = ratatui::backend::TestBackend::new(150, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_stack_modal(f, &mut modal, f.area()))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let screen: String = buffer.content().iter().map(|c| c.symbol()).collect();
        assert!(screen.contains("DB_HOST"));
        assert!(screen.contains("FALTA: compose no arranca"));
        assert!(screen.contains("Servicios (1 sin aplicar)"));
        assert!(screen.contains("faltan 2"));
        assert!(!screen.contains("r00tpw"));
    }

    #[test]
    fn env_payload_round_trips_role_and_key() {
        let modal = env_modal(PathBuf::from("/nonexistent/efact.env"));
        let env = decode_env_payload(&modal.payload("APP_SECRET"));
        assert_eq!(
            (
                env.client.as_str(),
                env.slug.as_str(),
                env.role,
                env.key.as_str()
            ),
            ("nubit", "efact", None, "APP_SECRET")
        );
    }

    #[test]
    fn wp_provision_args_include_existing_mode_options() {
        let opts = wp::ProvisionOptions {
            client: "dimexa".into(),
            slug: "medillen".into(),
            domain: "medillen.com.pe".into(),
            db_server: "mariadb".into(),
            mode: wp::ProvisionMode::Existing,
            bundle: None,
            archive: None,
            dump: Some(PathBuf::from("/opt/hosting/imports/medillen.sql.gz")),
            reuse_existing_files: true,
            old_domain: Some("www.old.test".into()),
            sites_dir: PathBuf::from("/opt/hosting/sites"),
            network: "hosting".into(),
            image: "wordpress:php8.5-apache".into(),
            cli_image: "wordpress:cli".into(),
            db_user_host: "%".into(),
            wp_db_host: Some("mariadb:3306".into()),
            apply_caddy: true,
            reload_caddy: false,
        };

        let args = wp_provision_args(&opts);

        assert_eq!(&args[0..4], ["wp", "provision", "dimexa", "medillen"]);
        assert!(args.windows(2).any(|w| w == ["--mode", "existing"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--dump", "/opt/hosting/imports/medillen.sql.gz"])
        );
        assert!(args.iter().any(|arg| arg == "--reuse-existing-files"));
        assert!(
            args.windows(2)
                .any(|w| w == ["--old-domain", "www.old.test"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--wp-db-host", "mariadb:3306"])
        );
        assert!(args.iter().any(|arg| arg == "--no-reload-caddy"));
    }
}
