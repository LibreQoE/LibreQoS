# Limitaciones conocidas

**Versión: LibreQoS v3.** Límites visibles para el operador en la versión
actual.

- **Colas hoja: SQM configurado, CAKE estático y asignación dinámica son
  independientes.**
  - **SQM configurado:** La cola de cada circuito proviene de `sqm_override` o
    de `[queues] default_sqm` en `lqos.conf` (por defecto `cake diffserv4`). Un
    valor `cake…` asigna una hoja CAKE. `fq_codel` no tiene implementación en
    el dataplane v3: un `sqm_override` por circuito de `fq_codel` se reescribe
    a `cake` antes de compilar, y un `default_sqm = "fq_codel"` de v2 se migra
    a `cake` (con respaldo). `none` u otro valor no CAKE asigna una hoja FIFO.
  - **CAKE estático (CakeCore):** Cuando todos los circuitos resuelven a CAKE,
    todas las hojas ejecutan CAKE todo el tiempo (comportamiento por defecto).
  - **Árboles mixtos o vacíos:** Si los circuitos resuelven a distintos tipos,
    el bridge aplica una sola cola uniforme definida por
    `LIBREQOS_DPDK_LEAF_QDISC` (por defecto `codel`) y registra una advertencia.
  - **Dynamic CAKE está desactivado por defecto**
    (`LIBREQOS_DPDK_DYNAMIC_CAKE=1` para activarlo). Aplica solo a árboles
    100 % CAKE arrancados desde una transacción.
- **LibreQoS v3 es exclusivamente DPDK (AF_XDP no está soportado).** El
  dataplane v3 requiere DPDK en una NIC PCI soportada o virtio moderno
  (`net_virtio`). Si una NIC no tiene PMD DPDK, `lqos_setup` puede mostrar un
  aviso sobre una ruta de compatibilidad inacabada (`AF_XDP` / `af_packet`); no
  está soportada y no debe usarse en producción.
- **Número de workers:** Para enlaces superiores a 1.070 Mbps, el instalador
  elige `workers = min(núcleos − 2, colas NIC, max(techo moldeado, ceil(enlace / 250)))`.
  Anúlelo con `[queues] workers` en `lqos.conf` antes de la primera activación.
- **Cambiar el número de workers tras activar:** En un host en ejecución,
  `lqos_setup ports-plan --wan <WAN_BDF> --lan <LAN_BDF> --queues N` puede
  fallar con `NIC queue count undetectable`. No edite manualmente
  `/etc/libreqos/bridge.env.d/50-ports.conf`; contacte con soporte si necesita
  otro recuento.
- **`bridge.env` es transitorio:** Los ajustes migran hacia `lqos.conf` y
  `bridge.conf`; los archivos `50-*.conf` bajo `bridge.env.d/` son generados
  (los drop-ins propios van en `60-*.conf`).
- **El rendimiento depende del número de circuitos activos:** Cite siempre el
  rendimiento junto con el número de circuitos y el hardware.
- **Revertir a v2 requiere el repositorio v2:** Conserve `repo.libreqos.com` y
  `libreqos-archive-keyring.gpg` hasta no necesitar la reversión.
- **Troncales *on-a-stick*** usan una NIC de dataplane; un equipo en línea
  necesita dos NICs soportadas.
- **Seguimiento de IPs desconocidas (*Unknown IP*):** los hosts permanecen
  listados 300 s tras su última actividad; `clear` no hace nada en v3 y la
  columna de tasa muestra 0.
- **NetFlow v9:** los campos `TCP_FLAGS` y `DST_TOS` son siempre cero y flujos
  muy pequeños pueden omitirse.
- **Circuitos superiores a 4 Gbps repartidos entre workers:** los contadores
  superiores en `bridge_leaf_stats_*.json` muestran la porción de un worker;
  sume `worker_stats[].tx_bytes` para el total del circuito.
- **IDs superiores a 2^53** requieren la WebUI actual.
