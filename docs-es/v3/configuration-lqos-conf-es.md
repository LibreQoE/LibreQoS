# Referencia de Configuración: `lqos.conf`

**Versión: LibreQoS v3.** Referencia operativa completa de
`/etc/libreqos/lqos.conf`. Cada sección está verificada contra
`src/src/rust/lqos_config/src/etc/v15/` en `origin/develop` `90f5d45ac`.

```{note}
En v3 el archivo principal de configuración es **`/etc/libreqos/lqos.conf`**. El
plano de control ignora cualquier `/etc/lqos.conf` antiguo de v2, pero
`bridge_rs` aún consulta `/etc/lqos.conf` como respaldo para tasas raíz y
`[tuning]` si faltan en el archivo canónico. Elimine `/etc/lqos.conf` tras
migrar para evitar que queden valores obsoletos activos.
```

## Reglas de análisis: secciones estrictas vs. tolerantes

- **`[dataplane]` es estricta (`deny_unknown_fields`):** Una clave desconocida
  o mal escrita en `[dataplane]` provoca un error fatal y detiene el arranque.
- **El resto de secciones de `lqos.conf` son tolerantes:** Las claves retiradas
  de v2 se ignoran para que las configuraciones actualizadas sigan cargando.

## Claves de nivel superior (`etc/v15/top_config.rs`)

| Clave | Propósito | Valor predeterminado / Notas |
|---|---|---|
| `version` | Versión del esquema de configuración | `"1.5"` (gestionado por LibreQoS) |
| `lqos_directory` | Directorio con `network.json`, `ShapedDevices.csv`, `libreqos_network.json` y `.keys/` | `"/opt/libreqos/src"` |
| `state_directory` | Ruta opcional para el estado persistente | Por defecto `/opt/libreqos/state` |
| `node_id` / `node_name` | Identificador y nombre visible del nodo | Configurado en el asistente; usado por Insight |
| `webserver_listen` | Dirección de escucha de la WebUI y `/api/v3` | `"0.0.0.0:9123"` (HTTP sin cifrar); use `"[::]:9123"` en hosts solo IPv6; Caddy la mueve a `"127.0.0.1:9123"` |
| `ui_language` | Idioma predeterminado del marco de la WebUI | `"en"`, `"es"` o `"pt-BR"` (opcional; si se omite usa el encabezado del navegador y luego `"en"`) |
| `qoo_profile_id` | Perfil de Quality of Outcome | Opcional |
| `rtt_thresholds` | `{ green_ms, yellow_ms, red_ms }` | Umbrales de color de RTT opcionales |
| `packet_capture_time` | Duración predeterminada de captura (segundos) | Campo obligatorio (sin valor predeterminado; omitirlo provoca error de análisis) |

## `[dataplane]` — Tasas raíz del enlace (`etc/v15/dataplane.rs`, **estricta**)

| Clave | Tipo | Propósito |
|---|---|---|
| `download_mbps` | decimal (Mbps) | Capacidad raíz de descarga (acepta decimales, p. ej. `12.5`). Fuente única leída por `lqosd` y `bridge_rs`. |
| `upload_mbps` | decimal (Mbps) | Capacidad raíz de subida (acepta decimales). |

```toml
[dataplane]
download_mbps = 10000
upload_mbps = 10000
```

```{warning}
**Nota de dimensionamiento de workers:** Aunque `bridge_rs` lee las tasas raíz
desde `[dataplane]`, `lqos_setup ports-plan` actualmente calcula el número de
workers usando `[queues] downlink_bandwidth_mbps` / `uplink_bandwidth_mbps`.
Mantenga ambos pares de valores alineados al cambiar la capacidad del enlace.
```

## `[queues]` — Modo de cola, SQM y workers (`etc/v15/queues.rs`)

| Clave | Propósito | Valor predeterminado / Notas |
|---|---|---|
| `default_sqm` | SQM predeterminado para circuitos sin `sqm_override` | `"cake diffserv4"` |
| `queue_mode` | `"shape"` u `"observe"` (solo plano de control) | `"shape"` — para cambiar el bridge en ejecución, defina `bridge.conf.queue_mode` o `LIBREQOS_DPDK_QUEUE_MODE` y reinicie `libreqos-bridge` (véase [Modos de cola, SQM y CakeCore](queue-modes-and-sqm-es.md)) |
| `downlink_bandwidth_mbps` / `uplink_bandwidth_mbps` | Tasas raíz de respaldo (también leídas por `ports-plan`) | Mantener alineadas con `[dataplane]` |
| `generated_pn_download_mbps` / `generated_pn_upload_mbps` | Tasas por defecto para nodos padre autogenerados | Usado por integraciones |
| `workers` | Número fijo opcional de núcleos worker DPDK | Sin definir = cálculo automático en `lqos_setup` antes de la primera activación |
| `override_available_queues` | Anulación opcional del recuento de colas CAKE/placement (no colas físicas de NIC) | Dejar sin definir salvo indicación de soporte |
| `use_binpacking` | Preferencia de empaquetado en workers | Opcional |

## `[bridge]` — Bridge de dos puertos y multi-cable transparente (`etc/v15/bridge.rs`)

Para un bridge estándar de dos puertos, `[bridge]` define `to_internet` y
`to_network`. Para despliegues con paso transparente de LAG / LACP (`1..=8`
pares WAN↔LAN en un solo nodo NUMA), defina `[[bridge.wires]]`:

```toml
[bridge]
# Los campos clásicos siguen siendo válidos; para multi-cable use [[bridge.wires]]:
[[bridge.wires]]
to_internet = "ens1f0"
to_network = "ens1f1"

[[bridge.wires]]
to_internet = "ens2f0"
to_network = "ens2f1"
```

Cada entrada puede indicar un nombre de interfaz Linux (que `lqos_setup`
resuelve a su PCI BDF antes de vincular a DPDK) o directamente un PCI BDF (por
ejemplo `"0000:01:00.0"`). Todas las interfaces deben ser distintas y residir
en el mismo nodo NUMA. Cuando `[[bridge.wires]]` está presente, tiene prioridad
sobre `to_internet`/`to_network` (y `lqos_setup tui` conserva la lista
`[[bridge.wires]]`, por lo que los cambios en el par único desde la TUI no
tienen efecto mientras `[[bridge.wires]]` siga configurado). Consulte
[Despliegue en Red](network-deployment-es.md) para las reglas de cableado
multi-cable, NUMA, dimensionamiento de workers y LACP/BFD.

## Otras secciones activas en `lqos.conf`

| Sección | Fuente (`etc/v15/`) | Propósito |
|---|---|---|
| `[bridge]` / `[dataplane_bridge]` / `[single_interface]` | `bridge.rs`, `dataplane_bridge.rs` | Bridge de dos puertos, multi-cable transparente (`[[bridge.wires]]`) o modo *on-a-stick* (gestionado por `lqos_setup`). |
| `[power]` | `power.rs` | Perfil de energía de CPU (`balanced`, `performance`, `eco`) aplicado por `libreqos-power` al arranque. Véase [Perfil de energía](power-es.md). |
| `[ip_ranges]` | `ip_ranges.rs` | `ignore_subnets` y `allow_subnets` para controlar qué tráfico se rastrea y moldea. |
| `[flows]` | `flows.rs` | `do_not_track_subnets` y exportador NetFlow v5/v9 (`flow_timeout_seconds` está retirado/ignorado). |
| `[local_api]` | `local_api.rs` | Ajustes locales de `/api/v3` y claves API. |
| `[long_term_stats]` | `long_term_stats.rs` | Envío a LibreQoS Insight y clave de licencia. |
| `[radius_accounting]` / `[dynamic_circuits]` | `radius_accounting.rs`, `dynamic_circuits.rs` | Receptor de contabilidad RADIUS y circuitos dinámicos. Véase [RADIUS](radius-es.md). |
| `[stormguard]` | `stormguard.rs` | Controlador de capacidad adaptativa dentro de `lqosd` (`enabled = false`, `dry_run = true` por defecto). |
| `[topology]` | `topology.rs` | Fuente activa de topología (`ShapedDevices`, `LibreQoS network` o integración CRM). |
| `[integration_common]` + bloques CRM | `integration_common.rs`, `*_integration.rs` | Intervalo común (`queue_refresh_interval_mins`) y ajustes de UISP/Splynx/Sonar/Powercode/VISP/Netzur/ISPBox/WISPGate. Véase [Integraciones](integrations-es.md). |
| `[maintenance_window]` / `[ap_polling]` / `[mikrotik_ipv6]` | `maintenance_window.rs`, `ap_polling.rs`, `mikrotik_ipv6.rs` | Ventanas de mantenimiento, sondeo SNMP de APs y sincronización IPv6 MikroTik. |
| `[tuning]` | `tuning.rs` | Ajustes de NIC Linux — **aplican únicamente a la NIC de gestión**, no a los puertos DPDK. |

## Claves retiradas de v2 y alias

| Clave | Estado en v3 |
|---|---|
| `fast_queues_fq_codel`, `queue_check_period_ms`, `circuit_fallback_persist` | **Retiradas (ignoradas)** |
| Bloque `[treeguard]` | **Retirado (ignorado)** |
| `queue_auto_virtualize_threshold_mbps`, `queue_visibility_policy` | **Retiradas (ignoradas)** — los árboles profundos son nativos en v3 |
| `monitor_only` | **Alias** → `[queues] queue_mode` |
| `placement_budget_mbps` | **Alias** → `worker_capacity_mbps` |
| `compile_mode = "full2"` | **Alias** → `"full"` |
| `uisp_reporting_interval_seconds` | Migrado automáticamente a `integration_common.queue_refresh_interval_mins` |

## Verificar la configuración

```bash
sudo lqosd --print-seam-state
journalctl -u libreqos-lqosd -n 50 --no-pager
```

---

*Verificado en `origin/develop` `90f5d45ac`.*
