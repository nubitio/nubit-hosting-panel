mod admin;
mod agent;
mod backup;
mod caddy;
mod ci_deploy;
mod config;
mod db;
mod deploy;
mod docker;
mod doctor;
mod domains;
mod envfile;
mod events;
mod export;
mod images;
mod mssql;
mod offsite;
mod oidc;
mod portal;
mod presign;
mod restore;
mod schedule;
mod secrets;
mod services;
mod ssh;
mod stack;
mod store;
mod tenant;
mod tui;
mod update;
mod usage;
mod wp;

use std::{
    path::{Path, PathBuf},
    process::Command as ProcessCommand,
};

use clap::{Args, Parser, Subcommand};
use color_eyre::eyre::{Context, Result, bail, eyre};
use rand::distr::{Alphanumeric, SampleString};

use crate::{
    config::Config,
    store::{App as HostingApp, Client, DatabaseGrant, DomainAlias, SshUser, Store},
};

#[derive(Parser)]
#[command(name = "hostingctl", version, about = "Nubit Hosting Panel CLI/TUI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Crea config local y base SQLite si no existen
    Init,
    /// Abre TUI básica
    Tui,
    /// Muestra resumen de estado local
    Status,
    /// Diagnostica dependencias, Caddy, Docker y DBs; también el DNS y el certificado de cada dominio
    Doctor {
        /// No comprobar DNS ni certificados de los dominios (sin red)
        #[arg(long)]
        no_sites: bool,
        /// Publicar el resultado en el journal (`journalctl -t hostingctl`), que llega a SigNoz
        #[arg(long)]
        report: bool,
        #[command(subcommand)]
        command: Option<DoctorSubcommand>,
    },
    /// Gestionar clientes
    Client(ClientCommand),
    /// Gestionar sitios/apps
    App(AppCommand),
    /// Gestionar usuarios y claves SSH
    Ssh(SshCommand),
    /// Gestionar Caddyfile
    Caddy(CaddyCommand),
    /// Gestionar servidores DB, bases, usuarios y grants
    Db(DbCommand),
    /// Provisionar WordPress en Docker Compose
    Wp(WpCommand),
    /// Deploys blue/green de apps en contenedores, historial, rollback y claves de CI
    Deploy(DeployCommand),
    /// Variables de entorno y secretos de las apps desplegadas (como el editor de Portainer)
    Env(EnvCommand),
    /// Stacks de compose (DB, Redis, Mercure...): su .env, placeholders y secretos
    Stack(StackCommand),
    /// Entrada para claves de deploy SSH (comando forzado en authorized_keys)
    #[command(hide = true)]
    DeploySsh {
        #[arg(long)]
        key: String,
    },
    /// Entrada para claves de operación SSH (comando forzado en authorized_keys)
    #[command(hide = true)]
    OpsSsh {
        #[arg(long)]
        key: String,
    },
    /// Exportar metadata del panel en JSON
    Export {
        #[arg(long, default_value = "hostingctl-export.json")]
        out: PathBuf,
    },
    /// Actualizar hostingctl desde GitHub Releases
    Update {
        /// Solo verificar si hay actualización, sin instalar
        #[arg(long)]
        check: bool,
        /// Reinstalar aunque ya sea la versión más reciente
        #[arg(long)]
        force: bool,
        /// Modo del timer: solo versiones más nuevas y nunca durante un deploy
        #[arg(long, hide = true, conflicts_with_all = ["check", "force"])]
        unattended: bool,
    },
    /// Actualizar hostingctl automáticamente con un timer de systemd
    AutoUpdate(AutoUpdateCommand),
    /// Imágenes de Docker que nadie usa: listarlas, borrarlas y programar la limpieza
    Image(ImageCommand),
    /// Respaldo de carpetas fuera del servidor (rustic: Wasabi, S3, SeaweedFS o un disco)
    Backup(BackupCommand),
    /// Secretos en OpenBao: conectar este servidor, ver su estado y migrar los de la configuración
    Secrets(SecretsCommand),
    /// Agente de nubit-control: recibe y aplica comandos de hosting
    Agent(AgentCli),
    /// Importar metadata del panel desde JSON
    Import {
        path: PathBuf,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args)]
struct EnvCommand {
    #[command(subcommand)]
    command: EnvSubcommand,
}

/// Archivo de la app (por defecto) o de uno de sus roles.
#[derive(Args)]
struct EnvScope {
    client: String,
    slug: String,
    /// Archivo de un rol (`<app>.<rol>.env`) en vez del de la app
    #[arg(long)]
    role: Option<String>,
}

#[derive(Args)]
struct EnvApply {
    /// Redesplegar la imagen actual para que los contenedores tomen los cambios
    #[arg(long)]
    apply: bool,
    /// Con --apply: no correr las tareas (migraciones)
    #[arg(long, requires = "apply")]
    skip_tasks: bool,
}

#[derive(Subcommand)]
enum EnvSubcommand {
    /// Listar variables; los secretos salen ocultos salvo con --reveal
    List {
        #[command(flatten)]
        scope: EnvScope,
        /// Mostrar los valores secretos
        #[arg(long)]
        reveal: bool,
    },
    /// Imprimir el valor de una variable (revela secretos)
    Get {
        #[command(flatten)]
        scope: EnvScope,
        key: String,
    },
    /// Crear o cambiar variables: `CLAVE=valor`, o `CLAVE` sola para escribir el valor oculto
    Set {
        #[command(flatten)]
        scope: EnvScope,
        #[arg(required = true)]
        vars: Vec<String>,
        /// Generar un secreto aleatorio (alfanumérico) para cada `CLAVE`; no se muestra
        #[arg(long, value_name = "LARGO", num_args = 0..=1, default_missing_value = "48")]
        generate: Option<usize>,
        #[command(flatten)]
        apply: EnvApply,
    },
    /// Quitar variables
    Unset {
        #[command(flatten)]
        scope: EnvScope,
        #[arg(required = true)]
        keys: Vec<String>,
        #[command(flatten)]
        apply: EnvApply,
    },
    /// Abrir el archivo en $EDITOR, validarlo y guardarlo
    Edit {
        #[command(flatten)]
        scope: EnvScope,
        #[command(flatten)]
        apply: EnvApply,
    },
    /// Importar un archivo .env (o `-` para stdin): agrega/actualiza, o reemplaza todo con --replace
    Import {
        #[command(flatten)]
        scope: EnvScope,
        file: PathBuf,
        #[arg(long)]
        replace: bool,
        #[command(flatten)]
        apply: EnvApply,
    },
    /// Qué contenedores tienen cambios sin aplicar
    Status { client: String, slug: String },
    /// Redesplegar la imagen actual (blue/green) para aplicar las variables
    Apply {
        client: String,
        slug: String,
        #[arg(long)]
        skip_tasks: bool,
    },
    /// Versiones anteriores del archivo
    History {
        #[command(flatten)]
        scope: EnvScope,
    },
    /// Volver a una versión anterior (la actual queda en el historial)
    Restore {
        #[command(flatten)]
        scope: EnvScope,
        /// Fecha de la versión, como la muestra `env history`
        version: String,
        #[command(flatten)]
        apply: EnvApply,
    },
}

#[derive(Args)]
struct StackCommand {
    #[command(subcommand)]
    command: StackSubcommand,
}

#[derive(Subcommand)]
enum StackSubcommand {
    /// Registrar un proyecto de compose existente (no toca el yml)
    Add {
        name: String,
        /// Carpeta del proyecto
        dir: PathBuf,
        /// Nombre del proyecto de compose (por defecto, el de sus contenedores o la carpeta)
        #[arg(long)]
        project: Option<String>,
        /// Archivo de compose, repetible y en orden de `-f` (por defecto, los que usan
        /// sus contenedores; si no, compose.yml / docker-compose.yml de la carpeta)
        #[arg(long = "file")]
        files: Vec<PathBuf>,
        /// Archivo de interpolación (por defecto <carpeta>/.env)
        #[arg(long)]
        env_file: Option<PathBuf>,
    },
    List,
    /// Olvidar un stack (no toca archivos ni contenedores)
    Delete {
        name: String,
        #[arg(long)]
        yes: bool,
    },
    /// Variables del .env del stack
    Env {
        #[command(subcommand)]
        command: StackEnvSubcommand,
    },
    /// Secretos de archivo declarados en el yml (secrets: <nombre>: file: ...)
    Secret {
        #[command(subcommand)]
        command: StackSecretSubcommand,
    },
    /// Placeholders del yml: qué servicio usa cada variable, cuáles faltan y cuáles sobran
    Check {
        name: String,
    },
    /// Qué servicios tienen cambios sin aplicar
    Status {
        name: String,
    },
    /// `docker compose <args>` del stack con sus secretos de OpenBao resueltos
    /// (para scripts de deploy propios: compose solo no resuelve las referencias)
    Compose {
        name: String,
        /// Argumentos para docker compose, después de `--`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Recrear los servicios con cambios pendientes (muestra el plan y pide confirmar)
    Apply {
        name: String,
        /// Solo estos servicios (repetible)
        #[arg(long = "service")]
        services: Vec<String>,
        /// `docker compose up -d` de todo el proyecto: compose decide qué recrear
        #[arg(long, conflicts_with = "services")]
        all: bool,
        /// Mostrar el plan sin aplicar
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum StackEnvSubcommand {
    /// Listar variables (secretos ocultos salvo --reveal) y qué servicio las usa
    List {
        name: String,
        #[arg(long)]
        reveal: bool,
    },
    /// Imprimir un valor (revela secretos)
    Get {
        name: String,
        key: String,
    },
    /// `CLAVE=valor`, o `CLAVE` sola para escribirlo oculto; --generate crea un secreto
    Set {
        name: String,
        #[arg(required = true)]
        vars: Vec<String>,
        #[arg(long, value_name = "LARGO", num_args = 0..=1, default_missing_value = "48")]
        generate: Option<usize>,
    },
    Unset {
        name: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Abrir el .env en $EDITOR y validarlo
    Edit {
        name: String,
    },
    /// Importar variables de otro archivo (o `-`); --replace deja el .env igual al importado
    Import {
        name: String,
        file: PathBuf,
        #[arg(long)]
        replace: bool,
    },
    History {
        name: String,
    },
    Restore {
        name: String,
        version: String,
    },
}

#[derive(Subcommand)]
enum StackSecretSubcommand {
    /// Secretos declarados, su archivo y qué servicios los montan (sin valores)
    List {
        name: String,
    },
    /// Escribir un secreto: el valor se pide oculto (o por stdin), o --generate
    Set {
        name: String,
        secret: String,
        #[arg(long, value_name = "LARGO", num_args = 0..=1, default_missing_value = "48")]
        generate: Option<usize>,
    },
    /// Imprimir el contenido (revela el secreto)
    Get {
        name: String,
        secret: String,
    },
    History {
        name: String,
        secret: String,
    },
}

#[derive(Args)]
struct AgentCli {
    #[command(subcommand)]
    command: AgentSubcommand,
}

#[derive(Subcommand)]
enum AgentSubcommand {
    /// Correr el agente en primer plano (lo que ejecuta el servicio de systemd)
    Run,
    /// Instalar el servicio hostingctl-agent; el token se lee de stdin
    Install {
        /// URL de nubit-control, p. ej. https://hosting.nubit.pe
        #[arg(long)]
        control_url: String,
        /// Binario a ejecutar; por defecto el actual
        #[arg(long)]
        binary: Option<String>,
        /// Cómo aloja sitios este servidor: containers o ispconfig
        #[arg(long, default_value = "containers")]
        profile: String,
    },
    /// Detener y quitar el servicio (el archivo con el token se conserva)
    Uninstall,
    /// Estado del servicio y últimos comandos recibidos
    Status {
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
}

#[derive(Args)]
struct ImageCommand {
    #[command(subcommand)]
    command: ImageSubcommand,
}

#[derive(Subcommand)]
enum ImageSubcommand {
    /// Mostrar (o borrar, con --apply) las imágenes sin contenedor, fuera del
    /// rollback de las apps y con más de --days días
    Prune {
        #[arg(long, default_value_t = 7)]
        days: i64,
        #[arg(long)]
        apply: bool,
    },
    /// Limpieza periódica con un timer de systemd
    AutoPrune {
        #[command(subcommand)]
        command: AutoPruneSubcommand,
    },
}

#[derive(Subcommand)]
enum DoctorSubcommand {
    /// Doctor diario con un timer de systemd que publica las fallas en SigNoz
    Auto {
        #[command(subcommand)]
        command: AutoDoctorSubcommand,
    },
}

#[derive(Subcommand)]
enum AutoDoctorSubcommand {
    /// Instalar el timer (por defecto a diario a las 06:00, con hasta 5 min de azar)
    Enable {
        #[arg(long, default_value = "*-*-* 06:00:00")]
        schedule: String,
        /// Binario a ejecutar; por defecto el actual
        #[arg(long)]
        binary: Option<String>,
    },
    Disable,
    Status,
}

#[derive(Subcommand)]
enum AutoPruneSubcommand {
    /// Instalar el timer (por defecto los domingos a las 04:30, con hasta 30 min de azar)
    Enable {
        #[arg(long, default_value = "Sun *-*-* 04:30:00")]
        schedule: String,
        #[arg(long, default_value_t = 7)]
        days: i64,
        /// Binario a ejecutar; por defecto el actual
        #[arg(long)]
        binary: Option<String>,
    },
    Disable,
    Status,
}

#[derive(Args)]
struct AutoUpdateCommand {
    #[command(subcommand)]
    command: AutoUpdateSubcommand,
}

#[derive(Subcommand)]
enum AutoUpdateSubcommand {
    /// Instalar el timer (por defecto todos los días a las 04:00, con hasta 30 min de azar)
    Enable {
        #[arg(long, default_value = "*-*-* 04:00:00")]
        schedule: String,
        /// Binario a ejecutar; por defecto el actual
        #[arg(long)]
        binary: Option<String>,
    },
    /// Quitar el timer
    Disable,
    /// Estado del timer y del último intento
    Status,
}

#[derive(Args)]
struct SecretsCommand {
    #[command(subcommand)]
    command: SecretsSubcommand,
}

#[derive(Subcommand)]
enum SecretsSubcommand {
    /// Conectar este servidor a OpenBao con su identidad AppRole
    Setup {
        /// p. ej. https://144.91.106.48:8200
        #[arg(long)]
        addr: String,
        /// CA de OpenBao (PEM); por defecto /etc/hostingctl/openbao/ca.crt
        #[arg(long)]
        ca_cert: Option<PathBuf>,
        /// Leer de stdin el role-id y el secret-id, una línea cada uno
        #[arg(long)]
        credentials_stdin: bool,
        /// Carpeta de las credenciales (por defecto /etc/hostingctl/openbao)
        #[arg(long, hide = true)]
        credentials_dir: Option<PathBuf>,
    },
    /// Conexión, identidad y cada secreto que usa la configuración (sin valores)
    Status,
    /// Pasar a OpenBao las claves y la contraseña del respaldo y dejar solo referencias
    MigrateBackup {
        /// Ruta en OpenBao, p. ej. servers/innves/backup; no debe existir
        #[arg(long)]
        path: String,
        /// Leer de stdin un token de un solo uso con permiso de escritura en esa ruta
        #[arg(long)]
        token_stdin: bool,
    },
    /// Pasar a OpenBao los secretos de una app (su archivo y los de sus roles) o de
    /// un stack, y dejar referencias en su lugar
    MigrateEnv {
        /// `cliente/app`
        #[arg(long, conflicts_with = "stack", required_unless_present = "stack")]
        app: Option<String>,
        /// Nombre del stack (su `.env`)
        #[arg(long)]
        stack: Option<String>,
        /// Ruta en OpenBao, p. ej. servers/inbox/apps/nubit/inbox; no debe existir
        #[arg(long)]
        path: String,
        /// Leer de stdin un token de un solo uso con permiso de escritura en esa ruta
        #[arg(long)]
        token_stdin: bool,
        /// Variables que también se pasan aunque su nombre no parezca secreto
        #[arg(long, value_delimiter = ',')]
        include: Vec<String>,
        /// Variables que se quedan en el archivo aunque su nombre parezca secreto
        #[arg(long, value_delimiter = ',')]
        exclude: Vec<String>,
        /// Solo mostrar qué variables pasarían (nombres, sin valores)
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args)]
struct BackupCommand {
    #[command(subcommand)]
    command: BackupSubcommand,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum BackupSubcommand {
    /// Dónde se guarda el respaldo y qué carpetas incluye
    Storage {
        #[command(subcommand)]
        command: StorageSubcommand,
    },
    /// Crear el repositorio (genera su contraseña) o adoptar uno existente
    Init {
        /// Leer de stdin la contraseña de un repositorio que ya existe
        #[arg(long)]
        password_stdin: bool,
    },
    /// Respaldar ahora y aplicar la retención
    Run {
        /// Recorrer y contar sin subir nada
        #[arg(long)]
        dry_run: bool,
    },
    /// Liberar el espacio de los snapshots que la retención ya olvidó
    Prune,
    /// Listar los snapshots del repositorio
    Snapshots,
    /// Verificar el repositorio
    Check {
        /// Además leer y descifrar una parte de los datos, p. ej. 5% o 1/10
        #[arg(long)]
        read_data: Option<String>,
    },
    /// Restaurar un snapshot, o una ruta dentro de él, en una carpeta vacía
    Restore {
        /// `latest`, un id, o `<id>:/var/vmail/dominio/usuario`
        snapshot: String,
        /// Carpeta destino: no debe existir o debe estar vacía
        #[arg(long)]
        to: PathBuf,
        #[arg(long)]
        dry_run: bool,
    },
    /// Timer diario del respaldo y semanal de la poda
    Auto {
        #[command(subcommand)]
        command: AutoBackupSubcommand,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum StorageSubcommand {
    /// Configuración actual, sin secretos
    Show,
    /// Cambiar la configuración: solo lo que se pase
    Set {
        /// s3 o local
        #[arg(long)]
        kind: Option<String>,
        /// p. ej. https://s3.us-central-1.wasabisys.com
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        bucket: Option<String>,
        /// Carpeta dentro del bucket (una por servidor)
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long)]
        access_key_id: Option<String>,
        /// Leer la secret key de stdin (no queda en el historial ni en ps)
        #[arg(long)]
        secret_stdin: bool,
        /// true: endpoint/bucket (SeaweedFS, MinIO); false: bucket.endpoint
        #[arg(long)]
        path_style: Option<bool>,
        /// Carpeta del repositorio con --kind local
        #[arg(long)]
        local_path: Option<String>,
        /// Carpetas a respaldar, separadas por comas
        #[arg(long)]
        paths: Option<String>,
        /// Patrones a excluir, separados por comas (p. ej. xapian-indexes)
        #[arg(long)]
        exclude: Option<String>,
        #[arg(long)]
        keep_daily: Option<u32>,
        #[arg(long)]
        keep_weekly: Option<u32>,
        #[arg(long)]
        keep_monthly: Option<u32>,
        /// Tope de subida en MB/s (0 = sin tope)
        #[arg(long)]
        upload_limit: Option<u32>,
        /// Comando de shell antes de cada respaldo (p. ej. un mysqldump); "" lo quita
        #[arg(long)]
        pre_command: Option<String>,
    },
    /// Probar la conexión y el repositorio
    Test,
}

#[derive(Subcommand)]
enum AutoBackupSubcommand {
    /// Instalar los timers (respaldo diario 02:30, poda los domingos 05:00)
    Enable {
        #[arg(long, default_value = "*-*-* 02:30:00")]
        schedule: String,
        #[arg(long, default_value = "Sun *-*-* 05:00:00")]
        prune_schedule: String,
        /// Binario a ejecutar; por defecto el actual
        #[arg(long)]
        binary: Option<String>,
    },
    Disable,
    Status,
}

#[derive(Args)]
struct DeployCommand {
    #[command(subcommand)]
    command: DeploySubcommand,
}

#[derive(Subcommand)]
enum DeploySubcommand {
    /// Configurar cómo se despliega una app (crea o reemplaza)
    Setup {
        client: String,
        slug: String,
        /// Repositorio sin tag, p. ej. ghcr.io/nubitio/vinka
        #[arg(long)]
        image: String,
        /// Puerto de la app dentro del contenedor
        #[arg(long)]
        port: u16,
        /// Ruta que debe responder 2xx antes de recibir tráfico, p. ej. /health
        #[arg(long)]
        health_path: Option<String>,
        #[arg(long, default_value_t = 120)]
        health_timeout: u64,
        /// Volumen `origen:destino[:ro]`; repetible
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Límite de memoria, p. ej. 512m
        #[arg(long)]
        memory: Option<String>,
        /// Límite de CPU, p. ej. 2 o 0.5
        #[arg(long)]
        cpus: Option<String>,
        /// Respaldar las bases de la app antes de arrancar la versión nueva
        #[arg(long)]
        backup_db: bool,
        /// Red Docker extra para todos los contenedores (p. ej. la del stack con la base); repetible
        #[arg(long = "network")]
        networks: Vec<String>,
        /// Nombre extra de la web en esas redes (p. ej. `php`, el del servicio en el compose); repetible
        #[arg(long = "network-alias")]
        aliases: Vec<String>,
    },
    /// Agregar o reemplazar un rol: tarea antes del deploy o worker después (misma imagen)
    #[command(
        after_help = "Ejemplos:\n  hostingctl deploy role-set nubit vinka migrate --kind task -- php bin/setup\n  hostingctl deploy role-set nubit vinka worker --kind worker --memory 256m --replaces vinka-worker-1 -- php bin/console messenger:consume async\n\nVariables: las de la app más <env-dir>/<cliente>/<app>.<rol>.env (solo para ese rol); con --no-app-env, solo las del rol."
    )]
    RoleSet {
        client: String,
        slug: String,
        role: String,
        /// task: corre una vez antes de arrancar la web (si falla, no se despliega); worker: proceso permanente
        #[arg(long)]
        kind: String,
        /// Volumen `origen:destino[:ro]`; repetible
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Límite de memoria, p. ej. 256m
        #[arg(long)]
        memory: Option<String>,
        /// Límite de CPU, p. ej. 1 o 0.5
        #[arg(long)]
        cpus: Option<String>,
        /// HEALTHCHECK del worker (comando de shell); sin él se desactiva el de la imagen
        #[arg(long)]
        health_cmd: Option<String>,
        /// Contenedor ajeno (p. ej. de Portainer) que el worker reemplaza: se detiene al arrancar el nuevo
        #[arg(long)]
        replaces: Option<String>,
        /// Segundos máximos de una tarea, o de apagado ordenado de un worker
        #[arg(long)]
        timeout: Option<u64>,
        /// Usar solo <app>.<rol>.env, sin las variables de <app>.env
        #[arg(long)]
        no_app_env: bool,
        /// Imagen hermana `<imagen><sufijo>` con el mismo tag que la web (p. ej. -cron)
        #[arg(long, allow_hyphen_values = true)]
        image_suffix: Option<String>,
        /// Comando completo tras `--`; el primer elemento reemplaza el entrypoint
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Quitar un rol y eliminar su contenedor
    RoleDelete {
        client: String,
        slug: String,
        role: String,
        #[arg(long)]
        yes: bool,
    },
    /// Desplegar una imagen (`<repo>:<tag>` o `<repo>@sha256:...`)
    Run {
        client: String,
        slug: String,
        image_ref: String,
        /// No correr las tareas (migraciones) en este deploy
        #[arg(long)]
        skip_tasks: bool,
        #[arg(long)]
        registry_user: Option<String>,
        /// Leer el token del registro desde stdin (no se guarda)
        #[arg(long)]
        token_stdin: bool,
    },
    /// Volver a la imagen exitosa anterior
    Rollback {
        client: String,
        slug: String,
        /// No correr las tareas (migraciones) con la imagen anterior
        #[arg(long)]
        skip_tasks: bool,
        #[arg(long)]
        registry_user: Option<String>,
        #[arg(long)]
        token_stdin: bool,
    },
    /// Mostrar configuración y últimos deploys de una app
    History {
        client: String,
        slug: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Autorizar una clave SSH (p. ej. de GitHub Actions) a desplegar ciertas apps,
    /// o con --ops una clave de operación para agentes (ver `hostingctl ops-ssh`)
    KeyAdd {
        name: String,
        /// Línea de la clave pública o ruta a un archivo .pub
        #[arg(long)]
        public_key: String,
        /// App `cliente/app` que puede desplegar; repetible
        #[arg(long = "app", required_unless_present = "ops", conflicts_with = "ops")]
        apps: Vec<String>,
        /// Clave de operación: estado, doctor, variables y stacks sin ver secretos, rollback
        #[arg(long)]
        ops: bool,
    },
    KeyList,
    KeyDelete {
        name: String,
        #[arg(long)]
        yes: bool,
    },
    /// Dejar que un repo de GitHub despliegue una app (o corra un script) por OIDC
    #[command(
        after_help = "Ejemplos:\n  hostingctl deploy oidc-add vinka --repo nubitio/vinka --repo-id 123456 --app nubit/vinka\n  hostingctl deploy oidc-add dimexa --repo nubitio/dimexa --repo-id 654321 --hook /usr/local/bin/dimexa-deploy --workflow nubitio/dimexa/.github/workflows/deploy.yml@refs/heads/main\n\nEl id del repo: gh api repos/<dueño>/<repo> --jq .id"
    )]
    OidcAdd {
        /// Nombre del permiso (para los scripts, el que pide el workflow)
        name: String,
        /// Repositorio `dueño/repo`
        #[arg(long)]
        repo: String,
        /// Id numérico del repositorio
        #[arg(long)]
        repo_id: u64,
        /// App `cliente/app` que puede desplegar
        #[arg(long, required_unless_present = "hook", conflicts_with = "hook")]
        app: Option<String>,
        /// Script del servidor que recibe `deploy <commit> <actor>` y el token del registro por stdin
        #[arg(long)]
        hook: Option<PathBuf>,
        /// Rama o tag exigido (claim `ref`)
        #[arg(long = "ref", default_value = "refs/heads/main")]
        git_ref: String,
        /// Entorno de GitHub exigido; vacío acepta cualquiera
        #[arg(long, default_value = "production")]
        environment: String,
        /// Workflow exigido (claim `job_workflow_ref`)
        #[arg(long, default_value = oidc::DEFAULT_WORKFLOW)]
        workflow: String,
    },
    OidcList,
    OidcDelete {
        name: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args)]
struct ClientCommand {
    #[command(subcommand)]
    command: ClientSubcommand,
}

#[derive(Subcommand)]
enum ClientSubcommand {
    /// Cliente externo: sus apps corren aisladas y las opera desde el portal
    Tenant {
        slug: String,
        #[arg(long)]
        off: bool,
    },
    /// Cliente propio: el admin de nubit-control ve y cambia las variables de sus apps (secretos solo por referencia a OpenBao)
    Admin {
        slug: String,
        #[arg(long)]
        off: bool,
    },
    Add {
        slug: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        email: Option<String>,
    },
    Edit {
        slug: String,
        #[arg(long)]
        new_slug: Option<String>,
        #[arg(long)]
        name: String,
        #[arg(long)]
        email: Option<String>,
        #[arg(long)]
        notes: Option<String>,
    },
    Delete {
        slug: String,
        #[arg(long)]
        yes: bool,
    },
    List,
}

#[derive(Args)]
struct AppCommand {
    #[command(subcommand)]
    command: AppSubcommand,
}

#[derive(Subcommand)]
enum ServiceSubcommand {
    /// Crear un postgres para la app de un cliente externo
    Add {
        client: String,
        app: String,
        /// Variable de la app que recibe la conexión
        #[arg(long = "env", default_value = "DATABASE_URL")]
        env_key: String,
    },
    /// Registrar un postgres que ya corre (no se toca)
    Adopt {
        client: String,
        app: String,
        container: String,
    },
    List,
    /// Dejar de respaldar y ofrecer un servicio; no borra contenedor ni datos
    Forget {
        client: String,
        app: String,
    },
    /// Respaldar todos los servicios registrados
    Backup {
        /// Carpeta donde dejar los archivos
        #[arg(long, required_unless_present = "root", conflicts_with = "root")]
        dir: Option<PathBuf>,
        /// Carpeta raíz: escribe en la de hoy y borra los propios que vencieron
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long, default_value_t = services::KEEP_DAYS)]
        keep_days: u32,
    },
    /// El respaldo de cada noche (lo activa solo el primer `add` o `adopt`)
    AutoBackup {
        #[command(subcommand)]
        command: ServiceAutoBackupSubcommand,
    },
    /// Bucket desde el que se descargan los respaldos; la clave secreta se lee
    /// oculta o por stdin
    Downloads {
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        region: String,
        #[arg(long)]
        bucket: String,
        #[arg(long)]
        access_key: String,
    },
}

#[derive(Subcommand)]
enum ServiceAutoBackupSubcommand {
    /// Instalar el timer, o cambiar su carpeta, horario y retención
    Enable {
        #[arg(long, default_value = services::BACKUP_ROOT)]
        root: PathBuf,
        #[arg(long, default_value = services::BACKUP_SCHEDULE)]
        schedule: String,
        #[arg(long, default_value_t = services::KEEP_DAYS)]
        keep_days: u32,
    },
    Disable,
    Status,
}

#[derive(Subcommand)]
enum AppSubcommand {
    /// Servicios de datos de las apps: crear, registrar, respaldar
    Service {
        #[command(subcommand)]
        command: ServiceSubcommand,
    },
    Add {
        client: String,
        slug: String,
        #[arg(long)]
        domain: String,
        #[arg(long)]
        upstream: String,
    },
    Edit {
        client: String,
        slug: String,
        #[arg(long)]
        new_client: Option<String>,
        #[arg(long)]
        new_slug: Option<String>,
        #[arg(long)]
        domain: String,
        #[arg(long)]
        upstream: String,
        #[arg(long)]
        notes: Option<String>,
    },
    Delete {
        client: String,
        slug: String,
        #[arg(long)]
        yes: bool,
    },
    AliasAdd {
        client: String,
        app: String,
        domain: String,
    },
    AliasList {
        client: Option<String>,
        app: Option<String>,
    },
    /// Dejar que el portal de nubit-control vea y opere una app
    PortalAllow {
        client: String,
        app: String,
        /// Variables que el portal puede ver y cambiar, separadas por comas
        #[arg(long = "env", value_delimiter = ',')]
        env_keys: Vec<String>,
    },
    PortalRevoke {
        client: String,
        app: String,
    },
    PortalList,
    /// Lo que el agente ejecuta para una acción del portal
    #[command(hide = true)]
    PortalRun {
        client: String,
        app: String,
        /// restart, rollback, env, exec, download, restore, domain o admin-env (los datos llegan por stdin)
        action: String,
    },
    AliasDelete {
        domain: String,
        #[arg(long)]
        yes: bool,
    },
    Logs {
        client: String,
        slug: String,
        #[arg(long, default_value_t = 200)]
        tail: usize,
        #[arg(long)]
        follow: bool,
        #[arg(long)]
        since: Option<String>,
    },
    Exec {
        client: String,
        slug: String,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    Shell {
        client: String,
        slug: String,
        #[arg(long, default_value = "auto")]
        shell: String,
    },
    Health {
        client: String,
        slug: String,
    },
    List,
}

#[derive(Args)]
struct SshCommand {
    #[command(subcommand)]
    command: SshSubcommand,
}

#[derive(Subcommand)]
enum SshSubcommand {
    UserAdd {
        client: String,
        username: String,
        #[arg(long, default_value = "/bin/bash")]
        shell: String,
        #[arg(long)]
        home_dir: Option<PathBuf>,
        #[arg(long)]
        app: Option<String>,
    },
    UserList,
    UserEdit {
        username: String,
        #[arg(long)]
        client: String,
        #[arg(long, default_value = "/bin/bash")]
        shell: String,
        #[arg(long)]
        app: Option<String>,
    },
    UserDelete {
        username: String,
        #[arg(long)]
        yes: bool,
    },
    KeyAdd {
        username: String,
        label: String,
        public_key: String,
    },
    KeyList {
        username: Option<String>,
    },
    KeyDelete {
        username: String,
        label: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args)]
struct CaddyCommand {
    #[command(subcommand)]
    command: CaddySubcommand,
}

#[derive(Subcommand)]
enum CaddySubcommand {
    Bootstrap,
    Render,
    Apply {
        #[arg(long)]
        reload: bool,
    },
}

#[derive(Args)]
struct DbCommand {
    #[command(subcommand)]
    command: DbSubcommand,
}

#[derive(Args)]
struct WpCommand {
    #[command(subcommand)]
    command: WpSubcommand,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum WpSubcommand {
    /// Crea o migra un sitio WordPress con DB, compose y app proxy
    Provision {
        client: String,
        slug: String,
        #[arg(long)]
        domain: String,
        #[arg(long = "db-server")]
        db_server: String,
        #[arg(long, default_value = "fresh")]
        mode: String,
        #[arg(long)]
        bundle: Option<PathBuf>,
        #[arg(long)]
        archive: Option<PathBuf>,
        #[arg(long)]
        dump: Option<PathBuf>,
        #[arg(long)]
        reuse_existing_files: bool,
        #[arg(long)]
        old_domain: Option<String>,
        #[arg(long)]
        sites_dir: Option<PathBuf>,
        #[arg(long)]
        network: Option<String>,
        #[arg(long)]
        image: Option<String>,
        #[arg(long)]
        cli_image: Option<String>,
        #[arg(long, default_value = "%")]
        db_user_host: String,
        #[arg(long)]
        wp_db_host: Option<String>,
        #[arg(long = "no-apply-caddy", default_value_t = false)]
        no_apply_caddy: bool,
        #[arg(long = "no-reload-caddy", default_value_t = false)]
        no_reload_caddy: bool,
    },
    /// Aplica hardening de seguridad a un sitio WordPress existente
    Harden {
        client: String,
        slug: String,
        #[arg(long)]
        sites_dir: Option<PathBuf>,
        #[arg(long = "no-apply-caddy", default_value_t = false)]
        no_apply_caddy: bool,
        #[arg(long = "no-reload-caddy", default_value_t = false)]
        no_reload_caddy: bool,
    },
    /// Audita hardening y permisos de un sitio WordPress
    Audit {
        client: String,
        slug: String,
        #[arg(long)]
        sites_dir: Option<PathBuf>,
    },
    /// Escanea archivos WordPress buscando indicadores básicos de malware
    Scan {
        client: String,
        slug: String,
        #[arg(long)]
        sites_dir: Option<PathBuf>,
    },
    /// Canonicaliza URLs WordPress a https://dominio sin www y purga caché
    #[command(name = "domain", alias = "canonicalize-domain", alias = "canon")]
    Domain {
        client: String,
        slug: String,
        #[arg(long)]
        domain: String,
        #[arg(long)]
        sites_dir: Option<PathBuf>,
        #[arg(long)]
        network: Option<String>,
        #[arg(long)]
        cli_image: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum DbSubcommand {
    ServerAdd {
        name: String,
        #[arg(long, default_value = "mariadb")]
        kind: String,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 3306)]
        port: u16,
    },
    ServerList,
    CreateDatabase {
        server: String,
        client: String,
        name: String,
    },
    CreateUser {
        server: String,
        username: String,
        #[arg(long, default_value = "%")]
        host: String,
        #[arg(long, conflicts_with = "generate")]
        password: Option<String>,
        #[arg(long)]
        generate: bool,
    },
    Grant {
        server: String,
        client: String,
        database: String,
        username: String,
        #[arg(long, default_value = "%")]
        host: String,
    },
    GrantReassign {
        server: String,
        database: String,
        username: String,
        #[arg(long, default_value = "%")]
        host: String,
        #[arg(long)]
        client: String,
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        env: Option<String>,
    },
    Provision {
        server: String,
        client: String,
        app: String,
        #[arg(long, default_value = "prod")]
        env: String,
        #[arg(long, default_value = "%")]
        host: String,
        #[arg(long)]
        database: Option<String>,
        #[arg(long)]
        username: Option<String>,
        #[arg(long, conflicts_with = "generate")]
        password: Option<String>,
        #[arg(long)]
        generate: bool,
    },
    ResetPassword {
        server: String,
        username: String,
        #[arg(long, default_value = "%")]
        host: String,
        #[arg(long, conflicts_with = "generate")]
        password: Option<String>,
        #[arg(long)]
        generate: bool,
    },
    Backup {
        server: String,
        database: String,
        #[arg(long, default_value = "./backups")]
        out: PathBuf,
    },
    Restore {
        server: String,
        database: String,
        dump: PathBuf,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
    },
    RestoreLatest {
        server: String,
        database: String,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long = "no-pre-backup", default_value_t = false)]
        no_pre_backup: bool,
    },
    BackupList {
        #[arg(long, default_value = "./backups")]
        out: PathBuf,
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        database: Option<String>,
    },
    BackupAll {
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        retention: Option<String>,
        #[arg(long)]
        keep: Option<usize>,
    },
    InstallTimer {
        #[arg(long, default_value = "daily")]
        schedule: String,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, default_value = "/usr/local/bin/hostingctl")]
        binary: String,
    },
    TimerStatus,
    UninstallTimer,
}

fn main() -> Result<()> {
    color_eyre::install()?;
    let cli = Cli::parse();
    let cfg = Config::load_or_create()?;
    let store = Store::open(&cfg.db_path())?;
    secrets::install(&cfg);
    run_command(&cfg, &store, cli.command)
}

fn run_command(cfg: &Config, store: &Store, command: Command) -> Result<()> {
    match command {
        Command::Init => {
            println!("config: {}", Config::default_path()?.display());
            println!("data:   {}", cfg.data_dir.display());
            println!("db:     {}", cfg.db_path().display());
            println!("caddy:  {}", cfg.caddyfile_path.display());
            println!("managed:{}", cfg.caddy_managed_path.display());
        }
        Command::Tui => tui::run(store, cfg)?,
        Command::Status => print_status(cfg, store)?,
        Command::Doctor {
            command: Some(DoctorSubcommand::Auto { command }),
            ..
        } => match command {
            AutoDoctorSubcommand::Enable { schedule, binary } => {
                let binary = match binary {
                    Some(binary) => binary,
                    None => std::env::current_exe()?
                        .canonicalize()?
                        .display()
                        .to_string(),
                };
                if binary.chars().any(char::is_whitespace) {
                    bail!("la ruta del binario no puede tener espacios: {binary}");
                }
                schedule::install_job(
                    &schedule::DOCTOR,
                    &schedule,
                    &format!("{binary} doctor --report"),
                )?;
                println!("✓ doctor diario activado: hostingctl-doctor.timer ({schedule})");
                println!("  logs:   journalctl -u hostingctl-doctor.service");
            }
            AutoDoctorSubcommand::Disable => {
                schedule::uninstall_job(&schedule::DOCTOR)?;
                println!("✓ doctor diario desactivado");
            }
            AutoDoctorSubcommand::Status => {
                let s = schedule::job_status(&schedule::DOCTOR)?;
                println!("enabled: {}", s.enabled);
                println!(
                    "last:    {}{}",
                    s.last_run.unwrap_or_else(|| "never".to_string()),
                    s.last_result.map(|r| format!(" ({r})")).unwrap_or_default()
                );
                println!(
                    "next:    {}",
                    s.next_run.unwrap_or_else(|| "unknown".to_string())
                );
                println!("logs:    journalctl -u hostingctl-doctor.service");
            }
        },
        Command::Doctor {
            no_sites,
            report,
            command: None,
        } => {
            let run = || -> Result<_> {
                let mut checks = doctor::run(cfg, store)?;
                if !no_sites {
                    checks.extend(doctor::sites(store)?);
                }
                Ok(checks)
            };
            // El del timer espera antes de dar la alarma.
            let checks = if report {
                doctor::until_settled(run)?
            } else {
                run()?
            };
            if report {
                events::emit(&doctor::report_event(&checks));
            }
            let failed = checks.iter().any(|check| !check.ok);
            doctor::print(&checks);
            if failed {
                std::process::exit(1);
            }
        }
        Command::Client(cmd) => match cmd.command {
            ClientSubcommand::Add { slug, name, email } => {
                let client = store.add_client(&slug, &name, email.as_deref())?;
                println!("cliente creado: {} ({})", client.slug, client.id);
            }
            ClientSubcommand::Edit {
                slug,
                new_slug,
                name,
                email,
                notes,
            } => {
                let client = find_client(store, &slug)?;
                let next_slug = new_slug.as_deref().unwrap_or(&slug);
                store.update_client(
                    &client.id,
                    next_slug,
                    &name,
                    email.as_deref(),
                    notes.as_deref(),
                )?;
                println!("cliente actualizado: {}", next_slug);
            }
            ClientSubcommand::Delete { slug, yes } => {
                require_yes(yes, "delete client")?;
                let client = find_client(store, &slug)?;
                store.delete_client(&client.id)?;
                println!("cliente eliminado: {}", slug);
            }
            ClientSubcommand::Tenant { slug, off } => {
                let client = find_client(store, &slug)?;
                store.set_client_tenant(&client.id, !off)?;
                println!(
                    "{slug}: {}. Sus apps cambian en el próximo deploy.",
                    if off {
                        "ya no es cliente externo"
                    } else {
                        "cliente externo (apps aisladas, con consola en el portal)"
                    }
                );
            }
            ClientSubcommand::Admin { slug, off } => {
                let client = find_client(store, &slug)?;
                if !off && store.client_is_tenant(&client.slug)? {
                    bail!("{slug} es un cliente externo: sus apps las opera él desde el portal");
                }
                store.set_client_admin(&client.id, !off)?;
                println!(
                    "{slug}: {}.",
                    if off {
                        "sus apps ya no se administran desde Control"
                    } else {
                        "el admin de Control ve y cambia las variables de sus apps"
                    }
                );
            }
            ClientSubcommand::List => {
                for c in store.list_clients()? {
                    let kind = if store.client_is_tenant(&c.slug)? {
                        "externo"
                    } else if store.client_is_admin(&c.slug)? {
                        "admin"
                    } else {
                        ""
                    };
                    println!(
                        "{}\t{}\t{}\t{kind}",
                        c.slug,
                        c.name,
                        c.email.unwrap_or_default()
                    );
                }
            }
        },
        Command::App(cmd) => match cmd.command {
            AppSubcommand::Add {
                client,
                slug,
                domain,
                upstream,
            } => {
                let app = store.add_app(&client, &slug, &domain, &upstream)?;
                println!(
                    "app creada: {}/{} {} -> {}",
                    app.client_slug, app.slug, app.domain, app.upstream
                );
            }
            AppSubcommand::List => {
                for a in store.list_apps()? {
                    println!("{}/{}\t{}\t{}", a.client_slug, a.slug, a.domain, a.upstream);
                }
            }
            AppSubcommand::Edit {
                client,
                slug,
                new_client,
                new_slug,
                domain,
                upstream,
                notes,
            } => {
                let app = find_app(store, &client, &slug)?;
                let next_client = new_client.as_deref().unwrap_or(&client);
                let next_slug = new_slug.as_deref().unwrap_or(&slug);
                store.update_app(
                    &app.id,
                    next_client,
                    next_slug,
                    &domain,
                    &upstream,
                    notes.as_deref(),
                )?;
                println!("app actualizada: {}/{}", next_client, next_slug);
            }
            AppSubcommand::Delete { client, slug, yes } => {
                require_yes(yes, "delete app")?;
                let app = find_app(store, &client, &slug)?;
                store.delete_app(&app.id)?;
                println!("app eliminada: {}/{}", client, slug);
            }
            AppSubcommand::AliasAdd {
                client,
                app,
                domain,
            } => {
                let app = find_app(store, &client, &app)?;
                let alias = store.add_domain_alias(&app.id, &domain)?;
                println!(
                    "alias creado: {} -> {}/{}",
                    alias.domain, app.client_slug, app.slug
                );
            }
            AppSubcommand::AliasList { client, app } => {
                let aliases = store.list_domain_aliases()?;
                for alias in aliases {
                    let Some(parent) = store
                        .list_apps()?
                        .into_iter()
                        .find(|a| a.id == alias.app_id)
                    else {
                        continue;
                    };
                    if client.as_deref().is_some_and(|c| c != parent.client_slug) {
                        continue;
                    }
                    if app.as_deref().is_some_and(|s| s != parent.slug) {
                        continue;
                    }
                    println!("{}\t{}/{}", alias.domain, parent.client_slug, parent.slug);
                }
            }
            AppSubcommand::AliasDelete { domain, yes } => {
                require_yes(yes, "delete alias")?;
                let alias = find_alias_by_domain(store, &domain)?;
                store.delete_domain_alias(&alias.id)?;
                println!("alias eliminado: {}", domain);
            }
            AppSubcommand::PortalAllow {
                client,
                app,
                env_keys,
            } => {
                let target = find_app(store, &client, &app)?;
                if store.deploy_target(&target.id)?.is_none() {
                    color_eyre::eyre::bail!(
                        "{client}/{app} no tiene deploy configurado (hostingctl deploy setup)"
                    );
                }
                for key in &env_keys {
                    envfile::validate_key(key)?;
                }
                store.put_portal_grant(&target.id, &env_keys)?;
                println!(
                    "portal habilitado para {client}/{app}; variables: {}",
                    if env_keys.is_empty() {
                        "ninguna".to_string()
                    } else {
                        env_keys.join(", ")
                    }
                );
            }
            AppSubcommand::PortalRevoke { client, app } => {
                let target = find_app(store, &client, &app)?;
                if store.delete_portal_grant(&target.id)? {
                    println!("portal deshabilitado para {client}/{app}");
                } else {
                    println!("{client}/{app} no estaba habilitada");
                }
            }
            AppSubcommand::Service { command } => match command {
                ServiceSubcommand::Add {
                    client,
                    app,
                    env_key,
                } => {
                    let target = find_app(store, &client, &app)?;
                    let name = services::create_postgres(cfg, store, &target, &env_key)?;
                    println!("{name} creado; {env_key} se aplica en el próximo deploy");
                    ensure_backups_scheduled();
                }
                ServiceSubcommand::Adopt {
                    client,
                    app,
                    container,
                } => {
                    let target = find_app(store, &client, &app)?;
                    services::adopt_postgres(store, &target, &container)?;
                    println!("{container} registrado para {client}/{app}");
                    ensure_backups_scheduled();
                }
                ServiceSubcommand::List => {
                    for app in store.list_apps()? {
                        for s in store.app_services(&app.id)? {
                            println!(
                                "{}/{}\t{}\t{}\t{}",
                                app.client_slug,
                                app.slug,
                                s.kind,
                                s.container,
                                s.last_backup_at.as_deref().unwrap_or("sin respaldo")
                            );
                        }
                    }
                }
                ServiceSubcommand::Forget { client, app } => {
                    let target = find_app(store, &client, &app)?;
                    if store.delete_app_service(&target.id, services::POSTGRES)? {
                        println!("servicio olvidado; el contenedor y los datos siguen ahí");
                    } else {
                        println!("{client}/{app} no tiene servicios registrados");
                    }
                }
                ServiceSubcommand::Backup {
                    dir,
                    root,
                    keep_days,
                } => match (dir, root) {
                    (_, Some(root)) => services::backup_daily(store, &root, keep_days)?,
                    (Some(dir), None) => services::backup_all(store, &dir)?,
                    (None, None) => bail!("indica --dir o --root"),
                },
                ServiceSubcommand::AutoBackup { command } => match command {
                    ServiceAutoBackupSubcommand::Enable {
                        root,
                        schedule,
                        keep_days,
                    } => {
                        services::schedule_backups(
                            &current_binary(None)?,
                            &root,
                            &schedule,
                            keep_days,
                        )?;
                        println!(
                            "✓ respaldo de bases activado ({schedule}) en {}",
                            root.display()
                        );
                    }
                    ServiceAutoBackupSubcommand::Disable => {
                        schedule::uninstall_job(&schedule::SERVICE_BACKUP)?;
                        println!("✓ respaldo de bases desactivado");
                    }
                    ServiceAutoBackupSubcommand::Status => {
                        let s = schedule::job_status(&schedule::SERVICE_BACKUP)?;
                        println!("enabled: {}", s.enabled);
                        println!(
                            "last:    {}{}",
                            s.last_run.unwrap_or_else(|| "never".to_string()),
                            s.last_result.map(|r| format!(" ({r})")).unwrap_or_default()
                        );
                        println!(
                            "next:    {}",
                            s.next_run.unwrap_or_else(|| "unknown".to_string())
                        );
                        println!("logs:    journalctl -u hostingctl-service-backup.service");
                    }
                },
                ServiceSubcommand::Downloads {
                    endpoint,
                    region,
                    bucket,
                    access_key,
                } => {
                    let secret_key = envfile::prompt_hidden("clave secreta: ")?;
                    services::save_downloads(&services::Downloads {
                        endpoint,
                        region,
                        bucket,
                        access_key,
                        secret_key,
                    })?;
                    println!("descargas configuradas");
                }
            },
            AppSubcommand::PortalList => {
                for app in store.list_apps()? {
                    if let Some(keys) = store.portal_grant(&app.id)? {
                        println!("{}/{}\t{}", app.client_slug, app.slug, keys.join(","));
                    }
                }
            }
            AppSubcommand::PortalRun {
                client,
                app,
                action,
            } => {
                let reference = format!("{client}/{app}");
                let actor = ci_deploy::actor_from_env().unwrap_or_else(local_actor);
                let options = |skip_tasks| deploy::Options {
                    actor: actor.clone(),
                    registry: None,
                    skip_tasks,
                };
                let portal_app =
                    || Ok::<_, color_eyre::Report>(portal::allowed(cfg, store, &reference)?.app);
                match action.as_str() {
                    // Lo del admin de Control tiene su propio permiso (`client admin`).
                    "admin-env" => {
                        let changes: portal::EnvChanges =
                            serde_json::from_reader(std::io::stdin().lock())?;
                        admin::apply_env(cfg, store, &reference, &changes, &options(false))?;
                    }
                    "restart" => deploy::redeploy(cfg, store, &portal_app()?.id, &options(false))?,
                    // Sin tareas: las migraciones de la versión anterior no deben
                    // correr sobre una base ya migrada.
                    "rollback" => deploy::rollback(cfg, store, &portal_app()?.id, &options(true))?,
                    "env" => {
                        let changes: portal::EnvChanges =
                            serde_json::from_reader(std::io::stdin().lock())?;
                        portal::apply_env(cfg, store, &reference, &changes, &options(false))?;
                    }
                    "exec" => {
                        let request: portal::Exec =
                            serde_json::from_reader(std::io::stdin().lock())?;
                        let code = portal::exec(cfg, store, &reference, &request)?;
                        std::process::exit(code);
                    }
                    "download" => {
                        let mut kind = String::new();
                        std::io::stdin().read_line(&mut kind)?;
                        let access = portal::allowed(cfg, store, &reference)?;
                        portal::check_download(&access, store, kind.trim())?;
                        let link = services::download_link(cfg, store, &access.app, kind.trim())?;
                        println!("{link}");
                    }
                    "restore" => {
                        let request: portal::Restore =
                            serde_json::from_reader(std::io::stdin().lock())?;
                        let access = portal::allowed(cfg, store, &reference)?;
                        portal::check_restore(&access, store, &request)?;
                        restore::restore(store, &access.app, &request.service, &request.at)?;
                        println!("✓ base restaurada; la anterior quedó guardada");
                    }
                    "domain" => {
                        let change: domains::Change =
                            serde_json::from_reader(std::io::stdin().lock())?;
                        let access = portal::allowed(cfg, store, &reference)?;
                        portal::check_domain(&access, store, &change)?;
                        domains::apply(cfg, store, &access.app, &change)?;
                        println!("✓ dominios actualizados");
                    }
                    other => color_eyre::eyre::bail!("acción desconocida: {other}"),
                }
            }
            AppSubcommand::Logs {
                client,
                slug,
                tail,
                follow,
                since,
            } => {
                let app = find_app(store, &client, &slug)?;
                let container = container_for_app(&app)?;
                docker::logs(&container, tail, follow, since.as_deref())?;
            }
            AppSubcommand::Exec {
                client,
                slug,
                command,
            } => {
                let app = find_app(store, &client, &slug)?;
                let container = container_for_app(&app)?;
                docker::exec(&container, &command)?;
            }
            AppSubcommand::Shell {
                client,
                slug,
                shell,
            } => {
                let app = find_app(store, &client, &slug)?;
                let container = container_for_app(&app)?;
                docker::shell(&container, &shell)?;
            }
            AppSubcommand::Health { client, slug } => {
                let app = find_app(store, &client, &slug)?;
                let checks = app_health(cfg, store, &app)?;
                print_health_checks(&checks);
                if checks.iter().any(|check| !check.ok) {
                    std::process::exit(1);
                }
            }
        },
        Command::Ssh(cmd) => match cmd.command {
            SshSubcommand::UserAdd {
                client,
                username,
                shell,
                home_dir,
                app,
            } => {
                let home_dir = home_dir
                    .unwrap_or_else(|| PathBuf::from(format!("/home/{username}")))
                    .to_string_lossy()
                    .to_string();
                ssh::create_user(&username, &shell, &home_dir)?;
                match store.add_ssh_user(&username, &client, &shell, &home_dir, app.as_deref()) {
                    Ok(user) => println!("usuario SSH creado: {} ({})", user.username, user.id),
                    Err(e) => {
                        let _ = ssh::delete_user(&username);
                        return Err(e);
                    }
                }
            }
            SshSubcommand::UserList => {
                for user in store.list_ssh_users()? {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        user.client_slug,
                        user.app_slug.unwrap_or_default(),
                        user.username,
                        user.shell,
                        user.home_dir
                    );
                }
            }
            SshSubcommand::UserEdit {
                username,
                client,
                shell,
                app,
            } => {
                let user = find_ssh_user(store, &username)?;
                if user.shell != shell {
                    ssh::set_shell(&username, &shell)?;
                }
                store.update_ssh_user(&user.id, &client, &shell, app.as_deref())?;
                println!("usuario SSH actualizado: {}", username);
            }
            SshSubcommand::UserDelete { username, yes } => {
                require_yes(yes, "delete ssh user")?;
                let user = find_ssh_user(store, &username)?;
                store.delete_ssh_user(&user.id)?;
                ssh::delete_user(&username)?;
                println!("usuario SSH eliminado: {}", username);
            }
            SshSubcommand::KeyAdd {
                username,
                label,
                public_key,
            } => {
                let user = find_ssh_user(store, &username)?;
                let key = store.add_ssh_key(&user.id, &label, &public_key)?;
                let keys = store.keys_for_user(&user.id)?;
                ssh::sync_authorized_keys(&username, &user.home_dir, &keys)?;
                println!("clave SSH creada: {} ({})", key.label, username);
            }
            SshSubcommand::KeyList { username } => {
                let keys = store.list_ssh_keys()?;
                let users = store.list_ssh_users()?;
                for key in keys {
                    let Some(user) = users.iter().find(|u| u.id == key.user_id) else {
                        continue;
                    };
                    if username
                        .as_deref()
                        .is_some_and(|name| name != user.username)
                    {
                        continue;
                    }
                    println!("{}\t{}\t{}", user.username, key.label, key.public_key);
                }
            }
            SshSubcommand::KeyDelete {
                username,
                label,
                yes,
            } => {
                require_yes(yes, "delete ssh key")?;
                let user = find_ssh_user(store, &username)?;
                let key = store
                    .keys_for_user(&user.id)?
                    .into_iter()
                    .find(|key| key.label == label)
                    .ok_or_else(|| color_eyre::eyre::eyre!("clave no encontrada: {}", label))?;
                store.delete_ssh_key(&key.id)?;
                let keys = store.keys_for_user(&user.id)?;
                ssh::sync_authorized_keys(&username, &user.home_dir, &keys)?;
                println!("clave SSH eliminada: {} ({})", label, username);
            }
        },
        Command::Caddy(cmd) => match cmd.command {
            CaddySubcommand::Bootstrap => {
                let changed = caddy::bootstrap(cfg)?;
                if changed {
                    println!("import agregado a {}", cfg.caddyfile_path.display());
                } else {
                    println!("import ya existía en {}", cfg.caddyfile_path.display());
                }
            }
            CaddySubcommand::Render => print!(
                "{}",
                caddy::render_block(&store.list_apps()?, &store.list_domain_aliases()?)
            ),
            CaddySubcommand::Apply { reload } => {
                caddy::apply(
                    cfg,
                    &store.list_apps()?,
                    &store.list_domain_aliases()?,
                    reload,
                )?;
                println!(
                    "Caddy managed actualizado: {}",
                    cfg.caddy_managed_path.display()
                );
            }
        },
        Command::Export { out } => {
            let exported = export::write(store, &out)?;
            println!(
                "export creado: {} (clients={}, apps={}, db_servers={}, grants={}, ssh_users={}, ssh_keys={}, aliases={})",
                out.display(),
                exported.clients.len(),
                exported.apps.len(),
                exported.db_servers.len(),
                exported.database_grants.len(),
                exported.ssh_users.len(),
                exported.ssh_keys.len(),
                exported.domain_aliases.len(),
            );
        }
        Command::Update {
            check,
            force,
            unattended,
        } => {
            if unattended {
                update::run_unattended(&cfg.data_dir.join("locks"))?;
            } else {
                update::run(check, force)?;
            }
        }
        Command::Agent(cmd) => match cmd.command {
            AgentSubcommand::Run => agent::run(cfg, store)?,
            AgentSubcommand::Install {
                control_url,
                binary,
                profile,
            } => {
                let profile = agent::command::Profile::parse(&profile)?;
                let binary = match binary {
                    Some(binary) => binary,
                    None => std::env::current_exe()?
                        .canonicalize()?
                        .display()
                        .to_string(),
                };
                eprintln!(
                    "Pega el token del servidor (POST /api/servers/{{id}}/rotate-token) y Enter:"
                );
                let mut token = String::new();
                std::io::stdin().read_line(&mut token)?;
                agent::install(&binary, &control_url, &token, profile)?;
                println!("✓ agente instalado: {}.service", agent::UNIT_NAME);
                println!("  config: {}", agent::ENV_FILE);
                println!("  logs:   journalctl -u {}", agent::UNIT_NAME);
            }
            AgentSubcommand::Uninstall => {
                agent::uninstall()?;
                println!(
                    "✓ agente detenido y quitado ({} se conserva)",
                    agent::ENV_FILE
                );
            }
            AgentSubcommand::Status { limit } => {
                println!("servicio:    {}", agent::service_state());
                println!("versión:     v{}", env!("CARGO_PKG_VERSION"));
                let profile = agent::command::Profile::parse(
                    &std::env::var("NUBIT_AGENT_PROFILE").unwrap_or_else(|_| {
                        std::fs::read_to_string(agent::ENV_FILE)
                            .ok()
                            .and_then(|raw| {
                                raw.lines()
                                    .find_map(|l| l.strip_prefix("NUBIT_AGENT_PROFILE="))
                                    .map(str::to_string)
                            })
                            .unwrap_or_default()
                    }),
                )?;
                println!("perfil:      {}", profile.as_str());
                println!("capacidades: {}", profile.capabilities().join(", "));
                println!("pendientes:  {}", agent::journal::pending_count(store)?);
                let recent = agent::journal::recent(store, limit)?;
                if !recent.is_empty() {
                    println!();
                }
                for entry in recent {
                    let reported = match (&entry.reported_at, &entry.report_note) {
                        (_, Some(note)) => note.clone(),
                        (Some(_), None) => "reportado".to_string(),
                        (None, _) => "pendiente".to_string(),
                    };
                    println!(
                        "{}  #{:<8} {:<28} {:<10} {}{}",
                        entry.finished_at,
                        entry.command_id,
                        entry.command_type,
                        entry.status,
                        reported,
                        entry.error.map(|e| format!(" — {e}")).unwrap_or_default()
                    );
                }
            }
        },
        Command::Image(cmd) => match cmd.command {
            ImageSubcommand::Prune { days, apply } => {
                if days < 1 {
                    bail!("--days debe ser al menos 1");
                }
                let report = images::prune(
                    store,
                    cfg.deploy_keep_images,
                    chrono::Duration::days(days),
                    apply,
                )?;
                images::print(&report, apply, days);
                if !report.failed.is_empty() {
                    std::process::exit(1);
                }
            }
            ImageSubcommand::AutoPrune { command } => match command {
                AutoPruneSubcommand::Enable {
                    schedule,
                    days,
                    binary,
                } => {
                    if days < 1 {
                        bail!("--days debe ser al menos 1");
                    }
                    let binary = match binary {
                        Some(binary) => binary,
                        None => std::env::current_exe()?
                            .canonicalize()?
                            .display()
                            .to_string(),
                    };
                    if binary.chars().any(char::is_whitespace) {
                        bail!("la ruta del binario no puede tener espacios: {binary}");
                    }
                    schedule::install_job(
                        &schedule::IMAGE_PRUNE,
                        &schedule,
                        &format!("{binary} image prune --days {days} --apply"),
                    )?;
                    println!(
                        "✓ limpieza de imágenes activada: hostingctl-image-prune.timer ({schedule})"
                    );
                    println!("  logs:   journalctl -u hostingctl-image-prune.service");
                }
                AutoPruneSubcommand::Disable => {
                    schedule::uninstall_job(&schedule::IMAGE_PRUNE)?;
                    println!("✓ limpieza de imágenes desactivada");
                }
                AutoPruneSubcommand::Status => {
                    let s = schedule::job_status(&schedule::IMAGE_PRUNE)?;
                    println!("enabled: {}", s.enabled);
                    println!(
                        "last:    {}{}",
                        s.last_run.unwrap_or_else(|| "never".to_string()),
                        s.last_result.map(|r| format!(" ({r})")).unwrap_or_default()
                    );
                    println!(
                        "next:    {}",
                        s.next_run.unwrap_or_else(|| "unknown".to_string())
                    );
                    println!("logs:    journalctl -u hostingctl-image-prune.service");
                }
            },
        },
        Command::AutoUpdate(cmd) => match cmd.command {
            AutoUpdateSubcommand::Enable { schedule, binary } => {
                let binary = match binary {
                    Some(binary) => binary,
                    None => std::env::current_exe()?
                        .canonicalize()?
                        .display()
                        .to_string(),
                };
                if binary.chars().any(char::is_whitespace) {
                    bail!("la ruta del binario no puede tener espacios: {binary}");
                }
                schedule::install_job(
                    &schedule::UPDATE,
                    &schedule,
                    &format!("{binary} update --unattended"),
                )?;
                println!("✓ auto-update activado: hostingctl-update.timer ({schedule})");
                println!("  logs:   journalctl -u hostingctl-update.service");
                println!("  status: hostingctl auto-update status");
            }
            AutoUpdateSubcommand::Disable => {
                schedule::uninstall_job(&schedule::UPDATE)?;
                println!("✓ auto-update desactivado");
            }
            AutoUpdateSubcommand::Status => {
                let s = schedule::job_status(&schedule::UPDATE)?;
                println!("version: v{}", env!("CARGO_PKG_VERSION"));
                println!("enabled: {}", s.enabled);
                println!(
                    "last:    {}{}",
                    s.last_run.unwrap_or_else(|| "never".to_string()),
                    s.last_result.map(|r| format!(" ({r})")).unwrap_or_default()
                );
                println!(
                    "next:    {}",
                    s.next_run.unwrap_or_else(|| "unknown".to_string())
                );
                println!("logs:    journalctl -u hostingctl-update.service");
            }
        },
        Command::Import { path, dry_run, yes } => {
            let imported = export::read(&path)?;
            if dry_run {
                println!(
                    "dry-run OK: {} (version={}, clients={}, apps={}, db_servers={}, grants={}, ssh_users={}, ssh_keys={}, aliases={})",
                    path.display(),
                    imported.version,
                    imported.clients.len(),
                    imported.apps.len(),
                    imported.db_servers.len(),
                    imported.database_grants.len(),
                    imported.ssh_users.len(),
                    imported.ssh_keys.len(),
                    imported.domain_aliases.len(),
                );
            } else {
                if !yes {
                    bail!("import requiere --yes; usa --dry-run para validar sin aplicar");
                }
                let summary = export::import(store, &imported)?;
                println!(
                    "import aplicado: clients={}, apps={}, db_servers={}, grants={}, ssh_users={}, ssh_keys={}, aliases={}",
                    summary.clients,
                    summary.apps,
                    summary.db_servers,
                    summary.database_grants,
                    summary.ssh_users,
                    summary.ssh_keys,
                    summary.domain_aliases,
                );
            }
        }
        Command::Db(cmd) => match cmd.command {
            DbSubcommand::ServerAdd {
                name,
                kind,
                host,
                port,
            } => {
                if kind != "mariadb" && kind != "mysql" && kind != "mssql" {
                    bail!("kind no soportado: {}; usa mariadb, mysql o mssql", kind);
                }
                let server = store.add_db_server(&name, &kind, &host, port)?;
                println!(
                    "db server creado: {} ({}) {}:{}",
                    server.name, server.kind, server.host, server.port
                );
                println!(
                    "credencial: define HOSTINGCTL_DB_{}_URL o [db_servers.{}].url",
                    server.name.to_ascii_uppercase().replace('-', "_"),
                    server.name
                );
            }
            DbSubcommand::ServerList => {
                for s in store.list_db_servers()? {
                    println!("{}\t{}\t{}:{}", s.name, s.kind, s.host, s.port);
                }
            }
            DbSubcommand::CreateDatabase {
                server,
                client: _,
                name,
            } => {
                let server = store.db_server(&server)?;
                db::create_database(cfg, &server, &name)?;
                println!("database lista: {}", name);
            }
            DbSubcommand::CreateUser {
                server,
                username,
                host,
                password,
                generate,
            } => {
                let password = resolve_password(password, generate)?;
                let server = store.db_server(&server)?;
                db::create_user(cfg, &server, &username, &host, &password)?;
                println!("usuario listo: '{}'@'{}'", username, host);
                print_secret(&password);
            }
            DbSubcommand::Grant {
                server,
                client,
                database,
                username,
                host,
            } => {
                let server = store.db_server(&server)?;
                db::grant_all(
                    cfg, store, &server, &client, None, "prod", &database, &username, &host,
                )?;
                println!(
                    "grant aplicado: {}.* -> '{}'@'{}'",
                    database, username, host
                );
            }
            DbSubcommand::GrantReassign {
                server,
                database,
                username,
                host,
                client,
                app,
                env,
            } => {
                let grant = find_database_grant(store, &server, &database, &username, &host)?;
                store.reassign_database_grant(
                    &grant.id,
                    &client,
                    app.as_deref(),
                    env.as_deref(),
                )?;
                println!(
                    "grant reasignado: {} '{}'@'{}' -> client={} app={} env={}",
                    database,
                    username,
                    host,
                    client,
                    app.unwrap_or_else(|| "-".to_string()),
                    env.unwrap_or(grant.env)
                );
            }
            DbSubcommand::Provision {
                server,
                client,
                app,
                env,
                host,
                database,
                username,
                password,
                generate,
            } => {
                let password = resolve_password(password, generate)?;
                let server = store.db_server(&server)?;
                let provisioned = db::provision(
                    cfg,
                    store,
                    &server,
                    &client,
                    &app,
                    &env,
                    &host,
                    database.as_deref(),
                    username.as_deref(),
                    password,
                )?;
                println!("database lista: {}", provisioned.database);
                println!(
                    "usuario listo: '{}'@'{}'",
                    provisioned.username, provisioned.host
                );
                print_secret(&provisioned.password);
            }
            DbSubcommand::ResetPassword {
                server,
                username,
                host,
                password,
                generate,
            } => {
                let password = resolve_password(password, generate)?;
                let server = store.db_server(&server)?;
                db::reset_password(cfg, &server, &username, &host, &password)?;
                println!("password actualizado: '{}'@'{}'", username, host);
                print_secret(&password);
            }
            DbSubcommand::Backup {
                server,
                database,
                out,
            } => {
                let server = store.db_server(&server)?;
                let path = backup::backup(cfg, &server, &database, &out)?;
                println!("backup creado: {}", path.display());
            }
            DbSubcommand::Restore {
                server,
                database,
                dump,
                yes,
                dry_run,
            } => {
                let server = store.db_server(&server)?;
                if dry_run {
                    backup::dry_run_restore(cfg, &server, &database, &dump)?;
                    println!("dry-run OK: {} <- {}", database, dump.display());
                } else {
                    if !yes {
                        bail!("restore requiere --yes; usa --dry-run para validar sin aplicar");
                    }
                    backup::restore(cfg, &server, &database, &dump)?;
                    println!("restore aplicado: {} <- {}", database, dump.display());
                }
            }
            DbSubcommand::RestoreLatest {
                server,
                database,
                yes,
                dry_run,
                out,
                no_pre_backup,
            } => {
                let out_dir = out.unwrap_or_else(|| cfg.backups_root());
                let server = store.db_server(&server)?;
                let dump =
                    backup::latest_backup(&out_dir, &server.name, &database)?.ok_or_else(|| {
                        color_eyre::eyre::eyre!(
                            "no hay backups para {}/{} en {}",
                            server.name,
                            database,
                            out_dir.display()
                        )
                    })?;

                if dry_run {
                    backup::dry_run_restore(cfg, &server, &database, &dump)?;
                    println!("dry-run OK: {} <- {}", database, dump.display());
                } else {
                    if !yes {
                        bail!(
                            "restore-latest requiere --yes; usa --dry-run para validar sin aplicar"
                        );
                    }
                    if !no_pre_backup {
                        let pre = backup::backup(cfg, &server, &database, &out_dir)?;
                        println!("backup pre-restore: {}", pre.display());
                    }
                    backup::restore(cfg, &server, &database, &dump)?;
                    println!("restore aplicado: {} <- {}", database, dump.display());
                }
            }
            DbSubcommand::BackupList {
                out,
                server,
                database,
            } => {
                let files = backup::list_backups(&out, server.as_deref(), database.as_deref())?;
                for file in files {
                    println!("{}", file.display());
                }
            }
            DbSubcommand::BackupAll {
                out,
                retention,
                keep,
            } => {
                let out_dir = out.unwrap_or_else(|| cfg.backups_root());
                let grants = store.list_database_grants()?;
                let mut seen = std::collections::HashSet::new();
                let mut ok = 0usize;
                let mut errs = 0usize;
                for grant in &grants {
                    let key = (grant.server_name.clone(), grant.db_name.clone());
                    if !seen.insert(key) {
                        continue;
                    }
                    match store.db_server(&grant.server_name) {
                        Err(e) => {
                            eprintln!("[skip] {} — {}", grant.server_name, e);
                            errs += 1;
                        }
                        Ok(server) => {
                            match backup::backup(cfg, &server, &grant.db_name, &out_dir) {
                                Ok(path) => {
                                    println!("✓ {} — {}", grant.db_name, path.display());
                                    ok += 1;
                                }
                                Err(e) => {
                                    eprintln!("✗ {} — {}", grant.db_name, e);
                                    errs += 1;
                                }
                            }
                        }
                    }
                }
                if retention.is_some() || keep.is_some() {
                    let retention_days =
                        retention.as_deref().map(parse_retention_days).transpose()?;
                    let removed = backup::prune_backups(&out_dir, keep, retention_days)?;
                    for file in &removed {
                        println!("pruned {}", file.display());
                    }
                    println!("{} backups podados", removed.len());
                }
                println!("\n{} backups OK, {} errores", ok, errs);
                if errs > 0 {
                    std::process::exit(1);
                }
            }
            DbSubcommand::InstallTimer {
                schedule,
                out,
                binary,
            } => {
                let out_dir = out.unwrap_or_else(|| cfg.backups_root());
                schedule::install(&schedule, &out_dir, &binary)?;
                println!("✓ timer instalado: hostingctl-backup.timer ({})", schedule);
                println!("  logs:   journalctl -u hostingctl-backup.service");
                println!("  status: hostingctl db timer-status");
            }
            DbSubcommand::TimerStatus => {
                let s = schedule::status()?;
                println!("service: {}", s.service_path);
                println!("timer:   {}", s.timer_path);
                println!("enabled: {}", s.enabled);
                println!(
                    "last:    {}",
                    s.last_run.unwrap_or_else(|| "never".to_string())
                );
                println!(
                    "next:    {}",
                    s.next_run.unwrap_or_else(|| "unknown".to_string())
                );
            }
            DbSubcommand::UninstallTimer => {
                schedule::uninstall()?;
                println!("✓ timer desinstalado");
            }
        },
        Command::Env(cmd) => run_env(cfg, store, cmd.command)?,
        Command::Backup(cmd) => run_backup(cfg, cmd.command)?,
        Command::Secrets(cmd) => run_secrets(cfg, store, cmd.command)?,
        Command::Stack(cmd) => run_stack(store, cmd.command)?,
        Command::DeploySsh { key } => deploy::serve_ssh(cfg, store, &key)?,
        Command::OpsSsh { key } => serve_ops_ssh(cfg, store, &key)?,
        Command::Deploy(cmd) => match cmd.command {
            DeploySubcommand::Setup {
                client,
                slug,
                image,
                port,
                health_path,
                health_timeout,
                volumes,
                memory,
                cpus,
                backup_db,
                networks,
                aliases,
            } => {
                let app = find_app(store, &client, &slug)?;
                deploy::validate_image_repo(&image)?;
                if let Some(path) = &health_path
                    && (!path.starts_with('/') || path.chars().any(char::is_whitespace))
                {
                    bail!("--health-path debe empezar con / y no tener espacios");
                }
                for volume in &volumes {
                    deploy::validate_volume(volume)?;
                }
                if let Some(memory) = &memory {
                    deploy::validate_memory(memory)?;
                }
                if let Some(cpus) = &cpus {
                    deploy::validate_cpus(cpus)?;
                }
                for network in &networks {
                    deploy::validate_docker_name("red", network)?;
                }
                for alias in &aliases {
                    deploy::validate_docker_name("alias", alias)?;
                }
                if !aliases.is_empty() && networks.is_empty() {
                    bail!("--network-alias necesita al menos una --network del stack");
                }
                store.upsert_deploy_target(&store::DeployTarget {
                    app_id: app.id.clone(),
                    image,
                    port,
                    health_path,
                    health_timeout_secs: health_timeout,
                    volumes,
                    memory,
                    cpus,
                    backup_db,
                    networks,
                    aliases,
                    created_at: chrono::Utc::now(),
                })?;
                println!("deploy configurado: {}/{}", client, slug);
                println!(
                    "env:  {}/{}/{}.env (opcional, chmod 600)",
                    cfg.deploy_env_dir.display(),
                    client,
                    slug
                );
            }
            DeploySubcommand::RoleSet {
                client,
                slug,
                role,
                kind,
                volumes,
                memory,
                cpus,
                health_cmd,
                replaces,
                timeout,
                no_app_env,
                image_suffix,
                command,
            } => {
                let app = find_app(store, &client, &slug)?;
                if store.deploy_target(&app.id)?.is_none() {
                    bail!("configura primero el deploy de la app con `hostingctl deploy setup`");
                }
                let kind = store::RoleKind::parse(&kind)?;
                for volume in &volumes {
                    deploy::validate_volume(volume)?;
                }
                if let Some(memory) = &memory {
                    deploy::validate_memory(memory)?;
                }
                if let Some(cpus) = &cpus {
                    deploy::validate_cpus(cpus)?;
                }
                if let Some(old) = &replaces {
                    if kind == store::RoleKind::Task {
                        bail!("--replaces es solo para workers");
                    }
                    deploy::validate_docker_name("contenedor", old)?;
                }
                if let Some(suffix) = &image_suffix {
                    deploy::validate_image_suffix(suffix)?;
                }
                if health_cmd.is_some() && kind == store::RoleKind::Task {
                    bail!("--health-cmd es solo para workers");
                }
                let default_timeout = match kind {
                    store::RoleKind::Task => 600,
                    store::RoleKind::Worker => 30,
                };
                store.put_deploy_role(&store::DeployRole {
                    app_id: app.id.clone(),
                    name: role.clone(),
                    kind,
                    command,
                    volumes,
                    memory,
                    cpus,
                    health_cmd,
                    replaces,
                    timeout_secs: timeout.unwrap_or(default_timeout),
                    app_env: !no_app_env,
                    image_suffix,
                    created_at: chrono::Utc::now(),
                })?;
                println!(
                    "rol {} ({}) configurado para {}/{}; se aplica en el próximo deploy",
                    role,
                    kind.as_str(),
                    client,
                    slug
                );
                println!(
                    "env extra: {} (opcional, chmod 600)",
                    deploy::role_env_file(cfg, &app, &role).display()
                );
            }
            DeploySubcommand::RoleDelete {
                client,
                slug,
                role,
                yes,
            } => {
                require_yes(yes, "deploy role-delete")?;
                let app = find_app(store, &client, &slug)?;
                store.delete_deploy_role(&app.id, &role)?;
                let container = deploy::role_container(&app, &role);
                deploy::remove_owned_container(&container, &app.id)?;
                println!("rol {} eliminado de {}/{}", role, client, slug);
            }
            DeploySubcommand::Run {
                client,
                slug,
                image_ref,
                skip_tasks,
                registry_user,
                token_stdin,
            } => {
                let app = find_app(store, &client, &slug)?;
                let opts = deploy::Options {
                    actor: ci_deploy::actor_from_env().unwrap_or_else(local_actor),
                    registry: deploy::read_registry_auth(registry_user, token_stdin)?,
                    skip_tasks,
                };
                deploy::run(cfg, store, &app.id, &image_ref, &opts)?;
            }
            DeploySubcommand::Rollback {
                client,
                slug,
                skip_tasks,
                registry_user,
                token_stdin,
            } => {
                let app = find_app(store, &client, &slug)?;
                let opts = deploy::Options {
                    actor: local_actor(),
                    registry: deploy::read_registry_auth(registry_user, token_stdin)?,
                    skip_tasks,
                };
                deploy::rollback(cfg, store, &app.id, &opts)?;
            }
            DeploySubcommand::History {
                client,
                slug,
                limit,
            } => {
                let app = find_app(store, &client, &slug)?;
                match store.deploy_target(&app.id)? {
                    Some(t) => {
                        println!("image:   {}", t.image);
                        println!("port:    {}", t.port);
                        println!(
                            "health:  {} ({}s)",
                            t.health_path
                                .as_deref()
                                .unwrap_or("(running / HEALTHCHECK)"),
                            t.health_timeout_secs
                        );
                        if !t.networks.is_empty() {
                            println!("redes:   {}", t.networks.join(", "));
                        }
                        if !t.aliases.is_empty() {
                            println!("alias:   {}", t.aliases.join(", "));
                        }
                        if let Some(cpus) = &t.cpus {
                            println!("cpus:    {cpus}");
                        }
                        println!("serving: {}", app.upstream);
                        for role in store.list_deploy_roles(&app.id)? {
                            println!(
                                "rol:     {} [{}] {}{}{}",
                                role.name,
                                role.kind.as_str(),
                                role.command.join(" "),
                                role.image_suffix
                                    .as_deref()
                                    .map(|s| format!(" (imagen {}{s})", t.image))
                                    .unwrap_or_default(),
                                role.replaces
                                    .as_deref()
                                    .map(|r| format!(" (reemplaza {r})"))
                                    .unwrap_or_default()
                            );
                        }
                        println!();
                    }
                    None => println!("sin deploy configurado\n"),
                }
                deploy::print_history(store, &app.id, limit)?;
            }
            DeploySubcommand::KeyAdd {
                name,
                public_key,
                apps: _,
                ops: true,
            } => {
                let raw = if Path::new(&public_key).is_file() {
                    std::fs::read_to_string(&public_key)?
                } else {
                    public_key
                };
                let public_key = deploy::normalize_public_key(&raw)?;
                store.put_ops_key(&name, &public_key)?;
                deploy::sync_authorized_keys(cfg, store)?;
                println!(
                    "clave de operación {} autorizada en {}",
                    name,
                    cfg.deploy_authorized_keys.display()
                );
            }
            DeploySubcommand::KeyAdd {
                name,
                public_key,
                apps,
                ops: false,
            } => {
                let raw = if Path::new(&public_key).is_file() {
                    std::fs::read_to_string(&public_key)?
                } else {
                    public_key
                };
                let public_key = deploy::normalize_public_key(&raw)?;
                let mut app_ids = Vec::new();
                for reference in &apps {
                    let (client, slug) = reference
                        .split_once('/')
                        .ok_or_else(|| color_eyre::eyre::eyre!("usa cliente/app: {reference}"))?;
                    app_ids.push(find_app(store, client, slug)?.id);
                }
                store.put_deploy_key(&name, &public_key, &app_ids)?;
                deploy::sync_authorized_keys(cfg, store)?;
                println!(
                    "clave {} autorizada para {} en {}",
                    name,
                    apps.join(", "),
                    cfg.deploy_authorized_keys.display()
                );
            }
            DeploySubcommand::KeyList => {
                for key in store.list_deploy_keys()? {
                    let apps = if key.scope == "ops" {
                        "(ops)".to_string()
                    } else {
                        key.apps.join(",")
                    };
                    println!("{}\t{}\t{}", key.name, apps, key.public_key);
                }
            }
            DeploySubcommand::KeyDelete { name, yes } => {
                require_yes(yes, "deploy key-delete")?;
                store.delete_deploy_key(&name)?;
                deploy::sync_authorized_keys(cfg, store)?;
                println!("clave {} eliminada", name);
            }
            DeploySubcommand::OidcAdd {
                name,
                repo,
                repo_id,
                app,
                hook,
                git_ref,
                environment,
                workflow,
            } => {
                let repo = repo.trim().to_string();
                if repo.split('/').count() != 2 || repo.contains(char::is_whitespace) {
                    color_eyre::eyre::bail!("usa dueño/repo: {repo}");
                }
                if !git_ref.starts_with("refs/") {
                    color_eyre::eyre::bail!("--ref debe ser completo, p. ej. refs/heads/main");
                }
                if !workflow.contains(".github/workflows/") || !workflow.contains("@refs/") {
                    color_eyre::eyre::bail!(
                        "--workflow debe ser <dueño>/<repo>/.github/workflows/<archivo>@refs/..."
                    );
                }
                let target = match (app, hook) {
                    (Some(reference), None) => {
                        let (client, slug) = reference.split_once('/').ok_or_else(|| {
                            color_eyre::eyre::eyre!("usa cliente/app: {reference}")
                        })?;
                        store::OidcTarget::App {
                            app_id: find_app(store, client, slug)?.id,
                            label: reference.clone(),
                        }
                    }
                    (None, Some(path)) => {
                        let path = std::fs::canonicalize(&path)
                            .map_err(|e| color_eyre::eyre::eyre!("{}: {e}", path.display()))?;
                        store::OidcTarget::Hook(path)
                    }
                    _ => color_eyre::eyre::bail!("usa --app o --hook"),
                };
                let environment = Some(environment.trim().to_string()).filter(|e| !e.is_empty());
                store.put_oidc_grant(&store::OidcGrant {
                    name: name.clone(),
                    repository: repo.clone(),
                    repository_id: repo_id.to_string(),
                    git_ref,
                    environment,
                    workflow,
                    target,
                })?;
                println!("{repo} puede desplegar con el permiso {name}");
            }
            DeploySubcommand::OidcList => {
                for g in store.list_oidc_grants()? {
                    let target = match &g.target {
                        store::OidcTarget::App { label, .. } => label.clone(),
                        store::OidcTarget::Hook(path) => format!("script {}", path.display()),
                    };
                    println!(
                        "{}\t{}\t{} (id {})\t{}\t{}\t{}",
                        g.name,
                        target,
                        g.repository,
                        g.repository_id,
                        g.git_ref,
                        g.environment.as_deref().unwrap_or("(cualquier entorno)"),
                        g.workflow
                    );
                }
            }
            DeploySubcommand::OidcDelete { name, yes } => {
                require_yes(yes, "deploy oidc-delete")?;
                store.delete_oidc_grant(&name)?;
                println!("permiso {name} eliminado");
            }
        },
        Command::Wp(cmd) => match cmd.command {
            WpSubcommand::Provision {
                client,
                slug,
                domain,
                db_server,
                mode,
                bundle,
                archive,
                dump,
                reuse_existing_files,
                old_domain,
                sites_dir,
                network,
                image,
                cli_image,
                db_user_host,
                wp_db_host,
                no_apply_caddy,
                no_reload_caddy,
            } => {
                let apply_caddy = !no_apply_caddy;
                let summary = wp::provision(
                    cfg,
                    store,
                    wp::ProvisionOptions {
                        client,
                        slug,
                        domain,
                        db_server,
                        mode: wp::ProvisionMode::parse(&mode)?,
                        bundle,
                        archive,
                        dump,
                        reuse_existing_files,
                        old_domain,
                        sites_dir: sites_dir.unwrap_or_else(|| cfg.wp_sites_dir.clone()),
                        network: network.unwrap_or_else(|| cfg.wp_network.clone()),
                        image: image.unwrap_or_else(|| cfg.wp_image.clone()),
                        cli_image: cli_image.unwrap_or_else(|| cfg.wp_cli_image.clone()),
                        db_user_host,
                        wp_db_host,
                        apply_caddy,
                        reload_caddy: apply_caddy && !no_reload_caddy,
                    },
                )?;
                println!("WordPress provisionado: {}", summary.site_dir.display());
                println!("compose:   {}", summary.compose_file.display());
                println!("html:      {}", summary.html_dir.display());
                println!("container: {}", summary.container);
                println!("upstream:  {}", summary.upstream);
                println!("database:  {}", summary.database);
                println!("db user:   {}", summary.username);
                print_secret(&summary.password);
                if !apply_caddy {
                    println!("siguiente: hostingctl caddy apply --reload");
                }
            }
            WpSubcommand::Harden {
                client,
                slug,
                sites_dir,
                no_apply_caddy,
                no_reload_caddy,
            } => {
                let summary = wp::harden_site(
                    &sites_dir.unwrap_or_else(|| cfg.wp_sites_dir.clone()),
                    &client,
                    &slug,
                )?;
                println!("WordPress harden aplicado: {}/{}", client, slug);
                println!("site:        {}", summary.site_dir.display());
                println!("html:        {}", summary.html_dir.display());
                println!(
                    "wp-config:   {}",
                    if summary.wp_config_hardened {
                        "updated"
                    } else {
                        "sin cambios/no encontrado"
                    }
                );
                println!(
                    "permisos:    {}",
                    if summary.permissions_normalized {
                        "normalizados"
                    } else {
                        "sin cambios"
                    }
                );
                println!(
                    "ownership:   {}",
                    if summary.ownership_synced {
                        "sincronizado con www-data"
                    } else {
                        "no se pudo sincronizar (¿contenedor corriendo?)"
                    }
                );
                if !no_apply_caddy {
                    caddy::apply(
                        cfg,
                        &store.list_apps()?,
                        &store.list_domain_aliases()?,
                        !no_reload_caddy,
                    )?;
                    println!("caddy:       aplicado");
                }
            }
            WpSubcommand::Audit {
                client,
                slug,
                sites_dir,
            } => {
                let checks = wp::audit_site(
                    &sites_dir.unwrap_or_else(|| cfg.wp_sites_dir.clone()),
                    &client,
                    &slug,
                )?;
                for check in checks {
                    println!(
                        "{}\t{}\t{}",
                        check.status.as_str(),
                        check.name,
                        check.detail
                    );
                }
            }
            WpSubcommand::Scan {
                client,
                slug,
                sites_dir,
            } => {
                let findings = wp::scan_site(
                    &sites_dir.unwrap_or_else(|| cfg.wp_sites_dir.clone()),
                    &client,
                    &slug,
                )?;
                if findings.is_empty() {
                    println!("PASS\tscan\tsin indicadores básicos detectados");
                } else {
                    for finding in findings {
                        println!(
                            "{}\t{}\t{}",
                            finding.status.as_str(),
                            finding.path.display(),
                            finding.detail
                        );
                    }
                }
            }
            WpSubcommand::Domain {
                client,
                slug,
                domain,
                sites_dir,
                network,
                cli_image,
                dry_run,
            } => {
                let summary = wp::canonicalize_domain(wp::CanonicalizeDomainOptions {
                    client: client.clone(),
                    slug: slug.clone(),
                    domain,
                    sites_dir: sites_dir.unwrap_or_else(|| cfg.wp_sites_dir.clone()),
                    network: network.unwrap_or_else(|| cfg.wp_network.clone()),
                    cli_image: cli_image.unwrap_or_else(|| cfg.wp_cli_image.clone()),
                    dry_run,
                })?;
                println!(
                    "WordPress dominio canonicalizado: {}/{}{}",
                    client,
                    slug,
                    if dry_run { " (dry-run)" } else { "" }
                );
                println!("site:      {}", summary.site_dir.display());
                println!("canonical: {}", summary.canonical_url);
                for step in summary.steps {
                    println!("- {step}");
                }
            }
        },
    }

    Ok(())
}

fn print_status(cfg: &Config, store: &Store) -> Result<()> {
    println!("Nubit Hosting Panel status");
    println!("config:  {}", Config::default_path()?.display());
    println!("data:    {}", cfg.data_dir.display());
    println!("sqlite:  {}", cfg.db_path().display());
    println!("caddy:   {}", cfg.caddyfile_path.display());
    println!("managed: {}", cfg.caddy_managed_path.display());
    println!();
    println!("clients:    {}", store.list_clients()?.len());
    println!("apps:       {}", store.list_apps()?.len());
    println!("db servers: {}", store.list_db_servers()?.len());
    println!("db grants:  {}", store.list_database_grants()?.len());
    Ok(())
}

struct HealthCheck {
    name: String,
    ok: bool,
    detail: String,
}

impl HealthCheck {
    fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: true,
            detail: detail.into(),
        }
    }

    fn fail(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: false,
            detail: detail.into(),
        }
    }
}

fn app_health(cfg: &Config, store: &Store, app: &HostingApp) -> Result<Vec<HealthCheck>> {
    let mut checks = Vec::new();

    checks.push(match docker::app_container(&app.upstream) {
        Some(container) => docker_container_health(&container),
        None => HealthCheck::ok("container", "upstream externo/no Docker"),
    });
    checks.push(https_health(&app.domain));
    checks.push(caddy_route_health(&cfg.caddy_managed_path, &app.domain));

    let grants: Vec<_> = store
        .list_database_grants()?
        .into_iter()
        .filter(|grant| {
            grant.client_slug == app.client_slug
                && grant.app_slug.as_deref() == Some(app.slug.as_str())
        })
        .collect();
    if grants.is_empty() {
        checks.push(HealthCheck::fail("db grant", "sin DB asociada a la app"));
        checks.push(HealthCheck::fail("backup", "sin DB asociada a la app"));
    } else {
        for grant in grants {
            match store.db_server(&grant.server_name) {
                Ok(server) => {
                    checks.push(match db::check_connection(cfg, &server) {
                        Ok(()) => HealthCheck::ok(
                            format!("db {}", grant.db_name),
                            format!("{} conecta", server.name),
                        ),
                        Err(err) => HealthCheck::fail(
                            format!("db {}", grant.db_name),
                            format!("{}: {err}", server.name),
                        ),
                    });
                    checks.push(
                        match backup::latest_backup(
                            &cfg.backups_root(),
                            &server.name,
                            &grant.db_name,
                        )? {
                            Some(path) => HealthCheck::ok(
                                format!("backup {}", grant.db_name),
                                path.display().to_string(),
                            ),
                            None => HealthCheck::fail(
                                format!("backup {}", grant.db_name),
                                format!("sin backup en {}", cfg.backups_root().display()),
                            ),
                        },
                    );
                }
                Err(err) => checks.push(HealthCheck::fail(
                    format!("db {}", grant.db_name),
                    format!("server no encontrado: {err}"),
                )),
            }
        }
    }

    Ok(checks)
}

fn print_health_checks(checks: &[HealthCheck]) {
    for check in checks {
        let marker = if check.ok { "✓" } else { "✗" };
        println!("{} {} — {}", marker, check.name, check.detail);
    }
    let failed = checks.iter().filter(|check| !check.ok).count();
    println!("\n{} checks, {} failed", checks.len(), failed);
}

fn docker_container_health(container: &str) -> HealthCheck {
    match ProcessCommand::new("docker")
        .args(["inspect", "--format", "{{.State.Status}}", container])
        .output()
    {
        Ok(output) if output.status.success() => {
            let status = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if status == "running" {
                HealthCheck::ok("container", format!("{container} running"))
            } else {
                HealthCheck::fail("container", format!("{container} {status}"))
            }
        }
        Ok(output) => HealthCheck::fail(
            "container",
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ),
        Err(err) => HealthCheck::fail("container", err.to_string()),
    }
}

fn https_health(domain: &str) -> HealthCheck {
    let url = format!("https://{domain}");
    match ProcessCommand::new("curl")
        .args([
            "-L",
            "-sS",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "--max-time",
            "10",
            &url,
        ])
        .output()
    {
        Ok(output) if output.status.success() => {
            let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if code.starts_with('2') || code.starts_with('3') {
                HealthCheck::ok("https", format!("{url} -> {code}"))
            } else {
                HealthCheck::fail("https", format!("{url} -> {code}"))
            }
        }
        Ok(output) => HealthCheck::fail(
            "https",
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ),
        Err(err) => HealthCheck::fail("https", err.to_string()),
    }
}

fn caddy_route_health(path: &Path, domain: &str) -> HealthCheck {
    match std::fs::read_to_string(path) {
        Ok(raw) if raw.contains(domain) => HealthCheck::ok("caddy", path.display().to_string()),
        Ok(_) => HealthCheck::fail("caddy", format!("{} no contiene {domain}", path.display())),
        Err(err) => HealthCheck::fail("caddy", err.to_string()),
    }
}

fn parse_retention_days(value: &str) -> Result<u64> {
    let raw = value.trim();
    let days = raw.strip_suffix('d').unwrap_or(raw);
    let days = days
        .parse::<u64>()
        .map_err(|_| color_eyre::eyre::eyre!("retention inválida `{value}`; usa ej: 14d"))?;
    if days == 0 {
        bail!("retention debe ser mayor a 0 días");
    }
    Ok(days)
}

fn resolve_password(password: Option<String>, generate: bool) -> Result<String> {
    match (password, generate) {
        (Some(password), false) => Ok(password),
        (None, true) => Ok(Alphanumeric.sample_string(&mut rand::rng(), 32)),
        _ => Err(eyre!("debes pasar --password 'secret' o --generate")),
    }
}

fn generate_password() -> String {
    Alphanumeric.sample_string(&mut rand::rng(), 32)
}

fn print_secret(password: &str) {
    println!("password (mostrar una sola vez): {}", password);
}

fn run_env(cfg: &Config, store: &Store, command: EnvSubcommand) -> Result<()> {
    let open = |scope: &EnvScope| -> Result<(HostingApp, envfile::Target)> {
        let app = find_app(store, &scope.client, &scope.slug)?;
        let target = envfile::target(cfg, store, &app, scope.role.as_deref())?;
        Ok((app, target))
    };
    let finish = |app: &HostingApp,
                  target: &envfile::Target,
                  file: &envfile::EnvFile,
                  changes: &envfile::Diff,
                  apply: &EnvApply|
     -> Result<()> {
        envfile::report_saved(app, target, changes, file);
        if apply.apply && !changes.is_empty() {
            env_apply(cfg, store, app, apply.skip_tasks)?;
        }
        Ok(())
    };
    match command {
        EnvSubcommand::List { scope, reveal } => {
            let (_, target) = open(&scope)?;
            envfile::print_list(&target, reveal)?;
        }
        EnvSubcommand::Get { scope, key } => {
            let (_, target) = open(&scope)?;
            let file = envfile::load(&target.path)?;
            match file.get(&key) {
                Some(value) => println!("{value}"),
                None => bail!("{key} no está en {}", target.path.display()),
            }
        }
        EnvSubcommand::Set {
            scope,
            vars,
            generate,
            apply,
        } => {
            let (app, target) = open(&scope)?;
            let mut file = envfile::load(&target.path)?;
            for arg in &vars {
                let (key, value) = match generate {
                    Some(len) => {
                        if arg.contains('=') {
                            bail!("con --generate pasa solo nombres, no `CLAVE=valor`");
                        }
                        (arg.clone(), generated_secret(len)?)
                    }
                    None => envfile::parse_assignment(arg)?,
                };
                file.set(&key, &value)?;
            }
            let changes = envfile::save(&target.path, &file)?;
            finish(&app, &target, &file, &changes, &apply)?;
        }
        EnvSubcommand::Unset { scope, keys, apply } => {
            let (app, target) = open(&scope)?;
            let mut file = envfile::load(&target.path)?;
            for key in &keys {
                if !file.unset(key) {
                    eprintln!("aviso: {key} no estaba");
                }
            }
            let changes = envfile::save(&target.path, &file)?;
            finish(&app, &target, &file, &changes, &apply)?;
        }
        EnvSubcommand::Edit { scope, apply } => {
            let (app, target) = open(&scope)?;
            match envfile::edit_interactive(&target.path)? {
                Some((file, changes)) => finish(&app, &target, &file, &changes, &apply)?,
                None => println!("sin cambios"),
            }
        }
        EnvSubcommand::Import {
            scope,
            file: source,
            replace,
            apply,
        } => {
            let (app, target) = open(&scope)?;
            let text = if source.as_os_str() == "-" {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
                text
            } else {
                std::fs::read_to_string(&source)?
            };
            let incoming = envfile::EnvFile::parse(&text)?;
            let current = envfile::load(&target.path)?;
            let file = envfile::merge(&current, &incoming, replace)?;
            let changes = envfile::save(&target.path, &file)?;
            finish(&app, &target, &file, &changes, &apply)?;
        }
        EnvSubcommand::Status { client, slug } => {
            let app = find_app(store, &client, &slug)?;
            envfile::print_status(cfg, store, &app)?;
        }
        EnvSubcommand::Apply {
            client,
            slug,
            skip_tasks,
        } => {
            let app = find_app(store, &client, &slug)?;
            envfile::targets(cfg, store, &app)?;
            env_apply(cfg, store, &app, skip_tasks)?;
        }
        EnvSubcommand::History { scope } => {
            let (_, target) = open(&scope)?;
            let versions = envfile::history(&target.path)?;
            if versions.is_empty() {
                println!("sin versiones anteriores de {}", target.path.display());
            }
            let current = envfile::load(&target.path)?;
            if !versions.is_empty() {
                println!("versión               qué cambia si la restauras");
            }
            for (stamp, path) in versions {
                let old = envfile::load(&path)?;
                // Qué cambiaría al restaurarla, solo con nombres.
                println!("{stamp}  {}", envfile::diff(&current, &old).summary());
            }
        }
        EnvSubcommand::Restore {
            scope,
            version,
            apply,
        } => {
            let (app, target) = open(&scope)?;
            let (_, path) = envfile::history(&target.path)?
                .into_iter()
                .find(|(stamp, _)| *stamp == version)
                .ok_or_else(|| {
                    color_eyre::eyre::eyre!(
                        "no hay versión {version} (ver `hostingctl env history`)"
                    )
                })?;
            let file = envfile::load(&path)?;
            let changes = envfile::save(&target.path, &file)?;
            finish(&app, &target, &file, &changes, &apply)?;
        }
    }
    Ok(())
}

fn generated_secret(len: usize) -> Result<String> {
    if !(16..=256).contains(&len) {
        bail!("--generate: largo entre 16 y 256");
    }
    Ok(Alphanumeric.sample_string(&mut rand::rng(), len))
}

fn run_stack(store: &Store, command: StackSubcommand) -> Result<()> {
    match command {
        StackSubcommand::Add {
            name,
            dir,
            project,
            files,
            env_file,
        } => {
            let dir = std::fs::canonicalize(&dir).map_err(|e| eyre!("{}: {e}", dir.display()))?;
            let project = project.unwrap_or_else(|| stack::guess_project(&dir));
            let files = if files.is_empty() {
                stack::detect_compose_files(&project)
            } else {
                files
                    .iter()
                    .map(|f| std::fs::canonicalize(f).map_err(|e| eyre!("{}: {e}", f.display())))
                    .collect::<Result<Vec<_>>>()?
            };
            let added = store.add_stack(&name, &dir, &project, &files, env_file.as_deref())?;
            // Validar que compose entiende el proyecto; si no, no queda registrado.
            if let Err(e) = stack::model(&added) {
                store.delete_stack(&name)?;
                return Err(e.wrap_err("compose no pudo leer el proyecto; no se registró"));
            }
            let containers = stack::container_count(&project);
            println!(
                "stack {name}: proyecto {project}, {} ({containers} contenedores)",
                stack::compose_files_label(&added)?,
            );
            if containers == 0 {
                println!(
                    "aviso: ningún contenedor usa el proyecto '{project}'; si ya corre con otro nombre, usa --project"
                );
            }
        }
        StackSubcommand::List => {
            for s in store.list_stacks()? {
                println!("{}  proyecto {}  {}", s.name, s.project, s.dir.display());
            }
        }
        StackSubcommand::Delete { name, yes } => {
            require_yes(yes, "stack delete")?;
            store.delete_stack(&name)?;
            println!("stack {name} olvidado (archivos y contenedores intactos)");
        }
        StackSubcommand::Env { command } => run_stack_env(store, command)?,
        StackSubcommand::Secret { command } => match command {
            StackSecretSubcommand::List { name } => stack::print_secrets(&store.stack(&name)?)?,
            StackSecretSubcommand::Set {
                name,
                secret,
                generate,
            } => {
                let st = store.stack(&name)?;
                let model = stack::model(&st)?;
                let file = model.secret(&secret)?.file.clone();
                let value = match generate {
                    Some(len) => generated_secret(len)?,
                    None => envfile::parse_assignment(&secret)?.1,
                };
                if value.is_empty() {
                    bail!("valor vacío: no se escribió nada");
                }
                let existed = file.exists();
                stack::write_secret(&file, &value)?;
                // Solo nombres: nunca se compara ni se imprime el valor.
                let changes = envfile::Diff {
                    added: if existed {
                        vec![]
                    } else {
                        vec![secret.clone()]
                    },
                    changed: if existed {
                        vec![secret.clone()]
                    } else {
                        vec![]
                    },
                    removed: vec![],
                };
                let warnings: Vec<String> = stack::secret_permission_warning(&file)
                    .into_iter()
                    .collect();
                stack::report_saved(&st, &file.display().to_string(), &changes, &warnings);
            }
            StackSecretSubcommand::Get { name, secret } => {
                let st = store.stack(&name)?;
                let file = stack::model(&st)?.secret(&secret)?.file.clone();
                match stack::read_secret(&file)? {
                    Some(v) => println!("{v}"),
                    None => bail!("{} no existe", file.display()),
                }
            }
            StackSecretSubcommand::History { name, secret } => {
                let st = store.stack(&name)?;
                let file = stack::model(&st)?.secret(&secret)?.file.clone();
                let versions = envfile::history(&file)?;
                if versions.is_empty() {
                    println!("sin versiones anteriores de {}", file.display());
                }
                for (stamp, path) in versions {
                    println!("{stamp}  {}", path.display());
                }
            }
        },
        StackSubcommand::Check { name } => {
            if !stack::print_check(&store.stack(&name)?)? {
                std::process::exit(1);
            }
        }
        StackSubcommand::Status { name } => stack::print_status(&store.stack(&name)?)?,
        StackSubcommand::Compose { name, args } => {
            let code = stack::passthrough(&store.stack(&name)?, &args)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        StackSubcommand::Apply {
            name,
            services,
            all,
            dry_run,
            yes,
        } => {
            let st = store.stack(&name)?;
            for warning in stack::validate(&st)? {
                println!("aviso de compose: {warning}");
            }
            let services = if all || !services.is_empty() {
                services
            } else {
                let pending: Vec<String> = stack::status(&st)?
                    .into_iter()
                    .filter(|s| s.is_pending())
                    .map(|s| s.service)
                    .collect();
                if pending.is_empty() {
                    println!("nada pendiente: todos los servicios están al día");
                    return Ok(());
                }
                pending
            };
            if all {
                println!("plan (docker compose up -d de todo {}):", st.project);
            } else {
                println!("plan: recrear {}", services.join(", "));
            }
            for line in stack::plan(&st, &services, all)? {
                println!("  {line}");
            }
            for warning in stack::database_warnings(&st).unwrap_or_default() {
                println!("aviso: {warning}");
            }
            if dry_run {
                return Ok(());
            }
            if !yes
                && !envfile::ask_yes(
                    "¿Aplicar? Los servicios se reinician unos segundos [s/N] ",
                    false,
                )?
            {
                bail!("cancelado (usa --yes sin terminal)");
            }
            stack::apply(&st, &services, all)?;
            println!("✓ aplicado");
        }
    }
    Ok(())
}

fn run_stack_env(store: &Store, command: StackEnvSubcommand) -> Result<()> {
    let open = |name: &str| -> Result<(store::Stack, PathBuf, stack::DotEnv)> {
        let st = store.stack(name)?;
        let path = stack::env_path(&st);
        let env = stack::load_env(&path)?;
        Ok((st, path, env))
    };
    let finish = |st: &store::Stack,
                  path: &std::path::Path,
                  env: &stack::DotEnv,
                  changes: &envfile::Diff| {
        stack::report_saved(st, &path.display().to_string(), changes, &env.warnings());
        if let Ok(model) = stack::model(st) {
            let missing = model.missing(env);
            if !missing.is_empty() {
                println!(
                    "aviso: el yml usa sin default y no están: {}",
                    missing.join(", ")
                );
            }
        }
    };
    match command {
        StackEnvSubcommand::List { name, reveal } => {
            stack::print_env(&store.stack(&name)?, reveal)?
        }
        StackEnvSubcommand::Get { name, key } => {
            let (_, path, env) = open(&name)?;
            match env.get(&key) {
                Some(v) => println!("{v}"),
                None => bail!("{key} no está en {}", path.display()),
            }
        }
        StackEnvSubcommand::Set {
            name,
            vars,
            generate,
        } => {
            let (st, path, mut env) = open(&name)?;
            for arg in &vars {
                let (key, value) = match generate {
                    Some(len) => {
                        if arg.contains('=') {
                            bail!("con --generate pasa solo nombres, no `CLAVE=valor`");
                        }
                        (arg.clone(), generated_secret(len)?)
                    }
                    None => envfile::parse_assignment(arg)?,
                };
                env.set(&key, &value)?;
            }
            let changes = stack::save_env(&path, &env)?;
            finish(&st, &path, &env, &changes);
        }
        StackEnvSubcommand::Unset { name, keys } => {
            let (st, path, mut env) = open(&name)?;
            for key in &keys {
                if !env.unset(key) {
                    eprintln!("aviso: {key} no estaba");
                }
            }
            let changes = stack::save_env(&path, &env)?;
            finish(&st, &path, &env, &changes);
        }
        StackEnvSubcommand::Edit { name } => {
            let (st, path, previous) = open(&name)?;
            let header = "# CLAVE=valor. Formato de compose: 'literal', \"con escapes\", $VAR se interpola.\n";
            match envfile::edit_text(&path, header, 0o600, &|t| {
                stack::DotEnv::parse(t).map(|_| ())
            })? {
                Some(text) => {
                    let env = stack::DotEnv::parse(&text)?;
                    let changes = stack::diff_vars(&previous.vars(), &env.vars());
                    finish(&st, &path, &env, &changes);
                }
                None => println!("sin cambios"),
            }
        }
        StackEnvSubcommand::Import {
            name,
            file,
            replace,
        } => {
            let (st, path, mut env) = open(&name)?;
            let text = if file.as_os_str() == "-" {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
                text
            } else {
                std::fs::read_to_string(&file)?
            };
            let incoming = stack::DotEnv::parse(&text)?;
            if replace {
                env = incoming;
            } else {
                for (k, v) in incoming.vars() {
                    env.set(&k, &v)?;
                }
            }
            let changes = stack::save_env(&path, &env)?;
            finish(&st, &path, &env, &changes);
        }
        StackEnvSubcommand::History { name } => {
            let (_, path, current) = open(&name)?;
            let versions = envfile::history(&path)?;
            if versions.is_empty() {
                println!("sin versiones anteriores de {}", path.display());
            } else {
                println!("versión               qué cambia si la restauras");
            }
            for (stamp, version) in versions {
                let old = stack::load_env(&version)?;
                println!(
                    "{stamp}  {}",
                    stack::diff_vars(&current.vars(), &old.vars()).summary()
                );
            }
        }
        StackEnvSubcommand::Restore { name, version } => {
            let (st, path, _) = open(&name)?;
            let (_, file) = envfile::history(&path)?
                .into_iter()
                .find(|(stamp, _)| *stamp == version)
                .ok_or_else(|| {
                    eyre!("no hay versión {version} (ver `hostingctl stack env history`)")
                })?;
            let env = stack::load_env(&file)?;
            let changes = stack::save_env(&path, &env)?;
            finish(&st, &path, &env, &changes);
        }
    }
    Ok(())
}

fn env_apply(cfg: &Config, store: &Store, app: &HostingApp, skip_tasks: bool) -> Result<()> {
    let opts = deploy::Options {
        actor: format!("{} (env)", local_actor()),
        registry: None,
        skip_tasks,
    };
    deploy::redeploy(cfg, store, &app.id, &opts)
}

/// Quién actúa por una clave de operación (`ssh-ops:<clave>`); vacío en local.
static OPS_ACTOR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// La primera base registrada deja programado su respaldo: que nadie dependa de
/// acordarse.
fn ensure_backups_scheduled() {
    if schedule::job_status(&schedule::SERVICE_BACKUP).is_ok_and(|s| s.enabled) {
        return;
    }
    let installed = current_binary(None).and_then(|binary| {
        services::schedule_backups(
            &binary,
            std::path::Path::new(services::BACKUP_ROOT),
            services::BACKUP_SCHEDULE,
            services::KEEP_DAYS,
        )
    });
    match installed {
        Ok(()) => println!(
            "respaldo de cada noche activado en {}",
            services::BACKUP_ROOT
        ),
        Err(e) => eprintln!(
            "AVISO: no se pudo programar el respaldo ({e:#}); \
             usa hostingctl app service auto-backup enable"
        ),
    }
}

/// Lo que una clave `ops` puede pedir por SSH. Nada que imprima un secreto
/// (`env get`, `--reveal`, `stack secret get`), nada que abra una shell, un
/// editor o un archivo del servidor (`app exec/shell`, `edit`, `import`), y no
/// `app logs`: los logs de una app pueden traer tokens o datos de clientes.
fn ops_allows(command: &Command) -> bool {
    match command {
        Command::Status => true,
        Command::Doctor { command, .. } => matches!(
            command,
            None | Some(DoctorSubcommand::Auto {
                command: AutoDoctorSubcommand::Status
            })
        ),
        Command::App(cmd) => matches!(
            cmd.command,
            AppSubcommand::List | AppSubcommand::Health { .. } | AppSubcommand::AliasList { .. }
        ),
        Command::Deploy(cmd) => matches!(
            cmd.command,
            DeploySubcommand::History { .. } | DeploySubcommand::Rollback { .. }
        ),
        Command::Env(cmd) => match &cmd.command {
            EnvSubcommand::List { reveal, .. } => !reveal,
            EnvSubcommand::Set { .. }
            | EnvSubcommand::Unset { .. }
            | EnvSubcommand::Status { .. }
            | EnvSubcommand::Apply { .. }
            | EnvSubcommand::History { .. }
            | EnvSubcommand::Restore { .. } => true,
            EnvSubcommand::Get { .. }
            | EnvSubcommand::Edit { .. }
            | EnvSubcommand::Import { .. } => false,
        },
        Command::Stack(cmd) => match &cmd.command {
            StackSubcommand::List
            | StackSubcommand::Check { .. }
            | StackSubcommand::Status { .. }
            | StackSubcommand::Apply { .. } => true,
            StackSubcommand::Env { command } => match command {
                StackEnvSubcommand::List { reveal, .. } => !reveal,
                StackEnvSubcommand::Set { .. }
                | StackEnvSubcommand::Unset { .. }
                | StackEnvSubcommand::History { .. }
                | StackEnvSubcommand::Restore { .. } => true,
                StackEnvSubcommand::Get { .. }
                | StackEnvSubcommand::Edit { .. }
                | StackEnvSubcommand::Import { .. } => false,
            },
            StackSubcommand::Secret { command } => matches!(
                command,
                StackSecretSubcommand::List { .. }
                    | StackSecretSubcommand::Set { .. }
                    | StackSecretSubcommand::History { .. }
            ),
            // `compose` acepta cualquier argumento: `config` o `exec` mostrarían secretos.
            StackSubcommand::Add { .. }
            | StackSubcommand::Delete { .. }
            | StackSubcommand::Compose { .. } => false,
        },
        Command::Image(cmd) => matches!(
            cmd.command,
            ImageSubcommand::Prune { .. }
                | ImageSubcommand::AutoPrune {
                    command: AutoPruneSubcommand::Status
                }
        ),
        Command::AutoUpdate(cmd) => matches!(cmd.command, AutoUpdateSubcommand::Status),
        Command::Backup(cmd) => matches!(
            &cmd.command,
            BackupSubcommand::Snapshots
                | BackupSubcommand::Storage {
                    command: StorageSubcommand::Show
                }
                | BackupSubcommand::Auto {
                    command: AutoBackupSubcommand::Status
                }
        ),
        _ => false,
    }
}

/// Entrada de una clave `ops`: interpreta SSH_ORIGINAL_COMMAND con la misma CLI,
/// lo ejecuta solo si está en `ops_allows` y lo deja en el journal (sin valores).
fn serve_ops_ssh(cfg: &Config, store: &Store, key: &str) -> Result<()> {
    if store.key_scope(key)?.as_deref() != Some("ops") {
        bail!("la clave `{key}` no es una clave de operación");
    }
    let raw = std::env::var("SSH_ORIGINAL_COMMAND").map_err(|_| {
        eyre!("uso: ssh <servidor> \"status\" (o doctor, env list <cliente> <app>, ...)")
    })?;
    let cli = Cli::try_parse_from(std::iter::once("hostingctl").chain(raw.split_whitespace()))
        .map_err(|e| eyre!("{e}"))?;
    let allowed = ops_allows(&cli.command);
    events::emit(
        &events::Event::new(
            "ops",
            if allowed {
                events::Priority::Info
            } else {
                events::Priority::Warning
            },
            format!(
                "hostingctl ops {key} {}: {}",
                if allowed { "run" } else { "denied" },
                redact_command(&raw)
            ),
        )
        .field("KEY", key)
        .field("ALLOWED", allowed.to_string()),
    );
    if !allowed {
        bail!(
            "la clave de operación `{key}` no puede ejecutar `{}`; ver `hostingctl deploy key-add --help`",
            redact_command(&raw)
        );
    }
    let _ = OPS_ACTOR.set(format!("ssh-ops:{key}"));
    run_command(cfg, store, cli.command)
}

/// El comando sin valores: `env set c a CLAVE=valor` → `env set c a CLAVE=…`.
fn redact_command(raw: &str) -> String {
    raw.split_whitespace()
        .map(|word| match word.split_once('=') {
            Some((name, _)) => format!("{name}=…"),
            None => word.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn local_actor() -> String {
    if let Some(actor) = OPS_ACTOR.get() {
        return actor.clone();
    }
    std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .map(|user| format!("local:{user}"))
        .unwrap_or_else(|_| "local".to_string())
}

fn require_yes(yes: bool, action: &str) -> Result<()> {
    if !yes {
        bail!("{} requiere --yes", action);
    }
    Ok(())
}

fn find_client(store: &Store, slug: &str) -> Result<Client> {
    store
        .list_clients()?
        .into_iter()
        .find(|client| client.slug == slug)
        .ok_or_else(|| color_eyre::eyre::eyre!("cliente no encontrado: {}", slug))
}

fn find_app(store: &Store, client: &str, slug: &str) -> Result<HostingApp> {
    store
        .list_apps()?
        .into_iter()
        .find(|app| app.client_slug == client && app.slug == slug)
        .ok_or_else(|| color_eyre::eyre::eyre!("app no encontrada: {}/{}", client, slug))
}

fn container_for_app(app: &HostingApp) -> Result<String> {
    docker::app_container(&app.upstream).ok_or_else(|| {
        color_eyre::eyre::eyre!(
            "app {}/{} no apunta a contenedor local: {}",
            app.client_slug,
            app.slug,
            app.upstream
        )
    })
}

fn find_alias_by_domain(store: &Store, domain: &str) -> Result<DomainAlias> {
    store
        .list_domain_aliases()?
        .into_iter()
        .find(|alias| alias.domain == domain)
        .ok_or_else(|| color_eyre::eyre::eyre!("alias no encontrado: {}", domain))
}

fn find_ssh_user(store: &Store, username: &str) -> Result<SshUser> {
    store
        .list_ssh_users()?
        .into_iter()
        .find(|user| user.username == username)
        .ok_or_else(|| color_eyre::eyre::eyre!("usuario SSH no encontrado: {}", username))
}

fn find_database_grant(
    store: &Store,
    server: &str,
    database: &str,
    username: &str,
    host: &str,
) -> Result<DatabaseGrant> {
    store
        .list_database_grants()?
        .into_iter()
        .find(|grant| {
            grant.server_name == server
                && grant.db_name == database
                && grant.username == username
                && grant.host == host
        })
        .ok_or_else(|| {
            color_eyre::eyre::eyre!(
                "grant no encontrado: server={} db={} user={} host={}",
                server,
                database,
                username,
                host
            )
        })
}

fn read_stdin_line(what: &str) -> Result<String> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim().to_string();
    if line.is_empty() {
        bail!("{what} vacía en stdin");
    }
    Ok(line)
}

fn current_binary(binary: Option<String>) -> Result<String> {
    let binary = match binary {
        Some(binary) => binary,
        None => std::env::current_exe()?
            .canonicalize()?
            .display()
            .to_string(),
    };
    if binary.chars().any(char::is_whitespace) {
        bail!("la ruta del binario no puede tener espacios: {binary}");
    }
    Ok(binary)
}

fn print_offsite(off: &offsite::OffsiteConfig) {
    // Una referencia a OpenBao se muestra; un secreto guardado aquí, no.
    // Solo recibe si falta y si es referencia: el valor nunca llega a la salida.
    let stored_label = |empty: bool, reference: bool, missing: &'static str| -> &'static str {
        if empty {
            missing
        } else if reference {
            "en OpenBao (hostingctl secrets status)"
        } else {
            "guardada"
        }
    };
    println!("almacenamiento: {}", off.location());
    if off.kind == offsite::StorageKind::S3 {
        println!("región:         {}", off.region);
        println!(
            "access key:     {}",
            if off.access_key_id.is_empty() {
                "(falta)".to_string()
            } else if secrets::is_ref(&off.access_key_id) {
                format!("en OpenBao ({})", off.access_key_id.trim())
            } else {
                off.access_key_id.clone()
            }
        );
        println!(
            "secret key:     {}",
            stored_label(
                off.secret_access_key.is_empty(),
                secrets::is_ref(&off.secret_access_key),
                "(falta)"
            )
        );
        println!("path-style:     {}", off.path_style);
    }
    println!(
        "contraseña:     {}",
        stored_label(
            off.password.is_empty(),
            secrets::is_ref(&off.password),
            "(sin inicializar)"
        )
    );
    println!("carpetas:       {}", off.paths.join(", "));
    println!("excluir:        {}", off.excludes.join(", "));
    println!(
        "retención:      {} diarios, {} semanales, {} mensuales",
        off.keep_daily, off.keep_weekly, off.keep_monthly
    );
    println!(
        "tope de subida: {}",
        if off.upload_limit_mb == 0 {
            "sin tope".to_string()
        } else {
            format!("{} MB/s", off.upload_limit_mb)
        }
    );
    println!(
        "antes:          {}",
        if off.pre_command.trim().is_empty() {
            "-"
        } else {
            off.pre_command.as_str()
        }
    );
}

fn run_secrets(cfg: &Config, store: &Store, command: SecretsSubcommand) -> Result<()> {
    match command {
        SecretsSubcommand::Setup {
            addr,
            ca_cert,
            credentials_stdin,
            credentials_dir,
        } => {
            let mut bao = secrets::OpenBaoConfig::new(&addr, ca_cert);
            if let Some(dir) = credentials_dir {
                bao.role_id_file = dir.join("role-id");
                bao.secret_id_file = dir.join("secret-id");
            }
            if credentials_stdin {
                let mut stdin = std::io::stdin().lines();
                let mut next_line = |what: &str| -> Result<String> {
                    let line = stdin
                        .next()
                        .transpose()?
                        .map(|l| l.trim().to_string())
                        .unwrap_or_default();
                    if line.is_empty() {
                        bail!("{what} vacío en stdin");
                    }
                    Ok(line)
                };
                let role_id = next_line("role-id")?;
                let secret_id = next_line("secret-id")?;
                write_private(&bao.role_id_file, &role_id)?;
                write_private(&bao.secret_id_file, &secret_id)?;
            }
            let mut client = secrets::Client::new(&bao)?;
            let (policies, _) = client
                .whoami()
                .map_err(|e| eyre!("no se pudo entrar a OpenBao: {e}"))?;
            let mut next = cfg.clone();
            next.openbao = Some(bao.clone());
            next.save()?;
            println!(
                "✓ conectado a {} (políticas: {})",
                bao.addr,
                policies.join(", ")
            );
        }
        SecretsSubcommand::Status => {
            let Some(bao) = &cfg.openbao else {
                println!("este servidor no está conectado a OpenBao: hostingctl secrets setup");
                return Ok(());
            };
            println!("OpenBao:   {}", bao.addr);
            match secrets::Client::lenient(bao).whoami() {
                Ok((policies, ttl)) => println!(
                    "identidad: AppRole, políticas {} (token por {} min)",
                    policies.join(", "),
                    ttl / 60
                ),
                Err(e) => println!("identidad: ✗ {e}"),
            }
            let refs = config_refs(cfg);
            if refs.is_empty() {
                println!("la configuración no usa secretos de OpenBao todavía");
            }
            let mut resolver = secrets::Resolver::for_config(cfg)?;
            let mut failed = false;
            for (name, r) in refs {
                let state = match r.and_then(|r| resolver.resolve_ref(&r).map(|(_, o)| (r, o))) {
                    Ok((r, secrets::Origin::OpenBao)) => format!("✓ {}", r.to_value()),
                    Ok((r, secrets::Origin::LocalCopy { fetched_at })) => {
                        failed = true;
                        format!(
                            "! {} (copia local del {})",
                            r.to_value(),
                            fetched_at.format("%Y-%m-%d %H:%M UTC")
                        )
                    }
                    Err(e) => {
                        failed = true;
                        format!("✗ {e:#}")
                    }
                };
                println!("  {name:<28} {state}");
            }
            if failed {
                bail!("hay secretos que no se leyeron de OpenBao");
            }
        }
        SecretsSubcommand::MigrateBackup { path, token_stdin } => {
            secrets::validate_path(&path)?;
            let bao = cfg
                .openbao
                .clone()
                .ok_or_else(|| eyre!("primero conecta el servidor: hostingctl secrets setup"))?;
            let mut next = cfg.clone();
            let off = next
                .offsite
                .as_mut()
                .ok_or_else(|| eyre!("no hay respaldo configurado"))?;
            let fields: Vec<(&str, String)> = off
                .secret_fields()
                .into_iter()
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, v)| (k, v.clone()))
                .collect();
            if fields.is_empty() {
                bail!("el respaldo no tiene secretos que migrar");
            }
            if let Some((k, _)) = fields.iter().find(|(_, v)| secrets::is_ref(v)) {
                bail!("{k} ya está en OpenBao; nada que migrar");
            }
            if !token_stdin {
                bail!("falta --token-stdin: un token de un solo uso con escritura en {path}");
            }
            let token = read_stdin_line("token")?;
            let data: secrets::Secret = fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();

            let mut writer = secrets::Client::with_token(&bao, &token)?;
            writer
                .write(&path, &data, true)
                .map_err(|e| eyre!("no se escribió en {path}: {e}"))?;
            if let Err(e) = writer.revoke_self() {
                eprintln!("aviso: no se revocó el token de un solo uso: {e}");
            }

            // Lo que cuenta es que el servidor, con su propia identidad, lo lea igual.
            let mut resolver = secrets::Resolver::for_config(cfg)?;
            for (k, v) in &fields {
                let r = secrets::SecretRef::new(&path, k)?;
                let (read, origin) = resolver.resolve_ref(&r).wrap_err_with(|| {
                    format!("{path} quedó escrito pero este servidor no puede leerlo; la configuración no cambió")
                })?;
                if origin != secrets::Origin::OpenBao || &read != v {
                    bail!("{path}#{k} no coincide al leerlo de vuelta; la configuración no cambió");
                }
            }
            for (k, _) in &fields {
                let value = secrets::SecretRef::new(&path, k)?.to_value();
                match *k {
                    "access_key_id" => off.access_key_id = value,
                    "secret_access_key" => off.secret_access_key = value,
                    "password" => off.password = value,
                    _ => unreachable!(),
                }
            }
            next.save()?;
            println!(
                "✓ {} secretos del respaldo en OpenBao ({path}); la configuración guarda solo referencias",
                fields.len()
            );
            println!("  comprueba: hostingctl backup storage test");
        }
        SecretsSubcommand::MigrateEnv {
            app,
            stack,
            path,
            token_stdin,
            include,
            exclude,
            dry_run,
        } => {
            let docs = match (&app, &stack) {
                (Some(app), _) => {
                    let (client, slug) = app
                        .split_once('/')
                        .ok_or_else(|| eyre!("--app es cliente/app"))?;
                    let app = find_app(store, client, slug)?;
                    envfile::targets(cfg, store, &app)?
                        .into_iter()
                        .filter(|t| t.path.exists())
                        .map(|t| EnvDoc::load_app(t.path))
                        .collect::<Result<Vec<_>>>()?
                }
                (None, Some(name)) => {
                    vec![EnvDoc::load_stack(stack::env_path(&store.stack(name)?))?]
                }
                (None, None) => unreachable!("clap exige --app o --stack"),
            };
            migrate_env(cfg, docs, &path, token_stdin, &include, &exclude, dry_run)?;
        }
    }
    Ok(())
}

/// Un archivo de variables: el de una app (formato `docker --env-file`) o el
/// `.env` de un stack (formato compose).
enum EnvDoc {
    App(PathBuf, envfile::EnvFile),
    Stack(PathBuf, stack::DotEnv),
}

impl EnvDoc {
    fn load_app(path: PathBuf) -> Result<Self> {
        let file = envfile::load(&path)?;
        Ok(Self::App(path, file))
    }

    fn load_stack(path: PathBuf) -> Result<Self> {
        if !path.exists() {
            bail!("el stack no tiene .env: {}", path.display());
        }
        let env = stack::load_env(&path)?;
        Ok(Self::Stack(path, env))
    }

    fn path(&self) -> &Path {
        match self {
            Self::App(p, _) | Self::Stack(p, _) => p,
        }
    }

    fn vars(&self) -> Vec<(String, String)> {
        match self {
            Self::App(_, f) => f.vars(),
            Self::Stack(_, e) => e.vars(),
        }
    }

    fn set(&mut self, key: &str, value: &str) -> Result<()> {
        match self {
            Self::App(_, f) => f.set(key, value),
            Self::Stack(_, e) => e.set(key, value),
        }
    }

    fn save(&self) -> Result<()> {
        match self {
            Self::App(p, f) => envfile::save(p, f).map(|_| ()),
            Self::Stack(p, e) => stack::save_env(p, e).map(|_| ()),
        }
    }
}

/// Qué variables de estos archivos pasan a OpenBao: las que parecen secretos
/// (o se incluyen a mano), con valor y sin referencia. Una variable con valores
/// distintos en dos archivos no cabe en un solo campo: es un error.
fn env_vars_to_migrate(
    docs: &[EnvDoc],
    include: &[String],
    exclude: &[String],
) -> Result<secrets::Secret> {
    let mut chosen = secrets::Secret::new();
    let mut conflicts = std::collections::BTreeSet::new();
    let mut seen = std::collections::BTreeSet::new();
    for doc in docs {
        for (key, value) in doc.vars() {
            seen.insert(key.clone());
            let wanted = include.contains(&key) || envfile::is_secret(&key, &value);
            if !wanted || exclude.contains(&key) || value.is_empty() || secrets::is_ref(&value) {
                continue;
            }
            match chosen.get(&key) {
                Some(prev) if *prev != value => {
                    conflicts.insert(key);
                }
                _ => {
                    chosen.insert(key, value);
                }
            }
        }
    }
    let unknown: Vec<&String> = include
        .iter()
        .chain(exclude)
        .filter(|k| !seen.contains(*k))
        .collect();
    if !unknown.is_empty() {
        bail!(
            "no están en los archivos: {}",
            unknown
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !conflicts.is_empty() {
        bail!(
            "tienen valores distintos entre archivos (unifícalos o usa --exclude): {}",
            conflicts.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    Ok(chosen)
}

fn migrate_env(
    cfg: &Config,
    mut docs: Vec<EnvDoc>,
    path: &str,
    token_stdin: bool,
    include: &[String],
    exclude: &[String],
    dry_run: bool,
) -> Result<()> {
    secrets::validate_path(path)?;
    let data = env_vars_to_migrate(&docs, include, exclude)?;
    // Solo nombres para mostrar: nada que venga de los valores.
    let names: Vec<String> = data.keys().cloned().collect();
    let count = names.len();
    if count == 0 {
        bail!("no hay secretos que migrar (¿ya están en OpenBao?)");
    }
    println!("{count} variables a {path}: {}", names.join(", "));
    for doc in &docs {
        println!("  {}", doc.path().display());
    }
    if dry_run {
        return Ok(());
    }
    let bao = cfg
        .openbao
        .clone()
        .ok_or_else(|| eyre!("primero conecta el servidor: hostingctl secrets setup"))?;
    if !token_stdin {
        bail!("falta --token-stdin: un token de un solo uso con escritura en {path}");
    }
    let token = read_stdin_line("token")?;
    let mut writer = secrets::Client::with_token(&bao, &token)?;
    writer
        .write(path, &data, true)
        .map_err(|e| eyre!("no se escribió en {path}: {e}"))?;
    if let Err(e) = writer.revoke_self() {
        eprintln!("aviso: no se revocó el token de un solo uso: {e}");
    }

    // Lo que cuenta es que el servidor, con su propia identidad, lo lea igual.
    let mut resolver = secrets::Resolver::for_config(cfg)?;
    for (key, value) in &data {
        let r = secrets::SecretRef::new(path, key)?;
        let (read, origin) = resolver.resolve_ref(&r).wrap_err_with(|| {
            format!(
                "{path} quedó escrito pero este servidor no puede leerlo; los archivos no cambiaron"
            )
        })?;
        if origin != secrets::Origin::OpenBao || &read != value {
            bail!("{path}#{key} no coincide al leerlo de vuelta; los archivos no cambiaron");
        }
    }

    let mut purged = 0;
    for doc in &mut docs {
        let keys: Vec<String> = doc
            .vars()
            .into_iter()
            .filter(|(k, v)| data.get(k) == Some(v))
            .map(|(k, _)| k)
            .collect();
        if keys.is_empty() {
            continue;
        }
        for key in &keys {
            doc.set(key, &secrets::SecretRef::new(path, key)?.to_value())?;
        }
        doc.save()?;
        // El historial guardaba los valores: OpenBao es ahora la única copia.
        purged += envfile::purge_history(doc.path())?;
    }
    println!("✓ {count} variables en OpenBao ({path}); los archivos guardan solo referencias");
    if purged > 0 {
        println!("  {purged} versiones anteriores borradas del historial (tenían los valores)");
    }
    println!("  los contenedores no cambian; el próximo deploy lee los secretos de OpenBao");
    Ok(())
}

/// Cada valor de la configuración que es una referencia `openbao:`.
fn config_refs(cfg: &Config) -> Vec<(String, Result<secrets::SecretRef>)> {
    let mut out = Vec::new();
    if let Some(off) = &cfg.offsite {
        for (name, value) in off.secret_fields() {
            if let Some(r) = secrets::SecretRef::parse(value) {
                out.push((format!("respaldo.{name}"), r));
            }
        }
    }
    out
}

/// Archivo solo para root (0600) en una carpeta 0700.
fn write_private(path: &Path, value: &str) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    std::io::Write::write_all(&mut f, format!("{value}\n").as_bytes())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn run_backup(cfg: &Config, command: BackupSubcommand) -> Result<()> {
    offsite::init_logging();
    let configured = || {
        cfg.offsite
            .clone()
            .ok_or_else(|| eyre!("no hay almacenamiento configurado: hostingctl backup storage set (o la TUI, pestaña Backups, tecla o)"))
    };
    // Para operar: con los secretos de OpenBao en memoria. La configuración en
    // disco conserva las referencias.
    let resolved = |off: &offsite::OffsiteConfig| -> Result<offsite::OffsiteConfig> {
        let mut resolver = secrets::Resolver::for_config(cfg)?;
        let out = off.resolved(&mut resolver);
        for warning in &resolver.warnings {
            eprintln!("aviso: {warning}");
        }
        out
    };
    match command {
        BackupSubcommand::Storage { command } => match command {
            StorageSubcommand::Show => print_offsite(&configured()?),
            StorageSubcommand::Set {
                kind,
                endpoint,
                region,
                bucket,
                prefix,
                access_key_id,
                secret_stdin,
                path_style,
                local_path,
                paths,
                exclude,
                keep_daily,
                keep_weekly,
                keep_monthly,
                upload_limit,
                pre_command,
            } => {
                let mut next = cfg.clone();
                let off = next.offsite.get_or_insert_with(Default::default);
                if let Some(kind) = kind {
                    off.kind = offsite::StorageKind::parse(&kind)?;
                }
                if let Some(v) = endpoint {
                    off.endpoint = v;
                }
                if let Some(v) = region {
                    off.region = v;
                }
                if let Some(v) = bucket {
                    off.bucket = v;
                }
                if let Some(v) = prefix {
                    off.prefix = v;
                }
                if let Some(v) = access_key_id {
                    off.access_key_id = v;
                }
                if secret_stdin {
                    off.secret_access_key = read_stdin_line("secret key")?;
                }
                if let Some(v) = path_style {
                    off.path_style = v;
                }
                if let Some(v) = local_path {
                    off.local_path = v;
                }
                if let Some(v) = paths {
                    off.paths = offsite::split_list(&v);
                }
                if let Some(v) = exclude {
                    off.excludes = offsite::split_list(&v);
                }
                if let Some(v) = keep_daily {
                    off.keep_daily = v;
                }
                if let Some(v) = keep_weekly {
                    off.keep_weekly = v;
                }
                if let Some(v) = keep_monthly {
                    off.keep_monthly = v;
                }
                if let Some(v) = upload_limit {
                    off.upload_limit_mb = v;
                }
                if let Some(v) = pre_command {
                    off.pre_command = v.trim().to_string();
                }
                let off = off.clone();
                next.save()?;
                println!("✓ guardado en {}", Config::default_path()?.display());
                print_offsite(&off);
                for problem in off.backup_problems() {
                    println!("  pendiente: {problem}");
                }
            }
            StorageSubcommand::Test => {
                let off = resolved(&configured()?)?;
                println!("probando {} ...", off.location());
                match offsite::probe(&off)? {
                    offsite::Probe::Empty => {
                        println!(
                            "✓ conexión OK; todavía no hay repositorio: hostingctl backup init"
                        )
                    }
                    offsite::Probe::NeedsPassword => println!(
                        "✓ conexión OK; ya hay un repositorio y falta su contraseña: hostingctl backup init --password-stdin"
                    ),
                    offsite::Probe::Ready { snapshots } => {
                        println!("✓ conexión OK; repositorio listo con {snapshots} snapshots")
                    }
                }
            }
        },
        BackupSubcommand::Init { password_stdin } => {
            let mut next = cfg.clone();
            let off = next.offsite.as_mut().ok_or_else(|| {
                eyre!("primero configura el almacenamiento: hostingctl backup storage set")
            })?;
            if password_stdin {
                if secrets::is_ref(&off.password) {
                    bail!(
                        "la contraseña del repositorio está en OpenBao ({}); no se reemplaza",
                        off.password.trim()
                    );
                }
                let password = read_stdin_line("contraseña")?;
                offsite::verify_password(&resolved(off)?, &password)?;
                off.password = password;
                next.save()?;
                println!("✓ repositorio existente adoptado; contraseña guardada");
            } else {
                if !off.password.is_empty() {
                    bail!(
                        "este servidor ya tiene la contraseña de un repositorio; no se reemplaza"
                    );
                }
                let password = Alphanumeric.sample_string(&mut rand::rng(), 40);
                offsite::init(&resolved(off)?, &password)?;
                off.password = password.clone();
                let location = off.location();
                next.save()?;
                println!("✓ repositorio creado en {location}");
                println!();
                println!("  Contraseña del repositorio: {password}");
                println!();
                println!("  Guárdala también FUERA del servidor (gestor de contraseñas).");
                println!("  Sin ella no se puede restaurar nada si se pierde este servidor.");
            }
        }
        BackupSubcommand::Run { dry_run } => {
            let off = resolved(&configured()?)?;
            println!(
                "respaldando {} → {}{} ...",
                off.paths.join(", "),
                off.location(),
                if dry_run { " (dry-run)" } else { "" }
            );
            let result = offsite::run(&off, dry_run);
            if !dry_run {
                offsite::emit(&off, &result);
                if let Err(e) = offsite::LastRun::record(&cfg.data_dir, &result) {
                    eprintln!("aviso: no se guardó el estado del respaldo: {e:#}");
                }
            }
            let r = result?;
            println!(
                "✓ snapshot {}: {} archivos, {} leídos, {} subidos en {} s",
                r.snapshot,
                r.files,
                offsite::human_bytes(r.bytes),
                offsite::human_bytes(r.added),
                r.seconds
            );
            if r.forgotten > 0 {
                println!(
                    "  {} snapshots fuera de la retención olvidados (se liberan con prune)",
                    r.forgotten
                );
            }
        }
        BackupSubcommand::Prune => {
            let off = resolved(&configured()?)?;
            let stats = offsite::prune(&off)?;
            println!("✓ poda terminada ({stats})");
        }
        BackupSubcommand::Snapshots => {
            let off = resolved(&configured()?)?;
            let snaps = offsite::snapshots(&off)?;
            println!(
                "{:<10} {:<20} {:<20} {:>10}  carpetas",
                "id", "fecha", "host", "tamaño"
            );
            for s in &snaps {
                let size = s
                    .summary
                    .as_ref()
                    .map(|x| offsite::human_bytes(x.total_bytes_processed))
                    .unwrap_or_default();
                println!(
                    "{:<10} {:<20} {:<20} {:>10}  {}",
                    &s.id.to_string()[..8],
                    s.time.strftime("%Y-%m-%d %H:%M"),
                    s.hostname,
                    size,
                    s.paths
                );
            }
            println!("{} snapshots", snaps.len());
        }
        BackupSubcommand::Check { read_data } => {
            let off = resolved(&configured()?)?;
            offsite::check(&off, read_data.as_deref())?;
            println!("✓ repositorio sin errores");
        }
        BackupSubcommand::Restore {
            snapshot,
            to,
            dry_run,
        } => {
            let off = resolved(&configured()?)?;
            offsite::restore(&off, &snapshot, &to, dry_run)?;
            println!(
                "✓ {snapshot} {} en {}",
                if dry_run {
                    "se restauraría"
                } else {
                    "restaurado"
                },
                to.display()
            );
        }
        BackupSubcommand::Auto { command } => match command {
            AutoBackupSubcommand::Enable {
                schedule,
                prune_schedule,
                binary,
            } => {
                let off = configured()?;
                let problems = off.backup_problems();
                if !problems.is_empty() {
                    bail!("respaldo incompleto: {}", problems.join(", "));
                }
                let binary = current_binary(binary)?;
                schedule::install_job(
                    &schedule::OFFSITE_BACKUP,
                    &schedule,
                    &format!("{binary} backup run"),
                )?;
                schedule::install_job(
                    &schedule::OFFSITE_PRUNE,
                    &prune_schedule,
                    &format!("{binary} backup prune"),
                )?;
                println!(
                    "✓ respaldo automático: {}.timer ({schedule})",
                    schedule::OFFSITE_BACKUP.name
                );
                println!(
                    "✓ poda: {}.timer ({prune_schedule})",
                    schedule::OFFSITE_PRUNE.name
                );
                println!(
                    "  logs: journalctl -u {}.service",
                    schedule::OFFSITE_BACKUP.name
                );
            }
            AutoBackupSubcommand::Disable => {
                schedule::uninstall_job(&schedule::OFFSITE_BACKUP)?;
                schedule::uninstall_job(&schedule::OFFSITE_PRUNE)?;
                println!("✓ respaldo automático desactivado");
            }
            AutoBackupSubcommand::Status => {
                let health = offsite::LastRun::load(&cfg.data_dir).health(chrono::Utc::now());
                let mark = if matches!(health, offsite::Health::Stale { .. }) {
                    "✗"
                } else {
                    "✓"
                };
                println!("{mark} {}", health.describe());
                for job in [&schedule::OFFSITE_BACKUP, &schedule::OFFSITE_PRUNE] {
                    let s = schedule::job_status(job)?;
                    println!(
                        "{}: {} — último: {}{} — próximo: {}",
                        job.name,
                        if s.enabled { "activo" } else { "inactivo" },
                        s.last_run.unwrap_or_else(|| "nunca".to_string()),
                        s.last_result.map(|r| format!(" ({r})")).unwrap_or_default(),
                        s.next_run.unwrap_or_else(|| "-".to_string())
                    );
                }
            }
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn app_doc(text: &str) -> EnvDoc {
        EnvDoc::App(
            PathBuf::from("/x.env"),
            envfile::EnvFile::parse(text).unwrap(),
        )
    }

    #[test]
    fn migrate_env_picks_secrets_and_refuses_conflicts() {
        let docs = vec![
            app_doc(
                "APP_ENV=prod\nAPP_SECRET=a\nEMPTY_TOKEN=\nDONE_KEY=openbao:p/q#DONE_KEY\nSITE=x\n",
            ),
            app_doc("APP_SECRET=a\nDB_PASSWORD=b\n"),
        ];
        let chosen = env_vars_to_migrate(&docs, &["SITE".into()], &[]).unwrap();
        assert_eq!(
            chosen.keys().collect::<Vec<_>>(),
            vec!["APP_SECRET", "DB_PASSWORD", "SITE"]
        );
        let chosen = env_vars_to_migrate(&docs, &[], &["DB_PASSWORD".into()]).unwrap();
        assert_eq!(chosen.keys().collect::<Vec<_>>(), vec!["APP_SECRET"]);
        assert!(env_vars_to_migrate(&docs, &["NOPE".into()], &[]).is_err());

        let clash = vec![app_doc("APP_SECRET=a\n"), app_doc("APP_SECRET=b\n")];
        let err = env_vars_to_migrate(&clash, &[], &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("APP_SECRET") && !err.contains("=a"));
    }

    fn ops(line: &str) -> bool {
        let cli = Cli::try_parse_from(std::iter::once("hostingctl").chain(line.split_whitespace()))
            .unwrap_or_else(|e| panic!("{line}: {e}"));
        ops_allows(&cli.command)
    }

    #[test]
    fn stack_compose_passes_every_argument_through() {
        let cli = Cli::try_parse_from([
            "hostingctl",
            "stack",
            "compose",
            "dimexa",
            "--",
            "up",
            "-d",
            "--no-deps",
            "--pull",
            "never",
            "web",
        ])
        .unwrap();
        let Command::Stack(StackCommand {
            command: StackSubcommand::Compose { name, args },
        }) = cli.command
        else {
            panic!("no es stack compose");
        };
        assert_eq!(name, "dimexa");
        assert_eq!(args, ["up", "-d", "--no-deps", "--pull", "never", "web"]);
        // Sin `--` también: las opciones son de compose, no de hostingctl.
        let cli =
            Cli::try_parse_from(["hostingctl", "stack", "compose", "x", "pull", "-q"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Stack(StackCommand { command: StackSubcommand::Compose { ref args, .. } }) if args == &["pull", "-q"]
        ));
        assert!(Cli::try_parse_from(["hostingctl", "stack", "compose", "x"]).is_err());
    }

    #[test]
    fn ops_keys_operate_without_seeing_secrets() {
        for allowed in [
            "status",
            "doctor",
            "doctor --no-sites",
            "doctor auto status",
            "app list",
            "app health nubit vinka",
            "deploy history nubit vinka",
            "deploy rollback nubit vinka",
            "env list nubit vinka",
            "env status nubit vinka",
            "env set nubit vinka LOG_LEVEL=debug",
            "env set nubit vinka APP_SECRET --generate",
            "env unset nubit vinka OLD",
            "env apply nubit vinka",
            "env history nubit vinka",
            "stack status efact",
            "stack check efact",
            "stack apply efact --dry-run",
            "stack env list efact",
            "stack secret list efact",
            "image prune",
            "auto-update status",
        ] {
            assert!(ops(allowed), "debería permitir `{allowed}`");
        }
        for denied in [
            "env list nubit vinka --reveal",
            "env get nubit vinka APP_SECRET",
            "env edit nubit vinka",
            "env import nubit vinka /etc/shadow",
            "stack env list efact --reveal",
            "stack env get efact MYSQL_PASSWORD",
            "stack secret get efact db_pass",
            "stack compose efact config",
            "deploy oidc-list",
            "deploy oidc-add x --repo a/b --repo-id 1 --app nubit/web",
            "deploy oidc-delete x --yes",
            "stack compose efact -- exec database env",
            "app logs nubit vinka",
            "app shell nubit vinka",
            "doctor auto disable",
            "auto-update disable",
            "deploy key-list",
            "client admin nubit",
            "client tenant acme",
            "deploy key-add x --public-key k --ops",
            "db backup-list",
            "tui",
            "update",
            "export",
            "deploy-ssh --key x",
            "ops-ssh --key x",
        ] {
            assert!(!ops(denied), "debería negar `{denied}`");
        }
    }

    #[test]
    fn ops_commands_are_logged_without_values() {
        assert_eq!(
            redact_command("env set nubit vinka  API_KEY=abc LOG=1"),
            "env set nubit vinka API_KEY=… LOG=…"
        );
    }

    #[test]
    fn cli_defines_ssh_and_alias_subcommands() {
        Cli::command().debug_assert();

        let root = Cli::command();
        assert!(root.get_subcommands().any(|cmd| cmd.get_name() == "ssh"));

        let app = root
            .get_subcommands()
            .find(|cmd| cmd.get_name() == "app")
            .expect("app command exists");
        assert!(
            app.get_subcommands()
                .any(|cmd| cmd.get_name() == "alias-add")
        );

        assert!(root.get_subcommands().any(|cmd| cmd.get_name() == "wp"));
    }

    #[test]
    fn cli_parses_wp_fresh_provision() {
        let cli = Cli::parse_from([
            "hostingctl",
            "wp",
            "provision",
            "client",
            "web",
            "--domain",
            "example.com",
            "--db-server",
            "mariadb",
        ]);

        match cli.command {
            Command::Wp(cmd) => match cmd.command {
                WpSubcommand::Provision {
                    client,
                    slug,
                    domain,
                    db_server,
                    mode,
                    ..
                } => {
                    assert_eq!(client, "client");
                    assert_eq!(slug, "web");
                    assert_eq!(domain, "example.com");
                    assert_eq!(db_server, "mariadb");
                    assert_eq!(mode, "fresh");
                }
                _ => panic!("expected wp provision"),
            },
            _ => panic!("expected wp provision"),
        }
    }

    #[test]
    fn cli_parses_wp_existing_bundle_retry_flags() {
        let cli = Cli::parse_from([
            "hostingctl",
            "wp",
            "provision",
            "client",
            "web",
            "--domain",
            "example.com",
            "--db-server",
            "mariadb",
            "--mode",
            "existing",
            "--bundle",
            "backup.tar.gz",
            "--reuse-existing-files",
            "--old-domain",
            "old.example.com",
            "--no-apply-caddy",
        ]);

        match cli.command {
            Command::Wp(cmd) => match cmd.command {
                WpSubcommand::Provision {
                    mode,
                    bundle,
                    reuse_existing_files,
                    old_domain,
                    no_apply_caddy,
                    ..
                } => {
                    assert_eq!(mode, "existing");
                    assert_eq!(
                        bundle.as_deref(),
                        Some(std::path::Path::new("backup.tar.gz"))
                    );
                    assert!(reuse_existing_files);
                    assert_eq!(old_domain.as_deref(), Some("old.example.com"));
                    assert!(no_apply_caddy);
                }
                _ => panic!("expected wp provision"),
            },
            _ => panic!("expected wp provision"),
        }
    }

    #[test]
    fn cli_parses_wp_harden() {
        let cli = Cli::parse_from([
            "hostingctl",
            "wp",
            "harden",
            "client",
            "web",
            "--no-reload-caddy",
        ]);

        match cli.command {
            Command::Wp(cmd) => match cmd.command {
                WpSubcommand::Harden {
                    client,
                    slug,
                    no_reload_caddy,
                    ..
                } => {
                    assert_eq!(client, "client");
                    assert_eq!(slug, "web");
                    assert!(no_reload_caddy);
                }
                _ => panic!("expected wp harden"),
            },
            _ => panic!("expected wp harden"),
        }
    }

    #[test]
    fn cli_parses_wp_audit_and_scan() {
        let audit = Cli::parse_from(["hostingctl", "wp", "audit", "client", "web"]);
        match audit.command {
            Command::Wp(cmd) => match cmd.command {
                WpSubcommand::Audit { client, slug, .. } => {
                    assert_eq!(client, "client");
                    assert_eq!(slug, "web");
                }
                _ => panic!("expected wp audit"),
            },
            _ => panic!("expected wp audit"),
        }

        let scan = Cli::parse_from(["hostingctl", "wp", "scan", "client", "web"]);
        match scan.command {
            Command::Wp(cmd) => match cmd.command {
                WpSubcommand::Scan { client, slug, .. } => {
                    assert_eq!(client, "client");
                    assert_eq!(slug, "web");
                }
                _ => panic!("expected wp scan"),
            },
            _ => panic!("expected wp scan"),
        }
    }

    #[test]
    fn cli_parses_wp_canonicalize_domain() {
        let cli = Cli::parse_from([
            "hostingctl",
            "wp",
            "domain",
            "client",
            "web",
            "--domain",
            "www.example.com",
            "--dry-run",
        ]);

        match cli.command {
            Command::Wp(cmd) => match cmd.command {
                WpSubcommand::Domain {
                    client,
                    slug,
                    domain,
                    dry_run,
                    ..
                } => {
                    assert_eq!(client, "client");
                    assert_eq!(slug, "web");
                    assert_eq!(domain, "www.example.com");
                    assert!(dry_run);
                }
                _ => panic!("expected wp canonicalize-domain"),
            },
            _ => panic!("expected wp canonicalize-domain"),
        }
    }

    #[test]
    fn cli_accepts_an_image_suffix_that_starts_with_a_hyphen() {
        let cli = Cli::try_parse_from([
            "hostingctl",
            "deploy",
            "role-set",
            "acme",
            "shop",
            "cron",
            "--kind",
            "worker",
            "--image-suffix",
            "-cron",
            "--",
            "crond",
            "-f",
        ])
        .unwrap();
        let Command::Deploy(DeployCommand {
            command:
                DeploySubcommand::RoleSet {
                    image_suffix,
                    command,
                    ..
                },
        }) = cli.command
        else {
            panic!("esperaba deploy role-set");
        };
        assert_eq!(image_suffix.as_deref(), Some("-cron"));
        assert_eq!(command, ["crond", "-f"]);
    }

    #[test]
    fn cli_parses_auto_update() {
        assert!(Cli::try_parse_from(["hostingctl", "auto-update", "enable"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "hostingctl",
                "auto-update",
                "enable",
                "--schedule",
                "*-*-* 03:30:00"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["hostingctl", "update", "--unattended"]).is_ok());
        assert!(Cli::try_parse_from(["hostingctl", "update", "--unattended", "--force"]).is_err());
    }

    #[test]
    fn cli_parses_app_health() {
        let cli = Cli::parse_from(["hostingctl", "app", "health", "client", "web"]);

        match cli.command {
            Command::App(cmd) => match cmd.command {
                AppSubcommand::Health { client, slug } => {
                    assert_eq!(client, "client");
                    assert_eq!(slug, "web");
                }
                _ => panic!("expected app health"),
            },
            _ => panic!("expected app health"),
        }
    }

    #[test]
    fn cli_parses_backup_retention_and_restore_latest() {
        let backup = Cli::parse_from([
            "hostingctl",
            "db",
            "backup-all",
            "--retention",
            "14d",
            "--keep",
            "3",
        ]);
        match backup.command {
            Command::Db(cmd) => match cmd.command {
                DbSubcommand::BackupAll {
                    retention, keep, ..
                } => {
                    assert_eq!(retention.as_deref(), Some("14d"));
                    assert_eq!(keep, Some(3));
                }
                _ => panic!("expected db backup-all"),
            },
            _ => panic!("expected db backup-all"),
        }

        let restore = Cli::parse_from([
            "hostingctl",
            "db",
            "restore-latest",
            "mariadb",
            "app_db",
            "--dry-run",
        ]);
        match restore.command {
            Command::Db(cmd) => match cmd.command {
                DbSubcommand::RestoreLatest {
                    server,
                    database,
                    dry_run,
                    no_pre_backup,
                    ..
                } => {
                    assert_eq!(server, "mariadb");
                    assert_eq!(database, "app_db");
                    assert!(dry_run);
                    assert!(!no_pre_backup);
                }
                _ => panic!("expected db restore-latest"),
            },
            _ => panic!("expected db restore-latest"),
        }
    }

    #[test]
    fn parse_retention_days_accepts_days_suffix() {
        assert_eq!(parse_retention_days("14d").unwrap(), 14);
        assert_eq!(parse_retention_days("7").unwrap(), 7);
        assert!(parse_retention_days("0d").is_err());
        assert!(parse_retention_days("two-weeks").is_err());
    }
}
