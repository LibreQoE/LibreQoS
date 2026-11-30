# Configuración de Ejecución del Bridge: `bridge.conf` y `bridge.env`

**Versión: LibreQoS v3.** Cómo configurar el bridge DPDK (`bridge_rs`) de
forma segura, qué archivos puede editar y cuáles gestiona LibreQoS
automáticamente.

## Mapa de propiedad de archivos

| Ruta | ¿Editable por el operador? | Propósito |
|---|---|---|
| `/etc/libreqos/bridge.conf` | **Sí (JSON estricto)** | Configuración tipada (`RuntimeConfig`, `bridge_rs/src/config.rs`). Cualquier clave desconocida **impide el arranque** (`deny_unknown_fields`). |
| `/etc/libreqos/bridge.env` | **Sí** | Variables de entorno para `libreqos-bridge`. Edite este archivo; nunca edite directamente la unidad systemd. |
| `/etc/libreqos/bridge.env.d/50-ports.conf` | **No (generado)** | Gestionado por `lqos_setup ports-plan` (PCI BDFs, workers, colas). No lo edite manualmente. |
| `/etc/libreqos/bridge.env.d/60-*.conf` | **Sí (drop-ins propios)** | Archivos opcionales del operador (por ejemplo `60-tunnel.conf` para `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1`). |
| `/var/lib/libreqos-bridge/bridge_lkg.json` | **No (estado en ejecución)** | Último plan válido (LKG) usado al reiniciar. Haga copia antes de actualizar. |

## `/etc/libreqos/bridge.conf` (JSON tipado estricto)

`bridge.conf` se analiza con `deny_unknown_fields`: cualquier clave desconocida
o retirada detiene `libreqos-bridge` con `invalid runtime config … unknown field`.

Campos principales verificados en `rust/libreqos_dpdk/bridge_rs/src/config.rs` (`RuntimeConfig`):

| Campo | Tipo | Valor predeterminado / Notas |
|---|---|---|
| `schema_version` | entero | Versión de esquema requerida. |
| `interface_topology` | objeto | Topología de arranque `groups`, `stick` (`lan_vlan` / `wan_vlan`) o `wires` (`{"mode": "wires", "wires": [{"wan": "<bdf>", "lan": "<bdf>"}, ...]}`), gestionada por `lqos_setup`. |
| `queue_mode` | `"shape"` \| `"observe"` | Por defecto `"shape"`. Ajuste tipado autoritativo leído por `bridge_rs` (tiene prioridad sobre `LIBREQOS_DPDK_QUEUE_MODE`); requiere `systemctl restart libreqos-bridge`. |
| `tunnel_classification` | booleano | Por defecto `false`. Habilita coincidencia `vxlan+ip`. |
| `worker_utilization_interval_ms` | entero | Intervalo de resumen por worker en ms (`0` lo desactiva). |
| `circuit`, `circuit_commit`, `circuit_ceil`, `download_circuit`, `upload_circuit` | `{ bps \| kbps \| mbps }` | Límites tipados opcionales (debe definirse exactamente una unidad). |

```{warning}
**Claves retiradas en `bridge.conf`:** Elimine cualquier clave antigua
`circuit_capacity` o bloque `bandwidth` en `bridge.conf`. Las tasas raíz del
enlace pertenecen a `[dataplane]` en `/etc/libreqos/lqos.conf`.
```

## Variables frecuentes en `/etc/libreqos/bridge.env`

`bridge.env` es transitorio mientras los ajustes migran a `lqos.conf` y
`bridge.conf`:

| Variable | Por defecto | Propósito |
|---|---|---|
| `LIBREQOS_LKG_FILE` | `/var/lib/libreqos-bridge/bridge_lkg.json` | Ruta persistente del archivo LKG. **No** debe apuntar a `/run` (se borra al reiniciar). |
| `LIBREQOS_ANALYTICS_SOCKET` | Definido por el paquete | Socket Unix compartido entre `libreqos-bridge` y `libreqos-lqosd` para telemetría en vivo. |
| `LIBREQOS_DPDK_QUEUE_MODE` | `shape` | Modo de cola de respaldo del bridge (`shape` u `observe`) cuando `bridge.conf.queue_mode` no está definido; requiere reiniciar `libreqos-bridge`. |
| `LIBREQOS_DPDK_DYNAMIC_CAKE` | `0` (inactivo) | `1` en árboles 100 % CAKE para asignar CakeCore solo a circuitos activos (los inactivos usan FIFO). |
| `LIBREQOS_DPDK_PLACEMENT_AUTOBALANCE` | `0` (inactivo) | `1` solo si un worker permanece desbalanceado de forma sostenida; cada movimiento pausa brevemente los workers. |
| `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION` | `0` (inactivo) | `1` para activar clasificación `vxlan+ip` desde `libreqos_network.json`. |
| `LIBREQOS_DPDK_LEAF_QDISC` | `codel` | Cola uniforme de respaldo cuando un árbol mezcla tipos de SQM. |
| `LQOS_DPDK_WIRE_BDFS` | Generada (`50-ports.conf`) | Lista de pares PCI BDF multi-cable (`wan0/lan0,wan1/lan1,...`) generada por `lqos_setup` para vinculación, restauración, EAL y estado por cable. No editar manualmente. |

## Aplicar cambios y verificar

Los cambios en `bridge.conf` o `bridge.env` requieren reiniciar `libreqos-bridge`
(drene el tráfico hacia su ruta de bypass primero si es posible):

```bash
sudo systemctl restart libreqos-bridge
systemctl is-active libreqos-bridge
journalctl -u libreqos-bridge -n 50 --no-pager | grep -E "FATAL|ACTIVE|Placement"
lqosd --print-seam-state
```

---

*Verificado en `origin/develop` `90f5d45ac`.*
