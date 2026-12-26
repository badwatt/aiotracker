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
| [wetrakr](https://api.wetrakr.com/) | `WETRAKR_CLIENT_ID`, `WETRAKR_ACCESS_TOKEN` | `planning`; cambiar de estado puede mover un título entre listas. Valoraciones 0–10. |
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

Registra una aplicación en cada proveedor que quieras utilizar. No compartas secretos ni tokens en el chat. Configura `<SERVICIO>_CLIENT_ID` y, si tu aplicación es confidencial, `<SERVICIO>_CLIENT_SECRET` en `.env`. Usa los prefijos en mayúsculas de `.env.example`.

| Proveedor | Callback que debes registrar para la UI (sustituye el dominio) | Tipo de acceso |
|---|---|---|
| [Trakt](https://app.trakt.tv/settings/apps) | `https://tracker.example.org/oauth/callback/trakt` | OAuth con PKCE |
| [WeTrakr](https://api.wetrakr.com/) | `https://tracker.example.org/oauth/callback/wetrakr` | OAuth con PKCE |
| [Simkl](https://api.simkl.org/api-reference/auth-v2) | `https://tracker.example.org/oauth/callback/simkl` | OAuth **V2**, `media:read media:write` |
| [MDBList](https://api.mdblist.com/docs/authentication/) | `https://tracker.example.org/oauth/callback/mdblist` | OAuth `write`, distinto de la API key |

**Headless sin navegador en el servidor:** proporciona `<SERVICIO>_REFRESH_TOKEN` emitido para ese cliente y, opcionalmente, `<SERVICIO>_ACCESS_TOKEN`. Con Trakt añade `OAUTH_REDIRECT_URI` con el valor usado al obtener el permiso inicial. MDBList usa Bearer en vez de `MDBLIST_API_KEY` si hay refresh token. El permiso inicial se obtiene fuera del servidor headless, que nunca publica callbacks. Sin access token se renueva en la primera petición. Si lo has suministrado sin fecha, el primer 401 inicia la renovación.

**En ambos modos**, cuando se conoce el vencimiento, la primera petición a menos de 60 segundos de caducar renueva el token. Un 401 permite un único reintento. No hay un proceso periódico. La rotación se guarda en SQLite, no se reescribe `.env`. Conserva el volumen y no modifiques los valores iniciales en cada arranque: una nueva pareja de tokens se interpreta como una conexión distinta. No compartas un refresh token entre instancias. Si se revoca o caduca el permiso, vuelve a autorizar. Para retirar permisos definitivamente revoca también la aplicación en el servicio externo.

## UI opcional y usuarios

En lugar de la configuración headless, establece estas variables y vuelve a ejecutar `docker compose up -d`:

```dotenv
WEB_UI_ENABLED=true
REGISTRATION_ENABLED=false
PUBLIC_URL=https://tracker.example.org
ADMIN_TOKEN=
```

Genera `ADMIN_TOKEN` con `openssl rand -hex 32`. Abre la raíz de `PUBLIC_URL`. En **Administrar usuarios**, crea una cuenta, incluso para ti. Entrega la clave personal por un canal privado: se muestra una sola vez. Los proveedores con `CLIENT_ID` aparecen en **Conectar con OAuth**. Cada usuario introduce su clave personal, selecciona servicio y opciones, continúa en el proveedor y concede el permiso en el mismo navegador en menos de diez minutos. La vuelta muestra su URL privada. También puede configurar un token manualmente. Guardar sustituye la configuración y conserva la URL. Para revocar el acceso elimina el usuario. En este modo no se cargan los perfiles headless del entorno.

Solo `REGISTRATION_ENABLED=true` permite altas públicas. OAuth requiere `PUBLIC_URL` en la raíz de un dominio HTTPS (HTTP solo en localhost), el encabezado `Origin` original y una cookie temporal `HttpOnly`, `SameSite=Lax`, `Secure` en HTTPS. Verifica el estado de un solo uso y PKCE S256. El administrador autoriza cada operación con su clave. Protege la interfaz con HTTPS y limita peticiones en el proxy, especialmente antes de abrir el registro. Las credenciales de proveedor y el token del manifest de la UI se guardan en SQLite sin cifrado de aplicación: restringe el volumen y sus copias de seguridad.

## Añadir directamente en AIOStreams

1. Publica el servicio tras un proxy HTTPS accesible **desde el servidor AIOStreams**. Su `localhost` no es el de tu máquina. Mantén las rutas y métodos GET y POST. Desactiva los registros de URL del proxy: la URL es una credencial con permisos de escritura.
2. En **Addons**, instala como addon personalizado la URL de la UI o `https://tracker.example.org/<MANIFEST_TOKEN>/manifest.json`. No incluyas las credenciales del proveedor en la URL.
3. En **Installed → Resources** habilita **Watch State**. En **AIOStreams app → Profiles → Trackers** selecciona el perfil y activa lectura y escritura. Guarda. Si cambias de proveedor o funciones, actualiza el manifest. La instancia debe permitir `WATCH_STATE_PULL_ENABLED` y `WATCH_STATE_REPORT_ENABLED`.
4. Comprueba **Favourites** y **Activity** tras la sincronización. AIOStreams puede reutilizar la respuesta 300 s. No instales dos trackers sobre la misma cuenta si ambos registran reproducciones.

### Diagnóstico

- Un `404` en `/` es normal en headless. Comprueba `GET /<token>/manifest.json` y `GET /<token>/watch_state/pull.json` en privado. `401/403`: revisa permisos y caducidad; `429`: límite del proveedor; `502`: error remoto o formato inesperado. Una lectura fallida no devuelve una biblioteca vacía.
- Se admiten IMDb y, como alternativa, TMDB y TVDB. Sin conversión de numeración absoluta de anime ni de IDs internos del proveedor. Los episodios necesitan temporada y número. Los títulos sin ID compatible pueden no aparecer.
- El pull incluye identificadores de vistos y hasta 500 elementos recientes con fecha o progreso. `since` evita reenviar bloques sin cambios. Simkl pide todas las temporadas al iniciar (`include_all_episodes=yes`), mantiene el estado en memoria y después usa `date_from`, cambios de valoraciones y conciliación de bajas por ID según [su guía](https://api.simkl.org/guides/sync). Reiniciar o reconfigurar obliga a repetir la carga inicial. Los demás vuelven a leer las listas paginadas. Las bibliotecas grandes pueden superar el tiempo de espera del cliente. Para reanudar en un perfil nuevo AIOStreams necesita la duración o posición absoluta. AIOTracker las envía si el proveedor informa de la duración; en su ausencia el porcentaje por sí solo puede no aparecer. No se anuncian eventos masivos, descartes ni sesiones en directo. Se deduplican entregas correctas por URL e ID durante siete días.

## Verificación

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo test --lib -- --nocapture  # imprime cuatro respuestas sintéticas
```

Pruebas locales: autorización y renovación OAuth simuladas para los cuatro servicios, rechazo de cookies incorrectas y callbacks reutilizados, rotación concurrente, recuperación desde SQLite, reintento tras 401, servidores HTTP simulados para los cuatro proveedores (incluido un 429), rutas HTTP del addon, SQLite, permisos y ejecución headless. Las cuatro respuestas sintéticas pasaron `PlaybackStateSchema` de [AIOStreams 02fe7e4](https://github.com/Viren070/AIOStreams/blob/02fe7e49b8d917934e3c99035c3d3bfc8977ee1d/packages/core/src/watch-state/handoff/pull.ts#L44-L102). El [servidor de la app](https://github.com/Viren070/AIOStreams/blob/02fe7e49b8d917934e3c99035c3d3bfc8977ee1d/packages/server/src/routes/jellyfin/web.ts#L171-L206) separa los contadores de historial de las sesiones activas. Referencia funcional: [Nuvio TV y su integración de Trakt](https://github.com/NuvioMedia/NuvioTV/blob/6e98d46d8eb6b6ab3b857574a066866f67b7d6d4/app/src/main/java/com/nuvio/tv/data/remote/api/TraktApi.kt). [Mediciones del contenedor](BENCHMARK.md).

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
