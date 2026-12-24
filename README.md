# ovh-dns-updater-rust

Mantiene los registros `A` de OVH apuntando a tu IP pública. Es la versión ligera de
`ovh-dns-updater-ng`, pensada para correr en un router MikroTik (RB5009): un binario estático de
unos 3 MB que ocupa unos 4 MB de RAM y no escribe nada en disco.

- Varias cuentas de OVH, cada una con sus credenciales y su token.
- Interfaz web con estado e historial en vivo, la misma que la versión Node.
- Misma API y mismo formato de `local.yml` que la versión Node.
- Imágenes para `linux/arm64` y `linux/amd64`.

Solo actualiza registros `A` que ya existan: no crea registros ni zonas, y no gestiona IPv6.

## Instalación en MikroTik

Necesitas RouterOS 7 con el paquete `container` y acceso físico al router. La sintaxis es la del
[manual actual](https://manual.mikrotik.com/docs/containers/); en versiones antiguas cambian algunos
nombres (`mountlists`, `envlists`).

**1. Activa los contenedores.** Tienes 5 minutos para confirmarlo pulsando el botón de reset o
quitando y dando corriente. El router se reinicia.

```routeros
/system/device-mode/update container=yes
```

**2. Crea la red del contenedor.** Comprueba antes que `172.17.0.0/24` no se use ya en tu red.

```routeros
/interface/veth/add name=veth-ddns address=172.17.0.2/24 gateway=172.17.0.1
/ip/address/add address=172.17.0.1/24 interface=veth-ddns
/ip/firewall/nat/add chain=srcnat action=masquerade src-address=172.17.0.0/24
```

**3. Sube la configuración.** Parte de [`config/local.example.yml`](config/local.example.yml) y
guárdala como `local.yml`. RouterOS monta carpetas, no ficheros sueltos.

```text
sftp admin@192.168.88.1
sftp> mkdir ddns
sftp> put local.yml ddns/local.yml
```

**4. Crea el contenedor.**

```routeros
/container/mounts/add list=ddns src=ddns dst=/config mode=ro
/container/add remote-image=ghcr.io/sunek0/ovh-dns-updater-rust:latest name=ddns \
    interface=veth-ddns root-dir=ddns-root mountlists=ddns logging=yes start-on-boot=yes \
    restart-policy=on-failure memory-max=33554432
```

Cuando `/container/print` lo muestre parado (`S`), arráncalo:

```routeros
/container/start ddns
/log/print where topics~"container"
```

La interfaz queda en `http://172.17.0.2:3000` desde la LAN. No la publiques en la WAN.

### Actualizar

```routeros
/container/update ddns
```

Vuelve a descargar la imagen `latest`. Si prefieres decidir tú cuándo cambia, usa una versión concreta
(`:0.1.2`) en `remote-image`.

### Si algo falla

| Síntoma | Causa y solución |
| :--- | :--- |
| `there is no local.yml in /config` | El montaje no apunta a la carpeta donde subiste el fichero. |
| `Cannot read /config/local.yml: Permission denied` | El proceso usa el usuario 65532. Haz legible el fichero o pon `user=0:0` al contenedor. |
| `IP provider failed` justo tras arrancar | Normal si aún no hay WAN o NTP no ha puesto la hora. Reintenta a los 15 s, 30 s, 60 s... |
| Siempre falla la detección | Revisa la regla de `masquerade`, el DNS del router (`/ip/dns`) y la hora (`/system/clock`). |
| `No A record in OVH` | Crea antes el registro `A` en OVH. |

## Docker

```bash
docker run -d -p 3000:3000 --memory 32m \
  -v /ruta/a/la/carpeta:/config:ro ghcr.io/sunek0/ovh-dns-updater-rust:latest
```

La misma imagen está en Docker Hub como `suneko/ovh-dns-updater-rust`.

## Configuración

Los [valores por defecto](config/default.yaml) van dentro del binario. Encima se aplica
`/config/local.yml` (o `local.yaml`) y, por último, la variable `CONFIG_JSON`. Las secciones se
combinan clave a clave; las listas se sustituyen enteras. Una clave desconocida o un valor inválido
impide arrancar, con un mensaje que indica dónde está el error sin mostrar valores.

| Clave | Descripción | Por defecto |
| :--- | :--- | :--- |
| `server.port`, `server.host` | Dónde escucha | `3000`, `0.0.0.0` |
| `server.logLevel` | `trace`, `debug`, `info`, `warn`, `error`, `fatal` o `silent` | `info` |
| `server.trustProxy` | Usar `X-Forwarded-For`; solo detrás de un proxy de confianza | `false` |
| `security.apiKey` | Clave maestra: 32 caracteres o más | obligatoria |
| `security.allowLegacyGlobalAccountTokens` | Un token de cuenta sincroniza todas | `false` |
| `security.allowInsecureIpProviders` | Permitir proveedores de IP por `http://` | `false` |
| `scheduler.enabled`, `scheduler.interval` | Comprobación periódica, en segundos (mínimo 10) | `true`, `600` |
| `ondemand.enabled` | API bajo demanda | `true` |
| `ui.enabled` | Interfaz web y API de estado | `true` |
| `ui.historySize`, `ui.refreshSeconds` | Eventos en memoria y sondeo si falla SSE | `500`, `10` |
| `ipProviders` | URLs que devuelven la IP en texto | ipify, ifconfig.me, icanhazip |

De cada cuenta (`accounts`):

| Clave | Descripción |
| :--- | :--- |
| `id` | Nombre único |
| `enabled` | `true` por defecto |
| `token` | Opcional. Da acceso solo a esta cuenta en las rutas con token |
| `recordStrategy` | Si hay varios registros `A` con el mismo nombre: `all` los actualiza todos (por defecto), `single` solo el primero, `fail` ninguno |
| `credentials` | `endpoint` (`ovh-eu`, `ovh-ca`...), `appKey`, `appSecret`, `consumerKey` y `timeout` en ms (30000) |
| `domains` | Lista de `name` y `subdomains`. `@` es la raíz y `*` el comodín |

Las credenciales se crean en <https://api.ovh.com/createToken/> con estos permisos:
`GET /domain/zone/*`, `PUT /domain/zone/*` y `POST /domain/zone/*/refresh`.

Variables de entorno: `CONFIG_DIR` (por defecto `/config`), `CONFIG_JSON` y `LOG_FORMAT=json`. El log
normal es texto sin fecha, porque RouterOS y Docker ya la añaden.

## API

| Ruta | Autenticación | Qué hace |
| :--- | :--- | :--- |
| `GET /health` | — | Comprobación de vida |
| `GET /api/public-ip` | — | IP pública detectada |
| `GET /api/status` | clave maestra | Estado completo |
| `GET /api/events?limit=&offset=&account=&domain=&type=` | clave maestra | Historial |
| `GET /api/stream` | clave maestra | Lo mismo en vivo, por SSE |
| `POST /api/sync` | clave maestra | Sincroniza todas las cuentas |
| `POST /api/accounts/:id/sync` | clave maestra | Sincroniza una cuenta |
| `GET /api/:token/checkip` | en la ruta | Sincroniza con la IP detectada |
| `GET /api/:token/setip/:ip` | en la ruta | Sincroniza con esa IP |

La clave maestra va en `Authorization: Bearer <clave>`. En las rutas con `:token` vale la clave
maestra (todas las cuentas) o el token de una cuenta (solo esa). La IP de `setip` no se recuerda: la
siguiente comprobación periódica la sustituye.

Las rutas que sincronizan y `public-ip` admiten 10 peticiones por minuto e IP. Tras 10 intentos
fallidos de autenticación en un minuto, esa IP recibe `429` hasta que pase el minuto.

## Diferencias con la versión Node

- La configuración se lee de `/config`, y basta con montar la carpeta: no hace falta `default.yaml`.
- `NODE_CONFIG` pasa a llamarse `CONFIG_JSON`, y `HEALTHCHECK_URL` ya no existe.
- Si no consigue la IP pública, reintenta a los 15 s y va espaciando hasta el intervalo normal.
- Las firmas no dependen del reloj del sistema, que en un router puede estar mal al arrancar.
- Cuando falla la escritura de un registro, la interfaz muestra también el valor que sigue publicado.

## Desarrollo

```bash
cargo test
cargo clippy --all-targets -- -D warnings
CONFIG_DIR=config cargo run      # lee config/local.yml, que Git ignora
```

Para generar los binarios estáticos hace falta [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild):

```bash
cargo zigbuild --release --target aarch64-unknown-linux-musl
```

### Publicar una versión

El desarrollo va en `develop`, en GitLab. GitHub es un espejo de `main` y de los tags.

1. Sube la versión en `Cargo.toml` y lleva el cambio a `main`.
2. Crea el tag `vX.Y.Z` y súbelo a los dos sitios: `git push origin main vX.Y.Z` y
   `git push github main vX.Y.Z`.

| Dónde | Cuándo | Imagen |
| :--- | :--- | :--- |
| GitLab | cada cambio en `develop` | `<commit>` |
| GitLab | tag | `X.Y.Z` y `latest` |
| GitHub (`ghcr.io/sunek0/ovh-dns-updater-rust` y `suneko/ovh-dns-updater-rust` en Docker Hub) | tag | `X.Y.Z`, `X.Y` y `latest` |

Para subir a Docker Hub, el repositorio de GitHub necesita la variable `DOCKERHUB_USERNAME` y el
secreto `DOCKERHUB_TOKEN`, un token con permiso de lectura y escritura.

## Licencia

MIT
