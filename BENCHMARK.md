# Medición de AIOTracker

Linux amd64, Podman 6.2.1 (comando `docker`), Rust 1.100.1, compilación release, SQLite vacía, modo headless. Una petición al manifest, sin consultar cuentas externas. Se verificó también un HTTP 200 con el volumen y el sistema de archivos de solo lectura de Compose.

| Medida | Resultado local |
|---|---:|
| Imagen sin comprimir | 9 245 445 bytes |
| RSS del proceso tras leer el manifest | 7 044 KiB |
| CPU acumulada al iniciar / cinco segundos después | 6,232 ms / 6,232 ms |

No se observó incremento de CPU durante esos cinco segundos. El promedio desde el arranque bajó de 0,56 % a 0,10 %. RSS incluye bibliotecas y páginas compartidas; no equivale a la memoria atribuida al contenedor. No extrapolar a una sincronización grande: el proceso mantiene el snapshot en memoria y Simkl conserva una copia entre consultas.

En la UI, un login correcto con Argon2id elevó el RSS a unos 27 MiB (memoria del contenedor ~21 MiB) porque Argon2 reserva 19 MiB por verificación; hay como máximo dos verificaciones simultáneas.

```sh
docker build -t localhost/aiotracker:local .
docker image inspect localhost/aiotracker:local --format '{{.Size}}'
key=$(openssl rand -hex 32)
docker run --rm -d --name aiotracker-bench -p 127.0.0.1:18873:8080 \
  -e PRIMARY_TRACKER=mdblist -e MDBLIST_API_KEY=fake -e MANIFEST_TOKEN="$key" localhost/aiotracker:local
sleep 1
curl -fsS -o /dev/null -w '%{http_code}\n' "http://127.0.0.1:18873/$key/manifest.json"
docker top aiotracker-bench pid rss time args
docker stats --no-stream aiotracker-bench
sleep 5
docker stats --no-stream aiotracker-bench
docker stop aiotracker-bench
```

## Pull de una biblioteca grande

`cargo test --locked --release --test large_pull -- --nocapture` mide la mediana de 11 peticiones HTTP locales con el mismo cliente. El proveedor de prueba devuelve 10 000 entradas por bloque (vistos, favoritos, valoraciones y puntos de reproducción). Se mide hasta recibir el último byte, sin contar la deserialización del cliente. El test comprueba los tres bloques completos, la versión y los 500 puntos más recientes en orden, sin imponer un tiempo fijo al CI.

En Linux amd64 con Rust 1.100.1, la mediana pasó de 32,66 ms (base `3e459c4`) a 21,34 ms tras eliminar la conversión intermedia del snapshot completo a `Value` y consolidar la ordenación. No mide la latencia de las API externas ni el rendimiento de SQLite en producción.

## Cobertura de líneas

Con `cargo-llvm-cov` y `llvm-tools-preview` instalados:

```sh
# Rust de producción, incluidos handlers HTTP y autenticación.
cargo llvm-cov --locked --all-targets --summary-only --ignore-filename-regex 'tests?\.rs$|/registry/|/tests/'
# Mismos perfiles, núcleo sin src/web.rs ni src/web/.
cargo llvm-cov report --summary-only --ignore-filename-regex 'tests?\.rs$|/registry/|/tests/|/web(\.rs|/)' --fail-under-lines 95
```

La cobertura no representa todos los escenarios de fallo. Por ejemplo, si el proveedor procesa una escritura pero no llega su respuesta, no hay una transacción distribuida que permita distinguirla de un fallo anterior a la escritura. La deduplicación local protege entregas confirmadas durante siete días en una sola instancia.
