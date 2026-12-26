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
