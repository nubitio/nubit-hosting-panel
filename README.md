# Nubit Hosting Panel

`hostingctl` es el binario Rust autocontenido para operar clientes, sitios/apps, Caddy y bases de datos del hosting Nubit.

## Incluye

- CLI con `clap`.
- TUI básica con `ratatui`.
- Estado local en SQLite embebido.
- Slugs estrictos: `a-z`, `0-9`, `-`, `_`.
- Registro/listado de clientes.
- Registro/listado de sitios/apps/dominios por cliente.
- Export/import JSON de metadata del panel sin secretos.
- Caddy en archivo gestionado separado: `hostingctl.caddy`.
- `caddy bootstrap` para agregar `import hostingctl.caddy` al inicio del Caddyfile principal (los snippets deben definirse antes del sitio que los importa).
- `caddy apply` con backup y validación antes de reload. Guarda las últimas 20 copias `hostingctl.backup-<fecha>` (las copias con otro nombre no las toca) y no copia si la config no cambió.
- Dominios y upstreams se validan antes de llegar al Caddyfile: `[https://]host[:puerto][/ruta]` (tildes en punycode `xn--`) y `host:puerto` o `http(s)://host[:puerto]`. El host se guarda en minúsculas y un dominio no puede repetirse entre apps y alias.
- Cada sitio reintenta el upstream hasta 15 s (reinicios cortos no dan 502) y, si sigue caído, muestra una página "Estamos actualizando el sitio" (JSON si el cliente pide `application/json`), manteniendo el status 502/503/504.
- Cada sitio deja log de acceso en JSON en `/data/logs/access.log` (volumen de datos de Caddy), rotado a 100 MiB (comprimido al rotar) y guardado 90 días. Un sitio sin interés para investigar incidentes, como la telemetría de `ingest.nubit.io`, puede quedar fuera no importándolo. Caddy solo registra los sitios con `log`, así que los sitios escritos a mano en el Caddyfile deben llevar `import hostingctl_access_log`; un sitio sin él no deja rastro.
- DB servers sin secretos en SQLite.
- Credenciales DB por env var o `config.toml`; env var tiene prioridad.
- MariaDB/MySQL: crear databases, crear usuarios, grants, provision, reset password, backup y restore local.
- WordPress (`wp provision`) con límites: el contenedor tiene `mem_limit: 768m` y Apache prefork como máximo 20 procesos (`apache-mpm.conf` en la carpeta del sitio). Sin ellos, un escáner de vulnerabilidades levanta 150 procesos por sitio y deja al servidor sin memoria. Caddy corta antes de PHP las rutas que buscan esos escáneres (`/.env*`, `/env.*`, `/wp-config*`, respaldos `.bak`, `.bkp`, `.old`, `.orig`, `.swp`, `~`, dumps y comprimidos).
- `status` y `doctor` para diagnóstico del VPS.
- Variables de entorno y secretos de cada app (`env` y la TUI), con secretos ocultos, historial y aviso de cambios sin aplicar.
- Stacks de compose (`stack`): .env, placeholders del yml (faltantes, sin uso, quién usa qué), secretos de archivo y `apply` de solo lo pendiente.
- Deploys blue/green sin downtime desde CI (`deploy`), con historial, rollback y claves SSH limitadas por app.
- Agente de nubit-control (`agent`): recibe y aplica comandos de hosting con el contrato de nubit-agent.
- Respaldo de carpetas fuera del servidor (`backup` y la TUI, pestaña Backups) con rustic: cifrado, deduplicado y comprimido, en Wasabi u otro S3 (SeaweedFS, MinIO) o en un disco.
- Secretos de la configuración en OpenBao (`secrets`), con copia local para cuando OpenBao no responde.
- Auto-update con timer de systemd (`auto-update enable`), que no interrumpe deploys y vuelve a la versión anterior si la nueva no arranca.
- CI con `cargo fmt --check`, `cargo clippy` y `cargo test`.
- GitHub Actions release Linux-only con artefactos `.tar.gz`, checksums e `install.sh`.

## Uso local

```sh
cargo run -- init
cargo run -- client add porteroseguro --name "Portero Seguro"
cargo run -- app add porteroseguro web \
  --domain porteroseguro.nubit.site \
  --upstream tomcat_porteroseguro:8080
cargo run -- caddy render
cargo run -- tui
```

## Status/doctor

```sh
hostingctl status
hostingctl doctor
hostingctl app health porteroseguro web
```

`doctor` valida Docker, contenedores, Caddyfile/import, credenciales DB y conexión MariaDB.

También revisa cada dominio de las apps y sus alias (`--no-sites` lo salta, p. ej. sin red):

- **DNS**: que resuelva y solo a IPs de este servidor (`hostname -I`). Un registro que apunta a otro lado (DNS viejo, un AAAA olvidado o un proxy/CDN delante) sale como falla.
- **TLS**: pide el certificado a Caddy en `127.0.0.1:443` con el dominio como SNI (`openssl s_client`), así que prueba lo que sirve este servidor aunque el DNS esté mal. Falla si la cadena no es válida para el dominio o si vence en menos de 14 días (Caddy renueva a los 30: con menos, la renovación lleva semanas fallando). Los comodines (`*.efact.app`) se prueban con `hostingctl-check.efact.app`.

Termina con código 1 si algo falla, así sirve en un timer o en CI. La TUI no hace estas comprobaciones de red al abrir.

Doctor diario con aviso en SigNoz:

```sh
hostingctl doctor auto enable    # timer hostingctl-doctor, 06:00 todos los días
hostingctl doctor auto status
hostingctl doctor --report       # lo que corre el timer: publica el resultado en el journal
```

## Eventos en SigNoz

hostingctl escribe en el journal de systemd (`journalctl -t hostingctl`) un evento por deploy, rollback y redeploy, y uno por cada `doctor --report`. El colector OpenTelemetry de cada servidor ya manda el journal a SigNoz, así que no hacen falta credenciales ni red. Los campos van con prefijo `HOSTINGCTL_`:

| Campo | Valores |
|---|---|
| `HOSTINGCTL_EVENT` | `deploy`, `doctor` |
| `HOSTINGCTL_KIND` | `deploy`, `rollback`, `redeploy` |
| `HOSTINGCTL_APP` | `<cliente>/<app>` |
| `HOSTINGCTL_STATUS` | `succeeded`, `failed` (la versión anterior sigue sirviendo), `partial` (la web ya sirve la nueva pero falló un worker) |
| `HOSTINGCTL_IMAGE`, `HOSTINGCTL_ACTOR`, `HOSTINGCTL_DURATION_S`, `HOSTINGCTL_ERROR` | detalle del deploy |
| `HOSTINGCTL_CHECKS`, `HOSTINGCTL_FAILED` | resumen del doctor |

`PRIORITY` es 6 en un deploy exitoso o un doctor sin fallas, 4 en un deploy `failed` y 3 en uno `partial` o un doctor con fallas. En SigNoz el cuerpo del log es el JSON del journal: se filtra con `body CONTAINS '"HOSTINGCTL_STATUS":"partial"'`.

## Caddy

Por defecto:

```txt
Caddyfile principal: /data/compose/1/conf/Caddyfile
Archivo gestionado: /data/compose/1/conf/hostingctl.caddy
```

Una sola vez:

```sh
hostingctl caddy bootstrap
```

Esto agrega al inicio del Caddyfile principal:

```txt
import hostingctl.caddy
```

Aplicar config gestionada y recargar:

```sh
hostingctl caddy apply --reload
```

Los comandos de validación/reload son configurables en `config.toml`:

```toml
caddy_validate_command = "docker exec caddy caddy validate --config /etc/caddy/Caddyfile"
caddy_reload_command = "docker exec caddy caddy reload --config /etc/caddy/Caddyfile"
```

## MariaDB

Registrar metadata no secreta del servidor:

```sh
hostingctl db server-add mariadb --kind mariadb --host 127.0.0.1 --port 3306
```

Definir credencial admin/root por env var:

```sh
export HOSTINGCTL_DB_MARIADB_URL='mysql://root:ROOT_PASSWORD@127.0.0.1:3306'
```

O en `config.toml`:

```toml
[db_servers.mariadb]
url = "mysql://root:ROOT_PASSWORD@127.0.0.1:3306"
```

Env var tiene prioridad sobre `config.toml`.

Provisionar DB completa para app:

```sh
hostingctl db provision mariadb porteroseguro web --generate
```

Por defecto crea:

```txt
database: porteroseguro_web_prod
user:     porteroseguro_web_user
host:     %
```

Con overrides:

```sh
hostingctl db provision mariadb porteroseguro web \
  --env staging \
  --database custom_db \
  --username custom_user \
  --password 'secret' \
  --host '%'
```

El password no se guarda. Se muestra una sola vez.

Si la base o el usuario ya están registrados en ese server para otro cliente u otra app, `provision` (y `wp provision`) se niega en vez de reusarlos: `foo-bar`/`web` y `foo`/`bar-web` darían el mismo `foo_bar_web_prod`. Elige otro nombre con `--database`/`--username`.

Reset/rotación de password:

```sh
hostingctl db reset-password mariadb porteroseguro_web_user --host '%' --generate
```

Comandos bajos disponibles:

```sh
hostingctl db create-database mariadb porteroseguro porteroseguro_web_prod
hostingctl db create-user mariadb porteroseguro_web_user --generate --host '%'
hostingctl db grant mariadb porteroseguro porteroseguro_web_prod porteroseguro_web_user --host '%'
```

Backup/restore local usando `docker exec <server>` y `mariadb-dump`/`mariadb` dentro del contenedor:

```sh
hostingctl db backup mariadb porteroseguro_web_prod --out ./backups
hostingctl db backup-all --retention 14d --keep 3
hostingctl db backup-list --out ./backups --server mariadb --database porteroseguro_web_prod
hostingctl db restore mariadb porteroseguro_web_prod ./backups/mariadb/porteroseguro_web_prod/20260504-153000.sql.gz --dry-run
hostingctl db restore mariadb porteroseguro_web_prod ./backups/mariadb/porteroseguro_web_prod/20260504-153000.sql.gz --yes
hostingctl db restore-latest mariadb porteroseguro_web_prod --dry-run
hostingctl db restore-latest mariadb porteroseguro_web_prod --yes
```

`restore-latest --yes` crea un backup pre-restore automáticamente salvo que uses `--no-pre-backup`.

El backup genera `.sql.gz` en:

```txt
<backup_dir>/{server}/{database}/{timestamp}.sql.gz
```

`backup_dir` (en `config.toml`, por defecto `./backups`) cuelga de `data_dir` si es relativo, no del directorio desde el que se corre el comando. `--keep` y `--retention` nunca borran el backup más reciente de una base.

La credencial va en la URL con los caracteres especiales codificados (`@` → `%40`, `#` → `%23`, `/` → `%2F`, `%` → `%25`). La contraseña llega a `mariadb-dump` y `sqlcmd` por el entorno de `docker exec`, no en sus argumentos, así no aparece en `ps`.

## Deploys desde CI

`hostingctl deploy` corre cada app en un contenedor propio y la actualiza sin cortar el tráfico:

1. Descarga la imagen (con un token de un solo uso si el registro es privado).
2. Si la app tiene `--backup-db`, respalda sus bases.
3. Arranca la versión nueva al lado de la actual (`<cliente>_<app>_blue` / `_green`).
4. Espera a que `--health-path` responda 2xx, probando desde el contenedor de Caddy.
5. Le pasa al contenedor nuevo el alias estable `<cliente>_<app>_live` en la red de Caddy y, tras unos segundos, detiene el anterior.

Caddy apunta siempre a `<cliente>_<app>_live`, así un deploy no recarga Caddy: una recarga corta los handshakes TLS en curso en ese instante, en todos los sitios del servidor. Solo el primer deploy de una app (o el que la trae de otro upstream) cambia su upstream y recarga una vez. Mientras se apaga la versión anterior el alias resuelve a las dos; una conexión que la anterior rechaza pasa a la nueva, y Caddy reintenta 15 s. `app health`, `logs` y la TUI resuelven el alias al color que corre.

Si algo falla antes del paso 5, el contenedor nuevo se elimina, la versión anterior sigue sirviendo y el comando termina con error (el job de CI queda en rojo). Hay un lock por app (`flock` sobre `<data_dir>/locks/<app>.lock`): dos deploys simultáneos de la misma app no se pisan, y si un deploy muere el kernel suelta el lock solo.

### Configurar una app

```sh
hostingctl deploy setup vinka web \
  --image ghcr.io/nubitio/vinka \
  --port 8080 \
  --health-path /health \
  --memory 512m \
  --backup-db
```

- Variables de entorno: `/opt/hosting/env/<cliente>/<app>.env` (`chmod 600`), configurable con `deploy_env_dir`.
- Volúmenes: `--volume /opt/hosting/data/vinka:/app/var` (repetible).
- Límites: `--memory 1g` y `--cpus 2` (también en `role-set`, por rol). Sin ellos el contenedor no tiene tope.
- Sin `--health-path` se usa el `HEALTHCHECK` de la imagen; sin ninguno de los dos, solo se verifica que el contenedor siga corriendo 5 s.
- La app corre en la red `deploy_network` (por defecto `hosting`), la misma que Caddy.
- Durante el cambio corren dos webs a la vez con los mismos volúmenes. Un archivo que solo un proceso puede abrir rompe el arranque de la nueva (p. ej. Mercure de FrankenPHP guarda su historial en `/data/caddy/mercure.db`): no montes ese volumen en la web; el deploy falla sin cortar el tráfico si pasa.
- Si la app hoy la sirve otro contenedor (p. ej. un stack de Portainer), el primer deploy toma el tráfico y deja el anterior corriendo: detenlo tú cuando confirmes.

### Apps de varios contenedores

La base de datos, Redis o Mercure no los toca el deploy: siguen en su stack (compose) y los contenedores de la app se unen a su red con `--network` en `deploy setup` (repetible). La web entra además a la red de Caddy; los roles, solo a las redes de la app. Si los roles necesitan algo que vive en la red de Caddy (una base o un Mercure compartidos), pon esa red también en `--network`; la web no se une dos veces. Si el resto del stack llama a la web por su nombre de servicio (p. ej. `http://php/.well-known/mercure`), agrega `--network-alias php`: la web lo tiene en las redes del stack, no en la de Caddy.

Lo que usa la misma imagen que la web se declara como roles:

```sh
# Corre una vez con la imagen nueva antes de arrancar la web; si falla, no se despliega nada.
hostingctl deploy role-set nubit vinka migrate --kind task -- php bin/setup
# Proceso permanente: tras el cambio de tráfico se detiene el anterior y arranca el nuevo.
hostingctl deploy role-set nubit vinka worker --kind worker --memory 256m \
  --replaces vinka-worker-1 -- php bin/console messenger:consume async --time-limit=3600
hostingctl deploy role-set nubit vinka backup --kind worker --volume vinka_backups:/backups \
  --health-cmd 'test -f /backups/.last-success' -- vinka-backup-loop
```

- Orden de un deploy: tareas (por nombre) → web nueva y health check → Caddy → web anterior detenida → workers.
- El primer elemento del comando reemplaza el entrypoint de la imagen. Los contenedores se llaman `<cliente>_<app>_<rol>`.
- Variables: las de `<app>.env` más `<app>.<rol>.env` solo para ese rol. Lo que la web no debe ver (p. ej. la contraseña del dueño de la base) va solo en el archivo del rol. Con `--no-app-env` el rol recibe solo su archivo: útil para que una tarea o un respaldo no vean los secretos de la web.
- Cada worker se detiene antes de arrancar el nuevo, así un scheduler nunca corre dos veces. `--replaces` detiene, sin borrarlo, el contenedor ajeno que hacía ese trabajo (p. ej. el de Portainer) en el primer deploy.
- `--timeout`: tiempo máximo de una tarea (600 s por defecto) o de apagado ordenado de un worker (30 s).
- `--image-suffix -cron`: el rol usa la imagen hermana `<imagen>-cron` con el mismo tag que la web (p. ej. un cron liviano que el CI publica junto a la app). Las dos se descargan antes de empezar; la app debe desplegar por tag, no por digest. Las imágenes hermanas antiguas se limpian junto con las de la web.
- Si un worker no arranca, la web nueva ya sirve: el deploy queda `failed` con ese detalle y el worker queda detenido para revisar sus logs.
- Un rollback corre las tareas con la imagen anterior: las migraciones deben tolerarlo (solo agregar columnas y tablas, no borrarlas en el mismo release). Si no lo toleran, usa `--skip-tasks` en `deploy run`, `deploy rollback` o en el `deploy`/`rollback` por SSH: la versión anterior arranca sin correr ninguna tarea, y el historial marca ese deploy con `(sin tareas)`.
- `hostingctl deploy role-delete <cliente> <app> <rol> --yes` quita el rol y su contenedor. `deploy history` muestra redes y roles.

### Apps en una ruta de otro sitio

Si la app vive en una ruta de un sitio que se mantiene a mano en el Caddyfile (p. ej. `nubit.io/vinka`), regístrala con esa ruta como dominio:

```sh
hostingctl app add nubit vinka-landing --domain nubit.io/vinka --upstream vinka-landing:80
```

hostingctl no genera un bloque de sitio para ella, sino un snippet con su proxy (con los reintentos de 15 s), y el Caddyfile lo usa donde corresponde:

```caddy
@vinka path /vinka /vinka/*
handle @vinka {
  import hostingctl_upstream_nubit_vinka-landing
}
```

Cabeceras, orden de rutas y el resto del sitio siguen en el Caddyfile; los deploys solo cambian el upstream del snippet. La página de actualización (`hostingctl_resilience`) es por sitio: agrégala con `import hostingctl_resilience` en el bloque del dominio si la quieres ahí. El log de acceso (`hostingctl_access_log`) también: el bloque del dominio debe importarlo.

### Deploys por OIDC, sin llaves en GitHub

Cada job de GitHub Actions puede pedirle a GitHub un token OIDC firmado que dice de qué repo, rama, entorno y workflow viene. El workflow compartido se lo entrega a nubit-control (`https://deploy.nubit.io/api/ci/deploys`, ADR-019 de Control) junto con el servidor y la app. Control lo encola como comando `app.deploy` para el agente de ese servidor (`hostingctl agent`, que solo hace conexiones salientes). El agente **vuelve a verificar el token** y despliega solo lo que ese repo tiene permitido aquí: Control no puede inventar un deploy. En GitHub no se guarda ninguna llave, y el servidor no necesita dominio, puerto 22 abierto ni configuración en GitHub; si cambia su IP, no hay nada que editar.

```sh
# Una vez por repo: qué app puede desplegar. El id: gh api repos/nubitio/vinka --jq .id
hostingctl deploy oidc-add vinka --repo nubitio/vinka --repo-id 123456 --app nubit/vinka
hostingctl deploy oidc-list
```

El servidor necesita el agente con el perfil de contenedores (`hostingctl agent install`), que anuncia `app.deploy`. El audience esperado es `https://deploy.nubit.io`; otro, con `[deploy_oidc] audience = "..."` en config.toml.

Un token pasa si:

- La firma es de GitHub (llaves de `token.actions.githubusercontent.com`, solo RS256), el audience es el esperado, no caducó, tiene menos de 10 minutos y no se usó antes en este servidor (cada `jti` vale una vez).
- Viene de un runner de GitHub (no autoalojado) y no de un `pull_request` ni de un `pull_request_target`.
- Hay un permiso con el mismo repo **y** el mismo id de repo (un repo borrado y vuelto a crear con el mismo nombre no lo hereda), la rama (`--ref`, por defecto `refs/heads/main`), el entorno de GitHub (`--environment`, por defecto `production`; ahí aplican sus reglas de protección) y el workflow (`--workflow`, por defecto el compartido `nubitio/.github/.github/workflows/reusable-deploy-hostingctl-oidc.yml@refs/heads/main`).

Aceptado el token, el agente corre `hostingctl deploy run` en un proceso aparte con la imagen pedida (sigue valiendo solo el repositorio de imágenes de `deploy setup`) y el token del registro por stdin, y sigue atendiendo. Al terminar reporta a Control el código de salida y el final del log (64 KiB), que el workflow muestra. Un deploy que pasa de 30 minutos se mata. Mientras haya deploys en curso, el agente no se reinicia por auto-update. El historial guarda `oidc:<repo>@<commit> run <id>/<intento> by <usuario>`, y el journal del agente (`journalctl -u hostingctl-agent`) cada pedido aceptado o rechazado.

Para lo que no es una app de hostingctl (p. ej. un stack que despliega su propio script), `--hook <script>` en vez de `--app`: el workflow pide `hook: <nombre del permiso>` y el script recibe `deploy <commit> <usuario>` (los dos salen del token firmado) y el token del registro por stdin.

### Autorizar a GitHub Actions

```sh
ssh-keygen -t ed25519 -N '' -C gha-vinka -f gha-vinka
hostingctl deploy key-add gha-vinka --public-key gha-vinka.pub --app vinka/web
```

La clave queda en `deploy_authorized_keys` (por defecto `/root/.ssh/authorized_keys`) con `restrict` y un comando forzado: solo puede pedir `deploy`, `rollback` o `history` (los dos primeros aceptan `--skip-tasks`), solo para las apps indicadas y solo con imágenes del repositorio configurado. Recomendado en `sshd_config`: `PermitRootLogin forced-commands-only`.

### Clave de operación para agentes

Para que un agente (p. ej. Claude) opere el servidor sin root ni ver secretos:

```sh
ssh-keygen -t ed25519 -f ~/.ssh/hostingctl_ops -C hostingctl-ops    # en la máquina del agente
hostingctl deploy key-add claude --ops --public-key ~/hostingctl_ops.pub
ssh -i ~/.ssh/hostingctl_ops root@servidor "doctor --no-sites"
ssh -i ~/.ssh/hostingctl_ops root@servidor "env status nubit vinka"
```

Va a la misma sección de `authorized_keys`, con `restrict` y el comando forzado `hostingctl ops-ssh`, que interpreta el comando pedido con la CLI normal y solo ejecuta estos:

- `status`, `doctor` (y `doctor auto status`), `app list|health|alias-list`, `deploy history|rollback`.
- `env list|status|set|unset|apply|history|restore` y `stack list|check|status|apply`, `stack env list|set|unset|history|restore`, `stack secret list|set|history`: escriben valores pero no los muestran.
- `image prune`, `auto-update status`, `image auto-prune status`.

Nunca: `env get`, `--reveal`, `stack env get`, `stack secret get`, `edit`, `import` (leería un archivo del servidor), `app exec|shell|logs` (los logs pueden traer tokens o datos de clientes), ni nada que cree o borre clientes, apps, bases o claves. Cada intento queda en el journal (`journalctl -t hostingctl`, `HOSTINGCTL_EVENT=ops`, sin los valores de `CLAVE=valor`) y llega a SigNoz; el historial de deploys lo marca como `ssh-ops:<clave>`. Sin pty, lo que pide confirmación (`stack apply`) necesita `--yes` o `--dry-run`.


Guarda la clave privada como secret `DEPLOY_SSH_KEY` del repo (u org) y la línea de `ssh-keyscan -t ed25519 <host>` como `VPS_KNOWN_HOST`.

### Workflow

```yaml
name: deploy
on:
  push:
    branches: [main]
concurrency: deploy-${{ github.repository }}
permissions:
  contents: read
  packages: write
jobs:
  deploy:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<sha fijado>
      - name: Build y push
        run: |
          echo "${{ secrets.GITHUB_TOKEN }}" | docker login ghcr.io -u "${{ github.actor }}" --password-stdin
          IMAGE=ghcr.io/${{ github.repository }}:${{ github.sha }}
          docker build -t "$IMAGE" .
          docker push "$IMAGE"
          echo "REF=$(docker inspect --format='{{index .RepoDigests 0}}' "$IMAGE")" >> "$GITHUB_ENV"
      - name: Deploy
        run: |
          mkdir -p ~/.ssh
          install -m 600 /dev/stdin ~/.ssh/id_ed25519 <<< "${{ secrets.DEPLOY_SSH_KEY }}"
          echo "${{ secrets.VPS_KNOWN_HOST }}" >> ~/.ssh/known_hosts
          echo "${{ secrets.GITHUB_TOKEN }}" | ssh root@${{ secrets.VPS_HOST }} \
            "deploy vinka web $REF --registry-user ${{ github.actor }} --token-stdin"
```

El `GITHUB_TOKEN` del job sirve para descargar la imagen privada del mismo repo y vence al terminar el job; hostingctl lo usa solo para ese pull, en una config de Docker temporal, y no lo guarda. Funciona igual con repos de otras cuentas u organizaciones, cada una con su propia clave de deploy.

### Operar

```sh
hostingctl deploy history vinka web           # config, contenedor activo y últimos deploys
hostingctl deploy rollback vinka web          # vuelve a la imagen exitosa anterior
hostingctl deploy rollback vinka web --skip-tasks   # igual, sin correr las migraciones de la versión anterior
hostingctl deploy run vinka web ghcr.io/nubitio/vinka:<tag>
hostingctl deploy key-list
hostingctl deploy key-delete gha-vinka --yes
```

Tras cada deploy exitoso se borran las imágenes que la app desplegó antes, salvo las de los últimos 3 deploys exitosos de **cualquier** app (`deploy_keep_images` en la config; dev y prod pueden compartir repositorio) y cualquiera que use un contenedor del servidor. Las que no llegaron por un deploy las limpia `hostingctl image prune` (abajo).

Si falla un worker después de que la web ya cambió de versión, el deploy queda como `partial`: la web sirve la imagen nueva, así que `redeploy` (`env apply`) la repite y `deploy rollback` vuelve al último deploy completo anterior.

El rollback usa la copia local de la imagen si el registro pide credenciales; con un digest no necesita el registro. Ojo: un rollback restaura el código, no los datos. Si la versión nueva migró la base, usa el backup de `--backup-db` o escribe migraciones compatibles con la versión anterior.

### Variables de entorno y secretos

Reemplaza el editor de variables de Portainer. Cada app desplegada tiene su archivo (`/opt/hosting/env/<cliente>/<app>.env`) y uno por rol (`<app>.<rol>.env`). Docker los lee solo al crear un contenedor, así que un cambio guardado no llega a la app hasta el siguiente deploy: `env apply` (o `--apply`) redespliega la imagen actual en blue/green, sin cortar el tráfico.

```sh
hostingctl env list nubit efact                    # secretos ocultos; --reveal para verlos
hostingctl env set nubit efact APP_ENV=prod MAILER_DSN   # MAILER_DSN sin '=': pide el valor oculto (o lo lee de stdin)
hostingctl env set nubit efact APP_SECRET --generate     # secreto aleatorio que no se muestra
hostingctl env set nubit efact --role migrate DB_OWNER_PASSWORD
hostingctl env unset nubit efact OLD_FLAG
hostingctl env edit nubit efact                    # $VISUAL/$EDITOR (o nano/vi), valida antes de guardar
hostingctl env import nubit efact stack.env        # agrega/actualiza; --replace deja el archivo igual al importado
hostingctl env status nubit efact                  # qué contenedor tiene cambios sin aplicar
hostingctl env apply nubit efact                   # redeploy de la imagen actual; --skip-tasks sin migraciones
hostingctl env history nubit efact                 # versiones anteriores (se guardan 20)
hostingctl env restore nubit efact 20261213T144051.198Z
hostingctl env get nubit efact APP_SECRET          # imprime el valor
```

En la TUI: pestaña Apps → `v`. Muestra el archivo de la app y el de cada rol (`←→`/`Tab`), con `a` agregar, `e` editar, `g` generar secreto, `d` quitar, `v` ver valores, `E` abrir en `$EDITOR` y `A` aplicar. Abajo dice, por contenedor, si está al día o qué variables le faltan.

- Formato de `docker --env-file`, no de compose: `CLAVE=valor` tal cual, sin comillas ni escapes, una por línea. Un valor entre comillas llega con las comillas (se avisa). No hay valores de varias líneas.
- Se conservan comentarios y orden. Cada guardado es atómico, con permisos `0600`, y deja la versión anterior en `.history/`.
- Se ocultan los nombres que parecen secretos (`SECRET`, `PASS`, `TOKEN`, `KEY`, `DSN`, `AUTH`…) y, en una URL, solo la contraseña (`mysql://efact:••••@db/efact`).
- "Sin aplicar" compara el entorno del contenedor con el de la imagen más los archivos; las tareas (`--kind task`) no tienen contenedor y toman las variables en cada deploy.
- Para un agente (p. ej. Claude por SSH): `list`, `status`, `set --generate`, `unset`, `history` y `apply` nunca imprimen un secreto, y los resúmenes solo dan nombres. `get`, `--reveal` y `edit` sí los muestran. Los secretos que vienen de fuera los escribe una persona con `env set … CLAVE` (prompt oculto). Esto es una convención: quien tenga root por SSH puede leer el archivo.

### Stacks de compose

Lo que no despliega `hostingctl deploy` (base de datos, Redis, Mercure, otel: p. ej. `/opt/stacks/efact`) sigue en su proyecto de compose. hostingctl gestiona su `.env` y sus secretos de archivo, **nunca escribe el yml**: lo lee con `docker compose config`, así anclas, `extends` e `include` se resuelven igual que en compose.

```sh
hostingctl stack add efact /opt/stacks/efact      # proyecto: el que ya usan sus contenedores (o --project)
hostingctl stack check efact                      # qué servicio usa cada variable, cuáles faltan, cuáles sobran
hostingctl stack env list efact                   # secretos ocultos; --reveal para verlos
hostingctl stack env set efact MYSQL_PASSWORD     # sin '=': valor oculto; --generate para uno aleatorio
hostingctl stack env edit efact                   # $EDITOR, valida antes de guardar
hostingctl stack secret list efact                # secretos de archivo y quién los monta (sin valores)
hostingctl stack secret set efact db_pass --generate
hostingctl stack status efact                     # qué servicio tiene cambios sin aplicar
hostingctl stack apply efact                      # plan (dry-run), confirma y recrea solo esos servicios
hostingctl stack apply efact --all                # `up -d` de todo el proyecto: compose decide
hostingctl stack compose efact -- pull -q web      # cualquier `docker compose`, con los secretos de OpenBao resueltos
```

- Archivos de compose: `stack add` toma los que usaron sus contenedores (label `com.docker.compose.project.config_files`,
  p. ej. `compose.yml` + `limits.yml`) si existen todos; si no, `compose.yml`/`docker-compose.yml` de la carpeta. Para
  elegirlos, `--file` repetible, en el orden de `-f`. Un stack registrado con un solo archivo cuando corre con dos se ve
  "sin aplicar" y un `apply` perdería lo del segundo (límites de memoria): bórralo con `stack delete` y vuelve a agregarlo.
- Un script propio (un deploy por SSH) que llama a `docker compose` directo no resuelve las referencias `openbao:` del
  `.env`: compose pasaría el texto de la referencia como valor. Que llame a `hostingctl stack compose <stack> -- …`.
  Como acepta cualquier argumento (`config`, `exec`), las claves `ops` no pueden usarlo.

En la TUI: pestaña `7 Stacks` → `Enter`. Tres vistas (`←→`/`Tab`): **Variables** (con qué servicio usa cada una; las que el yml pide y el `.env` no tiene aparecen al final para completarlas con `e`), **Secretos** y **Servicios** (al día o qué les falta). `A` muestra el plan y aplica.

- Placeholders: `${VAR}` y `$VAR` sin valor quedan vacíos (compose solo avisa); `${VAR:?}` sin valor impide arrancar; `${VAR:-x}` usa el default. Un servicio con `env_file: .env` usa todas las variables.
- El `.env` es el de compose, no un env-file de Docker: `'...'` es literal, `"..."` acepta `\n`, `\"`, `\\` y `\$`, y `$VAR` sin comillas simples se interpola. `set` cita el valor solo si hace falta para que llegue tal cual. Comentarios y orden se conservan; cada guardado es atómico, 0600 y queda en `.history/`.
- Secretos: solo los `secrets: <nombre>: file: <ruta>` que ya declara el yml. Se escriben sin salto de línea final. Un archivo nuevo queda 0644 (compose lo monta tal cual y el contenedor puede no correr como root) dentro de una carpeta 0700; uno existente conserva sus permisos.
- "Sin aplicar" es lo que `up` recrearía: el hash de configuración de compose (`config --hash`) distinto del label del contenedor (cubre variables usadas en `command`, imagen, puertos...), más los secretos modificados después del arranque del contenedor (un secreto nuevo no cambia el hash). Se muestran solo los nombres de las variables.
- `apply` corre `up -d --no-deps --force-recreate` solo en los servicios pendientes. No usa `--remove-orphans`. Ojo: no hay blue/green, el servicio se reinicia unos segundos. Contenedores creados por Portainer u otra versión de compose pueden aparecer pendientes por diferencias de hash; el plan lo muestra antes de confirmar.

## Agente de nubit-control

`hostingctl agent` reemplaza a `nubit-agent` (Go): recibe de nubit-control los comandos de hosting de este servidor y los
aplica. Usa el mismo contrato, así que Control no cambia:

- `GET /api/agent/jobs?wait=20` con `X-Agent-Token`: Control espera hasta 20 s y entrega los comandos concedidos.
- `POST /api/agent/jobs/{id}/result` con `X-Agent-Lease-Token` y `{"status": "succeeded"|"failed", "output"?, "error"?}`.
- `POST /api/agent/inventory` al arrancar y cada cinco minutos: sistema, memoria, disco, IPs, versión de Docker y
  `capabilities`, la lista de comandos que este agente sabe aplicar.

No es una shell remota: solo ejecuta el catálogo cerrado de `src/agent/command.rs`. Cualquier otro tipo, u otra versión de
comando, se reporta como `failed` sin tocar el servidor. El correo no pasa por el agente: va al Stalwart central de Control.

El catálogo depende del perfil (`NUBIT_AGENT_PROFILE` o `agent install --profile`):

| Perfil | Para qué | Comandos |
| --- | --- | --- |
| `containers` (por defecto) | Hosting propio, un contenedor por sitio | `system.ping`; sitios, bases, TLS, SFTP, WordPress y respaldos llegan por fases |
| `ispconfig` | Junto a una instalación de ISPConfig | `system.ping`, `site.logs.read`, `site.usage` |

### Perfil `ispconfig`

ISPConfig sigue siendo el dueño de la configuración del servidor: su cron regenera vhosts, pools, usuarios y bases desde
`dbispconfig`, así que el agente **nunca** escribe ahí; lo que crea o cambia recursos sigue yendo por la API remota de
ISPConfig desde Control. El agente cubre lo que esa API no da:

- Lee `/usr/local/ispconfig/server/lib/config.inc.php` (otra ruta con `NUBIT_ISPCONFIG_CONFIG`) para conectarse a
  `dbispconfig` con el usuario del propio ISPConfig y conocer su `server_id`. Al arrancar prueba la conexión.
- Cada comando trae el dominio del sitio en `siteId` (el mismo payload que el agente de contenedores). El agente lo busca en
  `web_domain` (vhost de **su** `server_id`, solo lectura) y valida que la carpeta esté bajo `/var/www` y el usuario sea
  `webN`; un sitio de otro servidor o un dato raro es un error, nunca una suposición.
- `site.usage` devuelve `{bytes, files}` de la carpeta del sitio sin seguir enlaces (ISPConfig no informa lo usado).
- `site.logs.read` (`source` `php` → `error.log`, `web` → `access.log`, hasta 200 líneas) lee `<sitio>/log/`, que ISPConfig
  enlaza a `/var/log/ispconfig/httpd/<dominio>/`. Solo se lee si el destino real está en una de esas dos carpetas y es un
  archivo regular: un enlace que el cliente apunte a otro sitio o a `/etc` se rechaza.
- Las lecturas no se reutilizan ni se guardan en el diario una vez reportadas.
- El inventario agrega `profile` e `ispconfig: {serverId, version}`, sin credenciales.

```sh
hostingctl agent install --profile ispconfig --control-url https://hosting.nubit.pe
```

En Control, la instalación de ISPConfig se vincula con el servidor de este agente (Admin → Hosting → Instalaciones); el
portal le manda los comandos que el agente anuncia.

Cada resultado se guarda en la SQLite de hostingctl (`agent_commands`) antes de reportarse. Si Control no responde, se
reintenta en la siguiente vuelta sin volver a ejecutar el comando; si Control reenvía un trabajo con la misma clave de
idempotencia, se devuelve el éxito ya registrado. Los resultados con secretos (contraseñas que se entregan una vez) no se
reutilizan y su salida se borra en cuanto Control la recibe. Lo reportado se borra a los 30 días.

Mientras ejecuta un comando el agente toma el lock `agent` en la carpeta de locks, así el auto-update no instala en ese
momento. Cuando el binario cambia, el agente sale entre dos vueltas y systemd lo arranca con la versión nueva.

Instalar (como root). En Control, registrar el servidor y emitir su token con `POST /api/servers/{id}/rotate-token`;
el token se pega por stdin, no queda en el historial:

```sh
hostingctl agent install --control-url https://hosting.nubit.pe
hostingctl agent status
journalctl -u hostingctl-agent -f
```

Esto escribe `/etc/hostingctl/agent.env` (0600) con `NUBIT_CONTROL_URL`, `NUBIT_AGENT_TOKEN` y `NUBIT_AGENT_PROFILE`, y el servicio
`hostingctl-agent` (`Restart=always`). Variables opcionales en ese archivo: `NUBIT_AGENT_POLL_INTERVAL` (`15s` por
defecto, pausa tras un error) y `NUBIT_CONTROL_ALLOW_HTTP=1` (solo pruebas; sin ella se exige HTTPS salvo en loopback).
`hostingctl agent uninstall` detiene y quita el servicio y conserva el archivo del token.

### Clientes externos y apps en el portal de nubit-control

Se marca el cliente una vez y vale para todas sus apps, actuales y futuras:

```bash
hostingctl client tenant acme          # --off para quitarlo
hostingctl deploy run acme shop <ref>  # las apps ya desplegadas cambian en su próximo deploy
```

- Cada app corre en su propia red (`zz_app_<cliente>_<app>`, `/27` de `10.210.0.0/16`), a la que solo se suma
  Caddy. No llega a la red compartida ni a las apps de otros. Las redes de su propio stack se mantienen.
- `no-new-privileges`, sin `NET_RAW`, 512 procesos; 512 MB y 2 CPU si el deploy no dice otros límites.
- El portal ve el estado y los registros, reinicia, vuelve atrás, cambia o agrega cualquier variable y ejecuta
  comandos dentro de sus contenedores (máximo 10 minutos). No agrega poder: con un push ya corre ahí lo que quiera.
  Las variables que apuntan a OpenBao son de la plataforma: no se cambian desde el portal.
- El agente vuelve a conectar Caddy a esas redes si se recrea su contenedor.

#### Bases de datos y descargas

```bash
hostingctl app service add acme shop                      # postgres propio; llena DATABASE_URL
hostingctl app service adopt acme shop shop-postgres-1    # uno que ya corre: no se toca
hostingctl app service list
hostingctl app service auto-backup status                 # el de cada noche
hostingctl app service backup --dir /ruta                 # uno ahora, de todas
```

El primer `add` o `adopt` programa el respaldo de cada noche (02:30) en `/var/backups/hostingctl/<día>/`, con 14 días de
retención. `auto-backup enable --root <carpeta>` lo cambia: apúntalo a la carpeta que sale fuera del servidor (puede ser
compartida, solo borra sus propios archivos) o agrega la de fábrica a `hostingctl backup`.

`hostingctl doctor` falla si una base lleva más de 26 h sin respaldo, el disco pasa del 85 %, queda menos del 10 % de
memoria o un contenedor no para de reiniciarse o tiene el healthcheck fallido. El del timer diario repite hasta tres
veces, cada minuto, antes de avisar.

Para que el dueño descargue una copia desde el portal hace falta un bucket aparte, con una clave que solo pueda
`PutObject` y `GetObject` ahí y una regla que borre los objetos al día siguiente:

```bash
hostingctl app service downloads --endpoint https://s3.<region>.wasabisys.com --region <region> \
  --bucket <bucket> --access-key <id>                     # la clave secreta se escribe oculta
```

El dueño también puede **restaurar** un respaldo diario desde el portal (los últimos 14). Se carga en una base aparte y
solo si entra completo reemplaza a la actual, que queda como `<base>_before_restore` para poder deshacer.

El enlace vence en 15 minutos. `service forget` deja de respaldar y ofrecer el servicio; no borra datos.

El dueño agrega **dominios propios** (hasta 5) desde el portal. Cada uno se admite solo si publica el TXT
`_nubit-verify.<dominio>` con el código de su app; solo se pueden quitar los que él agregó.

Para una app que no es de un cliente externo (sigue en la red compartida, sin consola):

```bash
hostingctl app portal-allow <cliente> <app> --env MARKUP,API_KEY
hostingctl app portal-list
hostingctl app portal-revoke <cliente> <app>
```

Los secretos se pueden reemplazar, nunca leer. Si el despliegue con las variables nuevas no arranca, se restauran
las anteriores y la app sigue sirviendo.

### Apps propias desde el admin de nubit-control

Para las apps de la casa (no de un cliente externo), el operador ve y cambia sus variables desde el admin de Control
sin que ningún secreto pase por Control. Se marca el cliente una vez:

```bash
hostingctl client admin nubit          # --off para quitarlo; `client list` lo muestra como `admin`
```

- El valor de un secreto se guarda en OpenBao con la identidad de quien lo administra. Desde Control llega solo su
  referencia (`openbao:<ruta>#<campo>`), y solo a una ruta de la propia app: debe llevar `apps/<cliente>/<app>` como
  segmentos enteros (`servers/ops/apps/nubit/inbox` o algo debajo). Así una app no recibe el secreto de otra aunque el
  servidor pueda leer los dos.
- Antes de guardar, el servidor lee la referencia de OpenBao con su identidad. Si no puede (no existe, sin permiso u
  OpenBao no responde), no cambia nada: la copia local no cuenta.
- Un valor en texto se acepta si su nombre no parece un secreto, no es una URL con contraseña y no tiene forma de
  credencial (una cabecera `Authorization=…`, `Bearer …`, una llave PEM o un token largo). Una variable que ya es
  referencia no se pisa con texto: se cambia en OpenBao, se apunta a otra referencia o se quita.
- Con la misma regla se decide qué valores viajan a Control al listar: uno con forma de credencial no sale del
  servidor aunque su nombre no lo delate (`OTEL_EXPORTER_OTLP_HEADERS`). Lo mismo vale para el portal del cliente.
- Las variables que llena hostingctl (la base de un servicio de la app) no se cambian desde Control.
- Cada cambio despliega la imagen actual; si no arranca, se restauran las variables anteriores. Queda en el historial de
  deploys con `admin:<usuario de Control>`.
- Solo el archivo de la app; los de sus roles siguen con `hostingctl env`. Un cliente externo no se puede marcar: sus
  apps las opera él desde el portal.

El agente lo anuncia como `app.admin.list`, `app.admin.env` y `app.admin.env.set`; sin `client admin` los tres se
niegan igual que para una app que no existe.

## Export/import metadata

Exporta clientes, apps, DB servers metadata y grants. No exporta passwords.

```sh
hostingctl export --out hostingctl-export.json
hostingctl import hostingctl-export.json --dry-run
hostingctl import hostingctl-export.json --yes
```

Formato público versionado en JSON:

```json
{
  "version": 1,
  "exported_at": "...",
  "clients": [],
  "apps": [],
  "db_servers": [],
  "database_grants": []
}
```

## Release

Las versiones son semánticas y no se crean tags a mano. Cuando el CI pasa en `main`, los Conventional Commits desde
el último tag deciden la versión (`feat` → minor, `fix`/`perf`/`revert` → patch, `!` → major, minor mientras sea 0.x;
docs, chore, ci, test, refactor solos no publican nada). El CI crea el tag y ejecuta `release.yml` sobre él, que compila
y publica el release. Para forzar una versión: Actions → CI → Run workflow en `main` con `version`.

Instalación Linux server (x86_64 o arm64 con glibc 2.31 o superior: Debian 11+, Ubuntu 20.04+; el workflow compila con `cargo zigbuild` contra esa versión y falla si el binario pide una más nueva):

```sh
curl -fsSL https://github.com/nubitio/nubit-hosting-panel/releases/latest/download/install.sh | sh
```

Por defecto instala en `/usr/local/bin`; puedes usar `--prefix`:

```sh
curl -fsSL https://github.com/nubitio/nubit-hosting-panel/releases/latest/download/install.sh | sh -s -- --prefix ~/.local
```

Si el repo/release es privado, usa un token con permiso de lectura:

```sh
export GITHUB_TOKEN='ghp_xxx'
curl -H "Authorization: Bearer ${GITHUB_TOKEN}" \
  -fsSL https://github.com/nubitio/nubit-hosting-panel/releases/latest/download/install.sh | sh
```

El installer también usa `GITHUB_TOKEN`/`HOSTINGCTL_GITHUB_TOKEN` para descargar binario y checksum.

### Firma de las releases

Cada archivo de la release se publica con su firma Ed25519 (`<archivo>.tar.gz.sig`). La clave pública está en
`release-signing.pub.pem`, compilada en el binario y copiada en `install.sh`; un test falla si las dos no coinciden.

- El workflow firma con el secreto `HOSTINGCTL_RELEASE_SIGNING_KEY` y no publica si la firma no verifica contra
  `release-signing.pub.pem` (así un secreto cambiado por error no publica algo que nadie puede instalar).
- `hostingctl update` descarga el archivo y su firma, los verifica con la clave compilada y recién entonces lo
  desempaca; ya no ejecuta un script descargado. Una release sin firma o firmada por otra clave no se instala.
- `install.sh` verifica con `openssl` 3.0 o superior. Sin firma, sin `openssl` o con una firma que no corresponde, se
  detiene; `HOSTINGCTL_ALLOW_UNSIGNED=1` instala igual, solo si confías en esa descarga.
- La clave privada no está en el repositorio. Si se pierde, los servidores ya no pueden actualizarse solos: hay que
  generar otra, publicar un binario que la acepte e instalarlo a mano en cada servidor.
- **Rotar la clave:** agrega la nueva clave pública a `RELEASE_KEYS_PEM` (`src/update.rs`) junto a la actual, publica
  una release, espera a que los servidores la tomen y solo entonces cambia el secreto.

## Respaldo fuera del servidor

`backup` guarda carpetas del servidor (p. ej. `/var/vmail` de un servidor de correo) en un repositorio de
[rustic](https://rustic.cli.rs) (formato restic): cifrado con una contraseña propia, deduplicado (cada día solo sube lo
nuevo) y comprimido. El almacenamiento es un bucket S3 (Wasabi, SeaweedFS, MinIO, AWS) o una carpeta local.

La forma fácil es la TUI, pestaña **Backups**: `o` configura el almacenamiento (la secret key se escribe oculta y, vacía,
se mantiene la guardada), al guardar prueba la conexión; `i` crea el repositorio, `b` respalda ahora, `s` lista los
snapshots y `t` activa o desactiva el respaldo automático. Lo mismo por CLI:

```sh
printf '%s\n' "$SECRET" | hostingctl backup storage set \
  --endpoint https://s3.us-central-1.wasabisys.com --region us-central-1 \
  --bucket nubit-backups --prefix "$(hostname)" --access-key-id AKIA... --secret-stdin \
  --paths /var/vmail,/var/www,/etc,/var/backups/hostingctl --exclude xapian-indexes \
  --upload-limit 20 \
  --pre-command 'mkdir -p /var/backups/hostingctl && mysqldump --defaults-file=/etc/mysql/debian.cnf --single-transaction --routines --events --all-databases > /var/backups/hostingctl/mysql.sql'
hostingctl backup storage test     # conexión y estado del repositorio
hostingctl backup init             # crea el repositorio y muestra su contraseña UNA vez
hostingctl backup run              # respaldar ahora (--dry-run: solo contar)
hostingctl backup snapshots
hostingctl backup restore latest:/var/vmail/dominio.pe/ana --to /root/restore-ana
hostingctl backup check --read-data 5%   # verifica y descifra el 5 % de los datos
hostingctl backup auto enable      # diario 02:30 y poda los domingos 05:00 (+ hasta 15 min)
hostingctl backup auto status
```

- **La contraseña del repositorio** se guarda en `config.toml` (permisos 600) y se muestra una sola vez al crearlo:
  guárdala también fuera del servidor. Sin ella no se puede restaurar nada si se pierde el servidor. Para usar el
  repositorio desde un servidor nuevo: `printf '%s\n' "$PASS" | hostingctl backup init --password-stdin`.
- **Retención**: 7 diarios, 4 semanales y 6 mensuales por defecto (`--keep-daily/--keep-weekly/--keep-monthly`). Cada
  respaldo olvida los snapshots que ya no entran; la poda semanal (`backup prune`) libera su espacio. Solo se tocan los
  snapshots de este servidor con la etiqueta `hostingctl`.
- **Restaurar** nunca escribe sobre los datos en uso: la carpeta destino debe no existir o estar vacía; desde ahí se
  copia lo que haga falta (con los permisos del dueño, p. ej. `vmail:vmail`).
- **Excluir**: un nombre sin `/` excluye esa carpeta o archivo en cualquier nivel (`xapian-indexes`); con `/` es una
  ruta (`/var/vmail/corrupted`). Los índices de búsqueda se reconstruyen solos: no vale la pena subirlos.
- **Un respaldo a la vez**: el respaldo, la poda y la verificación toman un lock (`/run/lock/hostingctl-offsite.lock`).
  El primer respaldo de un servidor grande tarda horas; conviene lanzarlo con el timer
  (`systemctl start hostingctl-offsite-backup`) y no desde la TUI. Logs: `journalctl -u hostingctl-offsite-backup`.
- **Directo al almacenamiento**: los datos se trocean, comprimen y cifran en memoria y se suben por paquetes; no se
  arma una copia en el disco. En el disco solo queda la caché de rustic (`/root/.cache/rustic`): el listado de
  carpetas y el índice, unos cientos de MB para un millón de archivos.
- **Sin molestar al servicio**: los timers corren con `Nice=19`, `IOSchedulingClass=idle` y pesos de CPU y E/S bajos;
  el correo y las webs tienen prioridad cuando hay competencia. `--upload-limit 20` limita la subida a 20 MB/s de
  media (0 = sin tope; solo S3). Los repositorios nuevos limitan sus paquetes a 256 MiB para que el tope funcione.
- **Bases de datos**: copiar los archivos de MariaDB en uso no sirve. `--pre-command` corre un comando antes de cada
  respaldo (con `umask 077`); si falla, no se respalda. El ejemplo de arriba vuelca todas las bases (en ISPConfig,
  `dbispconfig` tiene las cuentas, contraseñas y alias de correo) a `/var/backups/hostingctl`, que entra en el
  respaldo. Usa `--defaults-file` y no pongas contraseñas en el comando: `backup storage show` lo muestra.
- Cada respaldo deja un evento `backup.offsite` en el journal (`HOSTINGCTL_RESULT=ok|error`) para alertar en SigNoz.
- **Si deja de respaldar**: el último resultado queda en `offsite-status.toml` (en la carpeta de datos). La TUI y
  `backup auto status` lo muestran en rojo cuando pasan más de 36 h sin un respaldo correcto, y el `doctor` diario
  falla (y avisa a SigNoz) en ese caso o si el respaldo automático está apagado.

**Wasabi**: crea un bucket por región y una clave de acceso con una política limitada a ese bucket
(`s3:ListBucket`, `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject`); un prefijo por servidor (`--prefix`).
El endpoint es `https://s3.<región>.wasabisys.com`. Wasabi cobra 90 días mínimos por objeto: la poda no ahorra antes.

**Prueba local con SeaweedFS** (credenciales de juguete, solo en tu máquina):

```sh
export S3_KEY=dev S3_SECRET="$(openssl rand -hex 16)"
printf '{"identities":[{"name":"dev","credentials":[{"accessKey":"%s","secretKey":"%s"}],"actions":["Admin","Read","Write","List","Tagging"]}]}' \
  "$S3_KEY" "$S3_SECRET" > /tmp/s3.json
docker run -d --name seaweed -p 8333:8333 -v /tmp/s3.json:/etc/s3.json:ro chrislusf/seaweedfs server -s3 -s3.config=/etc/s3.json
curl -X PUT --aws-sigv4 aws:amz:us-east-1:s3 --user "$S3_KEY:$S3_SECRET" http://127.0.0.1:8333/hostingctl-dev  # crea el bucket
printf '%s\n' "$S3_SECRET" | hostingctl backup storage set --endpoint http://127.0.0.1:8333 --bucket hostingctl-dev \
  --prefix dev --access-key-id "$S3_KEY" --secret-stdin --path-style true --paths "$PWD/src"
hostingctl backup storage test && hostingctl backup init && hostingctl backup run
```

## Secretos en OpenBao

OpenBao es la única fuente de verdad de los secretos de máquina (POL-002). Un valor de `config.toml` puede ser una
referencia `openbao:<ruta>#<campo>` en vez del secreto, p. ej. `openbao:servers/innves/backup#secret_access_key`;
la ruta es relativa al montaje KV v2 `kv`. Lo usan las claves y la contraseña del respaldo fuera del servidor y las
variables de las apps y los stacks.

- **Identidad del servidor**: AppRole, con un rol y una política por servidor que solo lee `kv/data/servers/<servidor>/*`,
  atados a la IP del servidor. El role-id y el secret-id quedan en `/etc/hostingctl/openbao/` (0600, carpeta 0700) y
  el token que se obtiene vive solo en memoria.
- **Copia local**: cada lectura correcta deja una copia en `<carpeta de datos>/secrets-cache/` (0600). Se usa solo si
  OpenBao no responde (red, sellado, 5xx o configuración local rota), con un aviso en el log; si OpenBao responde
  que no (permiso retirado o secreto borrado), la copia se borra y la operación falla. El `doctor` diario falla
  mientras algún secreto salga de la copia, así SigNoz avisa antes de que envejezca.
- La configuración en disco guarda las referencias: los secretos resueltos solo existen en memoria.

```sh
# Conectar el servidor (el administrador genera las credenciales y las pasa por stdin)
printf '%s\n%s\n' "$ROLE_ID" "$SECRET_ID" | hostingctl secrets setup --addr https://<openbao>:8200 \
  --ca-cert /etc/hostingctl/openbao/ca.crt --credentials-stdin

# Pasar los secretos del respaldo a OpenBao: un token de un solo uso que solo puede crear rutas nuevas
# del servidor; no reemplaza una ruta que ya existe y no cambia la configuración si el servidor no lo lee igual.
printf '%s\n' "$TOKEN" | hostingctl secrets migrate-backup --path servers/<servidor>/backup --token-stdin

hostingctl secrets status   # conexión, identidad y cada referencia (sin valores)
```

### Variables de apps y stacks

En los archivos de variables de una app (`<cliente>/<app>.env` y los de sus roles) y en el `.env` de un stack, una
variable puede valer `openbao:<ruta>#<campo>`. Al desplegar (`deploy`, `env apply`) o aplicar un stack, hostingctl lee el
secreto con la identidad del servidor y lo pasa solo por el entorno del proceso `docker`: `docker run` recibe `-e CLAVE`
sin valor y compose prefiere el entorno al `.env`. El secreto no se escribe en ningún archivo ni aparece en los
argumentos. Si OpenBao rechaza la lectura, no se detiene ni reemplaza ningún contenedor.

- `env status` y `stack status` no comparan las variables que son referencias: tras cambiar un secreto en OpenBao,
  aplica con `env apply` o `stack apply`.
- Docker guarda el entorno en la configuración del contenedor: root lo sigue viendo con `docker inspect`.

```sh
# Qué variables pasarían (nombres, sin valores): las que parecen secretos, con valor y sin referencia
hostingctl secrets migrate-env --app nubit/inbox --path servers/inbox/apps/nubit/inbox --dry-run
# --include CLAVE,... suma las que no parecen secretos; --exclude CLAVE,... deja las que sí (p. ej. llaves públicas)
printf '%s\n' "$TOKEN" | hostingctl secrets migrate-env --app nubit/inbox --path servers/inbox/apps/nubit/inbox --token-stdin
printf '%s\n' "$TOKEN" | hostingctl secrets migrate-env --stack efact --path servers/efact/stacks/efact --token-stdin
```

`migrate-env` toma el archivo de la app y los de sus roles: una variable que se repite debe tener el mismo valor en todos
(queda un solo campo). Escribe con el token de un solo uso, comprueba que el servidor lea cada valor igual, recién
entonces cambia los archivos a referencias y borra su historial, que guardaba los valores. Los contenedores no se tocan.

## Limpieza de imágenes

Las imágenes que no llegaron por un deploy (stacks que cambiaron de versión, descargas a mano, apps borradas, huérfanas)
no las borra nadie. `image prune` muestra las que ningún contenedor usa (tampoco uno detenido), no están entre las de
rollback de ninguna app, no tienen una etiqueta `rollback…` puesta a mano y tienen más de `--days` días (7 por defecto); con `--apply` las borra, sin `-f`.

```sh
hostingctl image prune                 # qué se borraría
hostingctl image prune --apply
hostingctl image auto-prune enable     # domingos 04:30 (+ hasta 30 min), --schedule y --days para cambiarlo
hostingctl image auto-prune status
```

No usa `docker image prune -a`, que también borraría las imágenes de rollback.

## Actualización automática

```sh
hostingctl update --check            # ¿hay versión nueva?
hostingctl update                    # actualizar ahora
hostingctl auto-update enable        # timer diario a las 04:00 (+ hasta 30 min al azar)
hostingctl auto-update enable --schedule "Sun *-*-* 03:00:00"
hostingctl auto-update status
hostingctl auto-update disable
```

El timer `hostingctl-update` corre `hostingctl update --unattended`, que:

- solo instala una versión **más nueva** que la actual (nunca baja de versión ni toma prereleases);
- no actualiza si hay un deploy en curso: lo reintenta en la próxima ejecución;
- instala exactamente la versión que verificó, solo si su firma corresponde a la clave de las releases;
- guarda el binario anterior como `hostingctl.prev` y lo restaura si el nuevo no arranca.

La última versión se lee de la redirección de `github.com/.../releases/latest`, no de la API (sin token, la API permite solo 60 consultas por hora por IP). Al activarlo corre una vez de inmediato. Logs: `journalctl -u hostingctl-update.service`.

Volver a la versión anterior a mano: `mv /usr/local/bin/hostingctl.prev /usr/local/bin/hostingctl`.
