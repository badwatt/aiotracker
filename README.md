# AIOTracker

Addon autoalojado para el [protocolo `watch_state` v2 de AIOStreams](https://aiostreams.org/reference/addon-protocol/watch-state/). Rust, Axum y SQLite. Funciona sin AIOMetadata: conserva un proveedor de metadatos compatible con los identificadores de tu biblioteca (por ejemplo, Cinemeta para IMDb), tus catálogos y tus streams. El addon no proporciona fichas ni reproduce vídeo.

- **Favourites** recibe la lista de pendientes del proveedor, no su lista de películas mejor valoradas.
- **Activity** recibe películas y episodios vistos y su progreso. Las sesiones en directo son locales de AIOStreams, no se importan. Los visionados repetidos no son eventos independientes en el historial importado.
- **Continue Watching** recibe los puntos de reanudación. Los eventos proceden de la app de AIOStreams o clientes Jellyfin, no del reproductor de Stremio.

Una cuenta de proveedor por URL. No se combinan bibliotecas. El addon espera las consultas y eventos de AIOStreams, sin cron ni servicios auxiliares.

## Instalación headless (predeterminada)

```sh
cp .env.example .env
chmod 600 .env
openssl rand -hex 32  # copia el resultado en MANIFEST_TOKEN
```

Edita `.env`. Mantén `WEB_UI_ENABLED=false`, elige `PRIMARY_TRACKER` y completa solo las credenciales de su fila. Usa tokens de usuario con acceso de lectura y escritura, no el secreto de cliente. La tabla indica el modo manual, sin renovación. Para renovar automáticamente, usa las variables OAuth descritas debajo. En headless, vuelve a crear el contenedor tras cambiar el entorno.

| PRIMARY_TRACKER | Credenciales | Pendientes y límites |
|---|---|---|
| [trakt](https://developer.trakt.tv/) | `TRAKT_CLIENT_ID`, `TRAKT_ACCESS_TOKEN` | Watchlist de películas y series. Valoraciones enteras 1–10. |
| [wetrakr](https://api.wetrakr.com/) | `WETRAKR_CLIENT_ID`, `WETRAKR_ACCESS_TOKEN` | `planning`; cambiar de estado puede mover un título entre listas. Valoraciones 0–10. Usa `/sync/last_activities` y caché incremental para reducir peticiones. |
| [simkl](https://api.simkl.org/) | `SIMKL_CLIENT_ID`, `SIMKL_ACCESS_TOKEN` | `plantowatch`. No se envía la retirada de favoritos ni se desmarca una película vista: la API puede borrar la entrada completa con su historial. Esos cambios deben hacerse en Simkl. Valoraciones 1–10 solo de títulos. |
| [mdblist](https://api.mdblist.com/docs/) | `MDBLIST_API_KEY` | Watchlist personal. Valoraciones 1–10 en medios puntos. |

`SYNC_FAVOURITES`, `SYNC_HISTORY`, `SYNC_PROGRESS` y `SYNC_RATINGS` aceptan `true` o `false`. Activa al menos una. En headless no se montan rutas de configuración, administración ni alta aunque `REGISTRATION_ENABLED=true`.

Para usar la imagen de GitHub Container Registry (Linux amd64) sin compilar, añade `AIOTRACKER_IMAGE=ghcr.io/badwatt/aiotracker:latest` a `.env` y ejecuta:

```sh
docker compose pull aiotracker
docker compose up -d --no-build
```

[GitHub Actions](https://github.com/badwatt/aiotracker/actions/workflows/ghcr.yml) ejecuta las pruebas y verifica el manifest antes de publicar `latest` y `sha-<SHA completo>` en cada push a `main`. Para fijar una versión usa la etiqueta del commit en lugar de `latest`. Si el paquete es privado, inicia sesión con `docker login ghcr.io` y una credencial con `read:packages`.

Para compilar localmente, deja `AIOTRACKER_IMAGE` sin definir y ejecuta `docker compose up -d --build`.

Compose escucha en `127.0.0.1:8080` (cambia `HOST_PORT` si es necesario). Guarda SQLite en el volumen `data`. Para arrancar sin Docker, exporta las variables al entorno y ejecuta `cargo run --locked --release`; el binario no carga `.env`. `LISTEN_ADDR` y `DATABASE_PATH` se definen en Compose o directamente en el entorno del binario.

## OAuth y renovación automática

Registra una aplicación en cada proveedor que quieras utilizar. No compartas secretos ni tokens en el chat. Configura `<SERVICIO>_CLIENT_ID` y, si tu aplicación es confidencial, `<SERVICIO>_CLIENT_SECRET` en `.env`. Usa los prefijos en mayúsculas de `.env.example`. El `CLIENT_ID` es la identidad pública de la aplicación ante el proveedor; no se puede autorizar sin él. Nuvio lo incrusta en su compilación; AIOTracker admite las dos formas: variable de entorno en ejecución o valor incrustado al compilar con `--build-arg TRAKT_CLIENT_ID=...` (y equivalentes). En GitHub Actions se leen de las variables `vars.TRAKT_CLIENT_ID`, `vars.WETRAKR_CLIENT_ID`, `vars.SIMKL_CLIENT_ID` y `vars.MDBLIST_CLIENT_ID`. Así los usuarios finales solo pulsan el botón y nunca escriben un Client ID en la web. No incrustes `CLIENT_SECRET` en una imagen pública: pásalo solo como variable de entorno si tu aplicación lo necesita.

| Proveedor | Callback que debes registrar para la UI (sustituye el dominio) | Tipo de acceso |
|---|---|---|
| [Trakt](https://app.trakt.tv/settings/apps) | `https://tracker.example.org/oauth/callback/trakt` | OAuth con PKCE |
| [WeTrakr](https://api.wetrakr.com/) | `https://tracker.example.org/oauth/callback/wetrakr` | OAuth con PKCE |
| [Simkl](https://api.simkl.org/api-reference/auth-v2) | `https://tracker.example.org/oauth/callback/simkl` | OAuth **V2**, `media:read media:write` |
| [MDBList](https://api.mdblist.com/docs/authentication/) | `https://tracker.example.org/oauth/callback/mdblist` | OAuth `write`, distinto de la API key |

**WeTrakr:** según su documentación actual, durante la fase de pruebas las aplicaciones se solicitan en su [Discord](https://discord.gg/XedDZYpFdh) indicando nombre, descripción visible para el usuario y al menos una redirect URI. Registra exactamente `https://tu-dominio/oauth/callback/wetrakr` (sin barra final) y, cuando la aprueben, copia `client_id` y `client_secret` de [Settings, API](https://wetrakr.com/profile/settings/api). Para un AIOTracker self-hosted basta con poner `WETRAKR_CLIENT_ID` y `WETRAKR_CLIENT_SECRET` en `.env` y recrear el contenedor; no hace falta reconstruir la imagen. El `client_id` puede incrustarse con el build arg si quieres distribuir una imagen ya configurada, pero el `client_secret` debe quedarse en el entorno. Cada cuenta WeTrakr puede registrar una app y el plan gratuito tiene límites diarios de peticiones.

**Trakt:** crea la app en [My Apps](https://developer.trakt.tv/apps). Crear una app requiere una cuenta de GitHub verificada, conectada una vez desde el panel de desarrollador. Registra como redirect URI exacta `https://tu-dominio/oauth/callback/trakt` (sin barra final; en desarrollo admite localhost) y copia el `Client ID`. El flujo de AIOTracker usa PKCE, por lo que no necesita `client_secret`; si tu app lo tiene, déjalo solo como variable de entorno. Configura `TRAKT_CLIENT_ID` en `.env` y recrea el contenedor. Las apps nuevas son de desarrollo (tú y hasta 16 invitados); para abrirla a todos hay que solicitar acceso a producción desde My Apps.

**Headless sin navegador en el servidor:** proporciona `<SERVICIO>_REFRESH_TOKEN` emitido para ese cliente y, opcionalmente, `<SERVICIO>_ACCESS_TOKEN`. Con Trakt añade `OAUTH_REDIRECT_URI` con el valor usado al obtener el permiso inicial. MDBList usa Bearer en vez de `MDBLIST_API_KEY` si hay refresh token. El permiso inicial se obtiene fuera del servidor headless, que nunca publica callbacks. Sin access token se renueva en la primera petición. Si lo has suministrado sin fecha, el primer 401 inicia la renovación.

**En ambos modos**, cuando se conoce el vencimiento, la primera petición a menos de 60 segundos de caducar renueva el token. Un 401 permite un único reintento. No hay un proceso periódico. La rotación se guarda en SQLite, no se reescribe `.env`. Conserva el volumen y no modifiques los valores iniciales en cada arranque: una nueva pareja de tokens se interpreta como una conexión distinta. No compartas un refresh token entre instancias. Si se revoca o caduca el permiso, vuelve a autorizar. Para retirar permisos definitivamente revoca también la aplicación en el servicio externo.

## UI opcional, login y usuarios

En lugar de la configuración headless, establece estas variables y vuelve a ejecutar `docker compose up -d`:

```dotenv
WEB_UI_ENABLED=true
REGISTRATION_ENABLED=false
PUBLIC_URL=https://tracker.example.org
ADMIN_EMAIL=admin@example.org
ADMIN_PASSWORD=una contraseña larga y única
# Opcional: verificación de correo y recuperación de contraseña
SMTP_HOST=smtp.example.org
SMTP_PORT=587
SMTP_USERNAME=
SMTP_PASSWORD=
SMTP_FROM=tracker@example.org
```

La primera vez se crea la cuenta de administrador con `ADMIN_EMAIL` y `ADMIN_PASSWORD` (15–128 caracteres). Después `ADMIN_PASSWORD` no se usa; para cambiarla usa el enlace de recuperación cuando SMTP esté configurado (sin SMTP no hay recuperación por correo). `PUBLIC_URL` debe ser HTTPS en la raíz de un dominio (HTTP solo en localhost). Abre esa URL e inicia sesión con correo y contraseña. La contraseña se almacena con Argon2id y nunca en claro. La sesión usa una cookie `HttpOnly`, `SameSite=Lax`, `Secure` en HTTPS, se renueva al iniciar sesión y caduca a los 7 días; cerrar sesión o cambiar la contraseña la revoca. Todas las operaciones POST validan el encabezado `Origin` y se aplican límites de intentos y cabeceras de seguridad (CSP, HSTS en HTTPS, `X-Frame-Options`, `Referrer-Policy` y `Permissions-Policy`).

### Registro, invitaciones y recuperación

- Con `REGISTRATION_ENABLED=false` no existe la ruta de alta; el administrador puede invitar usuarios desde **Administrar usuarios**, indicando un correo. El enlace de invitación caduca en 20 minutos y permite crear la contraseña; si hay SMTP se envía por correo y la cuenta queda verificada, si no hay SMTP el administrador recibe el enlace privado para entregarlo y la cuenta queda sin verificar.
- Con `REGISTRATION_ENABLED=true` y SMTP configurado, cualquiera puede crear cuenta desde **Crear cuenta**: se envía un enlace de verificación y la cuenta se crea al elegir contraseña. Sin SMTP configurado, el alta pide correo y contraseña directamente y crea una cuenta con el correo sin verificar; no hay verificación posible hasta configurar SMTP.
- **He olvidado la contraseña** envía un enlace de 20 minutos únicamente a cuentas verificadas cuando hay SMTP. Sin SMTP muestra que el envío de correo no está configurado. Un usuario con correo sin verificar puede iniciar sesión si tiene contraseña; en su perfil aparece la insignia **Email no verificado** y, si ya hay SMTP, un aviso con el botón **Verificar email**. Al abrir el enlace desde la misma sesión, el correo pasa a **Email verificado** y desde ese momento puede usar la recuperación. Los enlaces son de un solo uso, se guardan como hash y los cambios de contraseña invalidan las sesiones existentes. El restablecimiento no revela si un correo existe.

### Conectar proveedores desde la UI

Solo el administrador configura `CLIENT_ID` y `CLIENT_SECRET` en `.env` o al compilar; nunca se introducen en la web.

1. En **Inicio → Sincronización**, elige qué datos sincronizar.
2. En **Mis trackers**, pulsa **Conectar** junto al proveedor y autoriza el acceso en su web. Al volver, el enlace privado aparecerá en Inicio. Pulsa el icono de copia a su derecha y pégalo en AIOStreams. Evita compartir capturas donde se vea el enlace.
3. El primer proveedor se activa automáticamente. Conectar o reconectar otros proveedores no cambia el tracker activo. Para cambiarlo, pulsa **Usar** junto al que prefieras, revisa las categorías y confirma el cambio.
4. Para cambiar qué sincroniza el tracker activo, ajusta los interruptores y pulsa **Guardar**. No hace falta volver a autorizarlo.
5. En **⋯ → Desvincular** eliminas un proveedor y sus credenciales locales. Si es el tracker activo y hay otros vinculados, primero debes pulsar **Usar** en otro; si es el único, se avisa de que se detendrá la sincronización. El historial del proveedor no se modifica.

Los iconos de los proveedores se sirven desde el propio servidor (`/icons/`) y no cargan recursos de terceros en el navegador. En **Capacidades y límites** del panel se muestran las funciones y restricciones de cada tracker (por ejemplo, las limitaciones de borrado de Simkl).

### Réplicas opcionales (interfaz web)

Solo el **principal** se comunica con AIOStreams. Vincular otro tracker no inicia ninguna copia. Para recibir cambios en una o varias cuentas secundarias:

1. Abre **Mis trackers → ⋯ → Configurar réplica** en el destino. Selecciona las categorías activas en el principal que quieras copiar. El progreso está desactivado por defecto.
2. Elige **Qué copiar** y pulsa **Ver vista previa**. La confirmación es de un solo uso, ligada a la sesión y válida durante diez minutos.
   - **Toda la biblioteca y cambios nuevos**: revisa los recuentos y las diferencias. **Confirmar y sincronizar** añade lo que falta y conserva las entradas exclusivas y los valores existentes del destino.
   - **Solo cambios desde la activación**: **Activar desde ahora** lee el principal y guarda la referencia sin enviar la biblioteca actual. Se ignoran eventos anteriores a la activación; sin fecha se comparan los valores observados.
3. Desde **Gestionar réplica** puedes pausar envíos (los cambios se siguen acumulando), reanudarlos o desactivar la réplica. Desactivar o reconfigurar descarta la cola anterior, no el historial remoto. Una petición ya enviada puede terminar. Cambiar de principal desactiva todas sus réplicas; reconectar o desvincular una cuenta desactiva las asociadas a ella para evitar enviar datos a una identidad diferente.

Los envíos confirmados por el principal se ponen en cola. Los cambios directos del principal se detectan en una lectura correcta (`pull` o **Sync**). Solo las retiradas explícitas compatibles se propagan: la ausencia de un título en una lectura nunca se interpreta como borrado. Se comparan identificadores comunes y coordenadas de episodio, no títulos. Sin identificadores equivalentes no se garantiza la coincidencia. El destino no alimenta a AIOStreams ni a otras réplicas. Un cambio más reciente del destino con fecha comparable se conserva; sin fechas comparables prevalece el principal tras la primera copia. Se sincroniza el estado de visto, no el número de reproducciones.

Cada destino tiene una cola SQLite independiente y persistente. **Sync** despierta las colas sin saltarse las esperas por cuota. Antes de escribir se consultan las categorías afectadas del destino. Los envíos compatibles se agrupan en lotes de hasta 25 elementos (50 en Simkl, que admite un POST por segundo); los lotes permanentes fallidos se revisan uno a uno. Un error transitorio tiene espera creciente y se respeta `Retry-After`. Si el proveedor agota una cuota diaria (por ejemplo, Simkl), la réplica muestra hasta cuándo espera y se reanuda automáticamente; un bloqueo breve de escritura de Simkl se reintenta sin convertirse en rechazo definitivo y un `429 rate_limit` no arrastra la espera de la cuota diaria. Los rechazos definitivos se agrupan por título, se separan de los pendientes y no bloquean el resto. Si los catálogos no coinciden (por ejemplo, Trakt o MDBList dividen una serie en varias fichas o usan otra numeración), no se adivina una equivalencia: en una réplica de Trakt, MDBList o Simkl, **Arreglar rechazados** busca la ficha correcta y guarda la correspondencia. En Trakt muestra las temporadas disponibles en la ficha de destino; en MDBList y Simkl permite indicarla manualmente (por defecto 1). Si el proveedor de destino no reconoce el título de origen, se usa la metadata pública de otro proveedor conectado de la misma cuenta para mostrarlo. El asistente muestra carátulas cuando están disponibles, servidas a través de AIOTracker. Solo se reintenta el grupo afectado y la correspondencia se aplica también a eventos futuros; se puede quitar manualmente o se elimina al desactivar la réplica. Si un episodio concreto no existe en la ficha de destino o usa otra numeración, el proveedor puede rechazarlo aunque el resto de la temporada ya se haya enviado; **Descartar** elimina solo ese grupo de rechazos sin afectar a los demás. **Descartar rechazados** los quita de la cola sin enviarlos y conserva la referencia para no volver a encolarlos. En **Actividad**, con réplicas configuradas, puedes ver **Todos** los eventos o los últimos 30 de un proveedor. Los eventos antiguos sin proveedor identificable solo aparecen en **Todos**. La cola conserva identificadores y valores pendientes; tras confirmar se elimina la carga y queda la referencia de comparación (clave hash, fecha y valor). Protege la base de datos y sus copias de seguridad.

### Estado, salud y actividad

- **Estado de sincronización:** en **Actividad**, encima de la lista, se muestra la última petición de AIOStreams (manifest, pull o push), la última lectura y el último envío correctos, y el último error con su fecha y detalle. Se guarda por cuenta en `sync_status`.
- **Salud OAuth:** si falla la renovación de una conexión o el proveedor responde `401/403`, el tracker aparece con **Requiere reconexión** (o **Error temporal**). Al recuperarse se limpia el aviso. Los cambios de estado se registran y pueden notificarse como avisos de conexión.
- **Actividad:** la lista muestra los últimos 30 eventos de la cuenta (lecturas, envíos, errores y cambios de salud). Se conservan como máximo 200 eventos por cuenta y 30 días; nunca incluyen tokens, títulos, IDs de medios ni cuerpos de petición.
- **Sesiones activas:** en **Mi cuenta** se listan los navegadores con sesión iniciada, con su última actividad. Se puede cerrar una sesión concreta o **Cerrar las demás sesiones**; la sesión actual no se cierra desde esa lista (para eso está **Cerrar sesión**).

### Passkeys (WebAuthn)

En **Mi cuenta → Passkeys** puedes registrar una passkey (huella, cara, PIN del dispositivo o llave de seguridad) para entrar sin contraseña. El navegador pide la verificación biométrica/PIN; el servidor guarda solo la clave pública y el contador de firma. En el login, **Entrar con passkey** permite usar una passkey descubrible (puedes dejar el correo vacío) o filtrar por el correo escrito. Se admiten credenciales WebAuthn `ES256` y `EdDSA`; la passkey se puede eliminar desde **Mi cuenta** y se borra al eliminar la cuenta. Requiere HTTPS o `localhost` y que `PUBLIC_URL` coincida con el origen público, porque el dominio WebAuthn (`rpId`) y el origen se validan contra esa URL. El acceso con passkey es independiente de TOTP; si tienes ambos, puedes usar cualquiera de los dos.

El favicon se sirve localmente en `/favicon.svg` y `/favicon.ico`.

### Autenticación en dos pasos (TOTP)

En **Mi cuenta → Autenticación en dos pasos** cualquier usuario puede activar TOTP con una aplicación de autenticación. Se muestra un código QR local (`/totp/qr`) y la clave manual; al confirmar un código de 6 dígitos se activa y se muestran **ocho códigos de recuperación de un solo uso** (solo se muestran en ese momento). El login pide entonces un código de la aplicación o un código de recuperación. Para desactivar TOTP se exige la contraseña actual y un código válido. Los códigos de recuperación pueden regenerarse desde la misma sección.

### Cuenta de usuario

En **Mi cuenta** cada usuario puede cambiar su contraseña, cambiar su correo y eliminar su propia cuenta. Las tres acciones exigen la contraseña actual. Con SMTP activo, el cambio de correo envía un código al nuevo correo y la dirección anterior sigue funcionando hasta confirmarlo; sin SMTP el cambio es inmediato y el correo queda sin verificar. Al cambiar la contraseña se cierran todas las sesiones.

Al eliminar la cuenta se borran la cuenta, los trackers vinculados, las credenciales OAuth, la URL privada, las notificaciones, el estado de sincronización, la actividad, las sesiones, el TOTP y los registros de entrega locales; no se modifica el historial de los proveedores. El administrador no puede eliminar su propia cuenta desde la web ni cambiar su correo desde **Mi cuenta**: `ADMIN_EMAIL` se gestiona en el servidor y las bajas de otras cuentas se hacen en **Administrar usuarios**.

La conexión usa PKCE S256 y un `state` de un solo uso ligado a la sesión del navegador; el callback exige una sesión iniciada. Para revocar el acceso, elimina el usuario en **Administrar usuarios**: se borran su sesión, sus tokens OAuth y su manifest. En este modo no se cargan los perfiles headless del entorno. Protege la interfaz con HTTPS y limita peticiones en el proxy, especialmente al abrir el registro o antes de exponer los endpoints de login. Las credenciales de proveedor, los tokens OAuth y los tokens de sesión/enlace se guardan en SQLite sin cifrado de aplicación (los tokens de sesión y enlace se guardan como hash): restringe el volumen y sus copias de seguridad. Si cambias de proveedor o funciones, actualiza el manifest en AIOStreams.

`PUBLIC_URL` debe coincidir con la dirección pública que usas en el navegador para que el callback OAuth vuelva al dominio correcto. El login y los botones aceptan también el mismo host de la petición y `X-Forwarded-Host`/`X-Forwarded-Proto` del proxy, por lo que un `403` previo por acceder por IP/localhost con otro `PUBLIC_URL` ya no bloquea el formulario; aun así, registra en cada proveedor el callback que indica la tabla con tu dominio real.

### Notificaciones de error

Cada usuario puede activar avisos en **Notificaciones** dentro de su panel. Canales disponibles:

- **Email:** usa el `SMTP_*` configurado en el servidor y el correo indicado en el formulario.
- **ntfy:** servidor o URL de ntfy y topic (por ejemplo `https://ntfy.sh` + `mi-tema`; también acepta una URL completa con el topic y el campo topic vacío) y token opcional en `Authorization: Bearer`.
- **Webhook JSON:** `POST` con `{"service":"AIOTracker","subject":"...","detail":"..."}` a la URL indicada.

El botón **Guardar y enviar prueba** guarda la configuración y envía una prueba a todos los canales activos (email, ntfy y webhook), mostrando si alguno falló. Cada canal tiene además su propio botón **Probar solo email/ntfy/webhook**. Se pueden activar o desactivar por separado los avisos de **lectura** (`pull`), **envío** (`push`) y **conexión/OAuth** (`auth`), y configurar el **intervalo mínimo entre avisos** (30–86400 segundos; por defecto 300).

Se envía un aviso cuando falla la lectura del historial (`pull`), el envío de un evento (`push`) o una conexión (`auth`, con aviso de recuperación cuando vuelve a funcionar), incluidos errores HTTP, de OAuth y timeouts. El aviso incluye tracker, operación y estado; nunca tokens ni cuerpos de petición.

En modo headless, configura los canales con `NOTIFY_EMAIL`, `NTFY_URL`, `NTFY_TOPIC`, `NTFY_TOKEN` y `NOTIFY_WEBHOOK`; los tipos y el intervalo con `NOTIFY_PULL`, `NOTIFY_PUSH`, `NOTIFY_AUTH` y `NOTIFY_MIN_INTERVAL_SECS`. `NOTIFY_EMAIL` requiere `SMTP_HOST` y `SMTP_FROM`; las URLs deben ser `http` o `https`.

### Salud y diagnóstico

`GET /healthz` (disponible en modo web y headless, sin autenticación) devuelve JSON con `status`, `version`, `sqlite` y `sqlite_version`. Comprueba la integridad básica de SQLite y responde `503` si falla. Los administradores ven además en **Administrar usuarios → Diagnóstico del servidor** la versión, la versión de SQLite, el resultado de `quick_check`, el tamaño de la base de datos y contadores de cuentas, sesiones, conexiones, notificaciones y actividad.

## Añadir directamente en AIOStreams

1. Publica el servicio tras un proxy HTTPS accesible **desde el servidor AIOStreams**. Su `localhost` no es el de tu máquina. Mantén las rutas y métodos GET y POST. Desactiva los registros de URL del proxy: la URL es una credencial con permisos de escritura.
2. En **Addons**, instala como addon personalizado la URL de la UI o `https://tracker.example.org/<MANIFEST_TOKEN>/manifest.json`. No incluyas las credenciales del proveedor en la URL.
3. En **Installed → Resources** habilita **Watch State**. En **AIOStreams app → Profiles → Trackers** selecciona el perfil y activa lectura y escritura. Guarda. Si cambias de proveedor o funciones, actualiza el manifest. La instancia debe permitir `WATCH_STATE_PULL_ENABLED` y `WATCH_STATE_REPORT_ENABLED`.
4. Comprueba **Favourites** y **Activity** tras la sincronización. AIOStreams puede reutilizar la respuesta 300 s. No instales dos trackers sobre la misma cuenta si ambos registran reproducciones.

### Diagnóstico

- Consulta `GET /healthz` para comprobar que el proceso y SQLite están sanos. Un `404` en `/` es normal en headless. Comprueba `GET /<token>/manifest.json` y `GET /<token>/watch_state/pull.json` en privado. `401/403`: revisa permisos y caducidad, y que `PUBLIC_URL` o el host del proxy coincidan con la dirección desde la que envías el formulario; `429`: límite del proveedor; `502`: error remoto o formato inesperado. Una lectura fallida no devuelve una biblioteca vacía.
- **WeTrakr** limita las peticiones por usuario (1.000 GET/día en cuenta gratuita; 60 escrituras/minuto) y la clave de desarrollo a 2.000 peticiones diarias para toda la app. AIOTracker consulta `GET /sync/last_activities`, cachea el snapshot y solo vuelve a leer las secciones que cambiaron. Si WeTrakr responde `429`, respeta `Retry-After`/`X-Quota-Reset`, evita seguir llamando durante el bloqueo y puede servir la última copia completa si no ha quedado invalidada por una escritura. Para varios usuarios o una biblioteca grande conviene solicitar a WeTrakr una clave de producción.
- **Orden de los envíos:** para cada cuenta, proveedor, contenido y tipo de cambio, SQLite guarda la última hora confirmada (`at` en segundos) junto con el recibo de entrega. Un envío anterior se confirma sin repetir la llamada; a igual hora se respeta el orden de llegada. Los favoritos afectan a la serie completa; las valoraciones, el historial y el progreso distinguen episodios. Una pausa antigua no reabre una reproducción finalizada. No se guarda como referencia una fecha adelantada más de cinco minutos. Esta protección empieza con los nuevos envíos: no resuelve cambios externos sin una fecha comparable.
- **Lecturas simultáneas:** los `pull` que coinciden para la misma conexión comparten una lectura. Si se confirma una escritura durante esa lectura, se vuelve a consultar antes de responder, dentro del plazo original. En Trakt y MDBList, si solo cambia `paused_at`, se actualiza el progreso sin descargar de nuevo las demás listas. Los cambios desconocidos fuerzan la lectura completa.
- **Peticiones y eventos:** los eventos que llegan desde AIOStreams (`push`) se escriben inmediatamente en el proveedor e invalidan su caché. En cada `pull`, Trakt, WeTrakr, Simkl y MDBList consultan primero su endpoint ligero de actividades (`/sync/last_activities` o `/sync/activities`): si nada cambió responden desde caché sin volver a descargar las listas; si cambió, recargan solo lo necesario (WeTrakr/Simkl) o el snapshot del proveedor. Los proveedores no ofrecen webhooks generales para cambios externos de historial, así que esos cambios se detectan en la siguiente lectura que pide AIOStreams; no hay una caché ciega de varias horas. El botón **Sync** de Inicio fuerza una actualización del proveedor seleccionado y, si el servidor tiene `AIOSTREAMS_URL` y `AIOSTREAMS_AUTH` configurados, lanza en AIOStreams las tareas `playback-handoff-delivery` y `watch-state-pull` para sincronizar ambos lados inmediatamente.
- Se admiten IMDb y, como alternativa, TMDB y TVDB. Sin conversión de numeración absoluta de anime ni de IDs internos del proveedor. Los episodios necesitan temporada y número. Los títulos sin ID compatible pueden no aparecer.
- El pull incluye identificadores de vistos y hasta 500 elementos recientes con fecha o progreso. Se devuelven siempre los bloques completos aunque AIOStreams envíe `since`, para que una edición local omitida durante su ventana anti-eco pueda importarse en el siguiente pull. Simkl pide todas las temporadas al iniciar (`include_all_episodes=yes`), mantiene el estado en memoria y después usa `date_from`, cambios de valoraciones y conciliación de bajas por ID según [su guía](https://api.simkl.org/guides/sync). Reiniciar o reconfigurar obliga a repetir la carga inicial. Los demás vuelven a leer las listas paginadas. Las bibliotecas grandes pueden superar el tiempo de espera del cliente. Para reanudar en un perfil nuevo AIOStreams necesita la duración o posición absoluta. AIOTracker las envía si el proveedor informa de la duración; en su ausencia el porcentaje por sí solo puede no aparecer. No se anuncian eventos masivos, descartes ni sesiones en directo. Se deduplican entregas correctas por URL e ID durante siete días.

## Verificación

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo test --lib -- --nocapture  # imprime cuatro respuestas sintéticas
```

Pruebas locales: login por correo y contraseña (Argon2id, política de contraseña, límites de intentos, CSRF, cookies HttpOnly/SameSite/Secure y cabeceras de seguridad), alta directa sin SMTP con insignia de correo sin verificar, alta/verificación/recuperación mediante un servidor SMTP simulado, invitaciones y revocación, autorización y renovación OAuth simuladas para los cuatro servicios, rechazo de cookies incorrectas y callbacks reutilizados, rotación concurrente, recuperación desde SQLite, reintento tras 401, salud OAuth y avisos de recuperación, estado de sincronización, historial de actividad con retención, sesiones activas, TOTP con códigos de recuperación de un solo uso, passkeys WebAuthn (ES256/EdDSA y verificación de firma/attestation), notificaciones por tipo y por canal, `/healthz`, diagnóstico de administrador, servidores HTTP simulados para los cuatro proveedores (incluido un 429), rutas HTTP del addon, SQLite, permisos y ejecución headless. Las cuatro respuestas sintéticas pasaron `PlaybackStateSchema` de [AIOStreams 02fe7e4](https://github.com/Viren070/AIOStreams/blob/02fe7e49b8d917934e3c99035c3d3bfc8977ee1d/packages/core/src/watch-state/handoff/pull.ts#L44-L102). El [servidor de la app](https://github.com/Viren070/AIOStreams/blob/02fe7e49b8d917934e3c99035c3d3bfc8977ee1d/packages/server/src/routes/jellyfin/web.ts#L171-L206) separa los contadores de historial de las sesiones activas. Referencia funcional: [Nuvio TV y su integración de Trakt](https://github.com/NuvioMedia/NuvioTV/blob/6e98d46d8eb6b6ab3b857574a066866f67b7d6d4/app/src/main/java/com/nuvio/tv/data/remote/api/TraktApi.kt). [Mediciones del contenedor](BENCHMARK.md).

### Prueba de importación nativa sin credenciales

`tests/aiostreams.cjs` ejecuta la lógica real `importState`, el repositorio `WatchStateRepository` y su consulta `historyCounts` sobre SQLite en memoria. Comprueba favoritos, episodios, progreso y notas de los cuatro servicios, y la sustitución de un favorito y eliminación de un visto y una nota en dos pulls sucesivos de Simkl. Se simulan las API externas, la resolución de alias, la configuración y los servicios auxiliares; no se arranca la app gráfica. El test ejecuta código de la revisión indicada: usa un checkout de confianza. Node 24, TypeScript y Zod solo se necesitan para esta prueba, no para el servidor.

```sh
mkdir -p .research
git clone https://github.com/Viren070/AIOStreams.git .research/aio
git -C .research/aio checkout 02fe7e49b8d917934e3c99035c3d3bfc8977ee1d
npm install --prefix .research --ignore-scripts typescript@5 zod@4
cargo test --locked --lib -- --nocapture > .research/fixtures
NODE_PATH="$PWD/.research/node_modules" node tests/aiostreams.cjs .research/aio < .research/fixtures
```

**Pendiente con cuentas reales:** comprobar consentimiento OAuth, redirección y primera renovación con cada proveedor. Después, usar un perfil de prueba, añadir un pendiente, ver un episodio y pausar otro a mitad. Verificar título en Favourites, fecha y contadores en Activity y porcentaje en Continue Watching. Después añadir un favorito, marcar visto y valorar desde la app; comprobar los cambios en el proveedor y que una segunda sincronización no duplique reproducciones. No se ha ejecutado una sesión real de AIOStreams ni se han validado permisos, cuotas o respuestas de cuentas privadas.
