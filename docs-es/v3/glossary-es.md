# Glosario

**Versión: LibreQoS v3.** Definiciones canónicas de los términos utilizados en
la documentación, la configuración y la interfaz Node Manager de LibreQoS v3.

## Términos de red y topología

- **Circuito (*Circuit*):** Unidad de servicio de un abonado (normalmente un
  cliente o domicilio) con tasas garantizadas (`min`/`commit`) y máximas
  (`max`/`ceil`) de descarga y subida, un nodo padre en la jerarquía y una o
  más direcciones IPv4/IPv6, prefijos CIDR o reglas VXLAN `(VNI, prefijo)`.
- **Dispositivo (*Device*):** Entrada de equipo dentro de un circuito (por
  ejemplo un CPE o bloque IP) listada en `ShapedDevices.csv` o importada desde
  un CRM.
- **Sitio / AP (Nodo padre):** Nodo en `network.json` o
  `libreqos_network.json` que agrupa sitios hijos, puntos de acceso o circuitos
  bajo un límite de capacidad compartido (torre, sector AP, backhaul o switch).
  En v3 no existen nodos virtuales: los árboles profundos se ejecutan de forma
  nativa.
- **Nodo ancla (*Anchor Node*):** Nodo padre de respaldo utilizado por los
  circuitos dinámicos de RADIUS cuando el nodo padre preferido no está presente.
- **On-a-Stick (Troncal de una sola interfaz):** Despliegue donde una única NIC
  DPDK transporta tanto la VLAN hacia Internet como la VLAN hacia abonados
  sobre un enlace troncal 802.1Q hacia un switch o router.
- **IP desconocida / Tráfico no mapeado (*Unknown IP*):** Tráfico que atraviesa
  el bridge cuya IP no coincide con ningún circuito configurado (y no está
  excluida por `do_not_track_subnets`). Se reenvía sin shaping y permanece
  visible durante 300 segundos tras su última actividad.

## Términos de shaping y dataplane

- **DPDK (Data Plane Development Kit):** Marco de procesamiento de paquetes en
  espacio de usuario utilizado por `bridge_rs` para evitar la pila de red del
  kernel Linux y lograr alto rendimiento con baja latencia.
- **Worker (Núcleo worker DPDK):** Núcleo de CPU dedicado a ejecutar el bucle
  de procesamiento de paquetes de `bridge_rs`. El instalador reserva 2 núcleos
  para el sistema operativo y el plano de control, y dimensiona los workers
  según núcleos físicos disponibles, colas de la NIC y velocidad del enlace.
- **Modo de cola (`shape` vs `observe`):** Controlado en `bridge_rs` mediante
  `bridge.conf.queue_mode` o `LIBREQOS_DPDK_QUEUE_MODE` (fijado al arrancar el
  bridge; requiere reiniciar `libreqos-bridge`). `shape` ejecuta HTB/DRR
  jerárquico + CakeCore; `observe` reenvía en modo FIFO simple con contadores
  por circuito y **sin** shaping ni protección AQM.
- **SQM (Smart Queue Management):** Gestión activa de colas más encolamiento
  justo aplicado por circuito para eliminar el *bufferbloat*.
- **CakeCore:** Implementación nativa de CAKE en espacio de usuario de LibreQoS
  v3 (por defecto `cake diffserv4`, con 4 niveles DiffServ y equidad por flujo).
- **Dynamic CAKE:** Modo opcional (`LIBREQOS_DPDK_DYNAMIC_CAKE=1` en árboles
  100 % CAKE) donde los circuitos inactivos usan una cola FIFO ligera y cambian
  a CakeCore al recibir tráfico.
- **Commit / Ceil (Min / Max):** Tasa garantizada (`min`) y techo máximo de
  ráfaga o préstamo (`max`) para un sitio, AP o circuito, en Mbps.

## Términos de operación y plano de control

- **Last-Known-Good (LKG):** Transacción de shaping guardada en
  `/var/lib/libreqos-bridge/bridge_lkg.json` que permite a `libreqos-bridge`
  reanudar el shaping de inmediato tras un reinicio antes de que `lqosd`
  reconecte.
- **Seam State:** Estado en vivo de los canales de control y analítica entre
  `lqosd` y `bridge_rs`, consultable con `lqosd --print-seam-state` o en
  `/run/libreqos/seam_state.json`.
- **Preflight (`libreqos-v3-preflight`):** Comprobación previa a la instalación
  o actualización que informa `PASS`, `WARN` o `BLOCK` para SO, NICs,
  hugepages, compilación de topología y licencia.
- **StormGuard:** Controlador de capacidad adaptativa integrado en `lqosd` que
  ajusta dinámicamente los límites de sitios/APs en enlaces de capacidad
  variable (como backhauls inalámbricos) cuando detecta congestión.
- **TCP RTT (Tiempo de ida y vuelta):** Latencia pasiva medida directamente del
  tráfico TCP real (por separado en descarga y subida), sin las distorsiones
  de pings ICMP sintéticos.
- **Retransmisiones TCP:** Porcentaje de paquetes TCP retransmitidos por
  dirección, útil junto al RTT para distinguir congestión o pérdidas en RF /
  última milla.
- **LibreQoS Insight:** Plataforma opcional de analítica histórica y multinodo
  que recibe telemetría de uno o varios nodos LibreQoS.

---

*Verificado en `origin/develop` `90f5d45ac`.*
