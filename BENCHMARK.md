# Medición de AIOTracker

Linux amd64, Podman 6.2.1 (comando `docker`), Rust 1.100.1, compilación release, SQLite vacía, modo headless. Una petición al manifest, sin consultar cuentas externas. Se verificó también un HTTP 200 con el volumen y el sistema de archivos de solo lectura de Compose.

| Medida | Resultado local |
|---|---:|
| Imagen sin comprimir | 8 445 189 bytes |
| RSS del proceso tras leer el manifest | 6 552 KiB |
| CPU acumulada al iniciar / cinco segundos después | 5,611 ms / 5,611 ms |

No se observó incremento de CPU durante esos cinco segundos. El promedio desde el arranque bajó de 0,51 % a 0,09 %. RSS incluye bibliotecas y páginas compartidas; no equivale a la memoria atribuida al contenedor. No extrapolar a una sincronización grande: el proceso mantiene el snapshot en memoria y Simkl conserva una copia entre consultas.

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
