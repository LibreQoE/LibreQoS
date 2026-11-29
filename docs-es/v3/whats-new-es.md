# Novedades en LibreQoS v3

**Versión: LibreQoS v3.** Cambios visibles para el operador respecto a v2.0.

## El dataplane

- **Se elimina el dataplane de kernel.** Desaparece la pila `tc`/CAKE/HTB y
  eBPF/XDP de v2.0. Un bridge DPDK en espacio de usuario (`bridge_rs`) realiza
  el shaping y las NICs de dataplane se vinculan a DPDK en lugar de un bridge
  Linux.
- **`lqosd` arranca primero.** Actualiza el estado en disco al formato v3 y
  luego arranca el bridge. El bridge rechaza arrancar sobre estado residual de
  v2 antes que aplicar shaping incorrecto.
- **El shaping sobrevive a una caída del plano de control.** Si `lqosd` se
  detiene, el bridge mantiene el shaping con la última configuración aplicada.
- **Los reinicios arrancan moldeando.** Tras reiniciar el bridge o el servidor,
  el bridge aplica shaping de inmediato desde su archivo *last-known-good*
  (LKG) sin esperar a `lqosd`.

## El plano de control

- **`lqosd`** sirve la WebUI, la API del nodo en `/api/v3` y el enlace con el
  bridge. El servicio Flask `lqos_api` separado queda retirado.
- **El motor de actualización en Python queda retirado.** Un compilador
  integrado construye la configuración de shaping.
- **UISP** se ejecuta dentro de `libreqos-scheduler`; la unidad y temporizador
  independientes de UISP quedan retirados.

## Shaping y telemetría

- **Su ajuste de SQM sigue aplicando.** `[queues] default_sqm` (por defecto
  `cake diffserv4`, como en v2.0) y `sqm_override` por circuito eligen cada
  cola hoja. CAKE se ejecuta como CakeCore propio del bridge. `fq_codel` no
  tiene implementación en v3: las anulaciones por circuito con `fq_codel` se
  reescriben a `cake` y un `default_sqm = "fq_codel"` de v2 se migra a `cake`,
  mientras que `none` u otros valores no CAKE usan una cola hoja FIFO. Consulte
  [Limitaciones conocidas](known-limitations-es.md).
- **Dynamic CAKE está disponible pero desactivado por defecto.** Con
  `LIBREQOS_DPDK_DYNAMIC_CAKE=1` en un árbol 100 % CAKE, los circuitos
  inactivos usan una cola FIFO simple y cambian a CAKE al transportar tráfico.
  La capacidad depende entonces de cuántos circuitos ejecutan CAKE
  simultáneamente, no del total de abonados.
- **Vuelven el RTT, retransmisiones y contadores de paquetes por dirección** en
  flujos, hosts, mapa de calor y vistas en vivo.
- **Seguimiento de IPs desconocidas (*Unknown IP*)** muestra tráfico de hosts
  que no coinciden con ningún circuito. Véase
  [Limitaciones conocidas](known-limitations-es.md).
- **El mapa de calor** usa valores exactos por minuto en una ventana deslizante
  de 15 minutos en lugar de medianas. Los porcentajes de sitio y globales son
  relativos a la capacidad sumada de sus miembros.

## Configuración

- **`/etc/libreqos/lqos.conf`** es la configuración principal. Los archivos
  `network.json` y `ShapedDevices.csv` de v2 se siguen leyendo.
- **`/etc/libreqos/bridge.env`** y **`/etc/libreqos/bridge.conf`** contienen
  los ajustes del bridge; véase [Operar LibreQoS v3](operate-es.md).
- **Las claves retiradas** se ignoran: `fast_queues_fq_codel`,
  `queue_check_period_ms`, `circuit_fallback_persist`, el bloque `[treeguard]`
  y los ajustes de virtualización de nodos
  (`queue_auto_virtualize_threshold_mbps`, `queue_visibility_policy` y el
  interruptor "Virtual" del Mapa de Red). Las claves `[tuning]` aplican solo a
  la NIC de administración, no a los puertos DPDK.
- **Desaparecen los nodos virtuales.** Un nodo marcado `virtual` en
  `network.json` se moldea como un sitio real. El bridge soporta árboles
  profundos de forma nativa.
- **Vuelve `do_not_track_subnets`:** las IPs coincidentes se excluyen del
  seguimiento de flujos y RTT, incluido en Insight.
- **El intervalo de UISP** se migra automáticamente desde v2.

## Insight y APIs

Insight y la API local (`/api/v3`) son nativos de v3.
