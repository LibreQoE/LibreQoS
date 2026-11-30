# Operar LibreQoS v3

**Versión: LibreQoS v3.** Cómo comprobar, ajustar y dar soporte a un host v3 en
funcionamiento.

## Los servicios

| Unidad | Función | Arranque |
|---|---|---|
| `libreqos-hugepages-numa` | reserva hugepages de 2 MiB en el nodo NUMA de la NIC de dataplane (y pone a cero los demás), escalando desde 6 GiB con los circuitos | al arranque |
| `libreqos-setup` | comprobación única de hugepages y NICs | primero |
| `libreqos-lqosd` | plano de control, API local (`/api/v3`), WebUI | después de setup |
| `libreqos-bridge` | dataplane DPDK (shaping) | después de lqosd |
| `libreqos-scheduler` | integraciones (incluido UISP) | después de lqosd |
| `libreqos-power` | aplica el perfil de energía de CPU configurado | al arranque |

El paquete `libreqos` instala todas estas unidades excepto `libreqos-bridge`,
que proviene de `libreqos-dataplane`.

```bash
systemctl status libreqos-hugepages-numa libreqos-setup libreqos-lqosd libreqos-bridge libreqos-scheduler libreqos-power
```

Detener `lqosd` no detiene el shaping: el bridge conserva la última
configuración aplicada. Si el bridge falla, `systemd` lo reinicia y vuelve a
aplicar shaping desde su archivo *last-known-good* (LKG).

## Salud de la conexión con el bridge

```bash
lqosd --print-seam-state
```

Un estado saludable muestra el bridge conectado y los canales de control y
analítica activos. Los mismos datos se encuentran en
`/run/libreqos/seam_state.json`.

En despliegues **multi-cable transparente** (`[[bridge.wires]]`), el panel
**Puertos del plano de datos** de la WebUI muestra el rol de cada cable/lado,
el estado de enlace y el contador `wire_down_drops`, y la respuesta de salud /
API del bridge también expone `wire_index` y `partner_port_id`. Los incrementos
de `wire_down_drops` también se registran en `journalctl -u libreqos-bridge`
cuando un extremo pierde enlace mientras llega tráfico por su socio.

## Archivos que puede editar

- **`/etc/libreqos/lqos.conf`:** configuración principal (integraciones, colas,
  tasas `[dataplane]`, `[flows] do_not_track_subnets`, licencia).
- **`/etc/libreqos/bridge.env`:** variables de entorno del bridge. Edite este
  archivo, nunca la unidad systemd.
- **`/etc/libreqos/bridge.conf`:** configuración JSON tipada del bridge. Una
  clave desconocida impide arrancar el bridge.

No edite los archivos generados `50-*.conf` bajo `/etc/libreqos/bridge.env.d/`
(como `50-ports.conf`). Puede colocar drop-ins propios en
`/etc/libreqos/bridge.env.d/60-*.conf`.

El cambio del bridge entre modo `shape` y `observe` se controla mediante
`bridge.conf.queue_mode` o `LIBREQOS_DPDK_QUEUE_MODE` en
`/etc/libreqos/bridge.env` y requiere ejecutar manualmente
`sudo systemctl restart libreqos-bridge` (el modo se fija al arrancar el
bridge y la recarga del plano de control nunca reinicia el bridge). Consulte
[Modos de cola, SQM y CakeCore](queue-modes-and-sqm-es.md).

## Autobalanceo de CPU

El bridge distribuye sitios y APs entre sus workers al publicar la
configuración. El rebalanceo automático en ejecución (*autobalancing*) está
**desactivado por defecto**.

Actívelo únicamente si un worker permanece muy por encima de los demás durante
periodos prolongados en la vista CPU & Workers de la WebUI. Agregue esta línea
a `/etc/libreqos/bridge.env` y reinicie `libreqos-bridge`:

```bash
LIBREQOS_DPDK_PLACEMENT_AUTOBALANCE=1
```

Cada movimiento de rebalanceo pausa brevemente los workers; no lo active en un
host cuyos workers estén todos saturados (ese host necesita más CPU).

## WebUI y API

`lqosd` sirve el panel en el puerto `9123` y la API local (`/api/v3`). El marco
del panel puede mostrarse en inglés, español o portugués de Brasil; consulte
[Idioma de la interfaz web](node-manager-i18n-es.md). Si el panel aparece en
blanco mientras fluye tráfico, consulte
[Resolución de problemas](troubleshooting-es.md).

## Paquete de soporte

```bash
sudo libreqos-support-bundle [directorio_salida]
```

Recopila estado de servicios y journal, registros y estadísticas del bridge,
metadatos LKG, configuraciones, hugepages, enlaces, `lspci` y `dpdk-devbind`.
Es de solo lectura y no reinicia ningún servicio.

## Actualizar

Instale siempre `libreqos`, `libreqos-preflight` y `libreqos-dataplane` en la
misma versión vía apt; consulte la {ref}`actualización <v3-beta-upgrade-es>`.
Mezclar versiones del plano de control y del dataplane puede detener el shaping.
