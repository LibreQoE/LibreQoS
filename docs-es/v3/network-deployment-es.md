# Despliegue en Red

**Versión: LibreQoS v3.** Dónde ubicar LibreQoS v3 en una red ISP, cómo
cablearlo en línea o *on-a-stick*, y cómo maneja cada encapsulación de tráfico.

## Dónde ubicar LibreQoS v3

Coloque LibreQoS v3 **en línea en Capa 2** entre su router de borde / CGNAT /
BNG y su red de distribución de abonados — **en un punto donde las direcciones
IP individuales de los abonados sean visibles**.

```{mermaid}
flowchart LR
    ISP["Tránsito / Peering"] --> EDGE["Router de Borde / CGNAT"]
    EDGE -- "IPs pre-NAT de abonados" --> LQOS["LibreQoS v3\n(Bridge DPDK transparente L2)"]
    LQOS --> DIST["Switch de Distribución / Core"]
    DIST --> WISP["Torres / APs / OLTs"]
    WISP --> SUB["Abonados"]
```

**Regla crítica de ubicación:** Coloque LibreQoS v3 **del lado de los abonados
(pre-NAT) respecto al CGNAT** siempre que sea posible. Si LibreQoS solo ve IPs
públicas post-NAT compartidas, varios abonados colapsarán en un único flujo sin
mapeo individual.

## Topologías de despliegue

### 1. Bridge en línea de dos puertos (Recomendado)

Dos puertos NIC DPDK dedicados al dataplane (`to_internet` y `to_network`) más
una **tercera NIC separada de gestión** para SSH, WebUI (`:9123` / Caddy
`:443`), consultas al CRM e Insight.

- `lqos_setup` vincula directamente ambas NICs de dataplane a DPDK, por lo que
  dejan de aparecer en `ip link`.
- Ninguna NIC de dataplane puede tener dirección IP de gestión, bridge Linux,
  bond, subinterfaz VLAN ni macvlan.
- Mantenga el tráfico de gestión completamente fuera de banda para que un
  reinicio del dataplane nunca corte el acceso administrativo.

### 2. On-a-Stick (Troncal VLAN en una sola interfaz)

Cuando solo dispone de una NIC DPDK de alta velocidad, un único puerto DPDK
transporta **dos VLANs separadas** (una hacia Internet y otra hacia abonados)
sobre un enlace troncal 802.1Q hacia su switch o router.

```{mermaid}
flowchart LR
    RTR["Router Core"] -- "VLAN 100 (lado Internet)" --> SW["Switch L2"]
    SW -- "Troncal 802.1Q\n(VLAN 100 + VLAN 200)" --> LQOS["LibreQoS v3\n(1 NIC DPDK, On-a-Stick)"]
    SW -- "VLAN 200 (lado Abonados)" --> DIST["Distribución / Acceso"]
```

- Requiere **una** NIC DPDK soportada (más una NIC de gestión separada).
- El rendimiento efectivo del puerto físico se divide a la mitad respecto a un
  bridge de dos puertos porque cada paquete cruza el mismo enlace físico dos
  veces (entrada en una VLAN, salida en la otra).
- Configure el modo *on-a-stick* y sus dos VLAN IDs en `sudo lqos_setup tui`.

### 3. Bridge transparente multi-cable (*Multi-Wire* / paso transparente de LAG y LACP)

Cuando su router de borde y su switch de distribución están conectados mediante
un LAG de varios enlaces (de 2 a 8 enlaces, por ejemplo `2×10G`, `4×10G` o
`2×100G`), LibreQoS v3 puede ubicarse en línea como **1 a 8 cables
transparentes** (`[[bridge.wires]]` en `lqos.conf`).

```{mermaid}
flowchart LR
    RTR["Router de Borde\n(LAG LACP)"] -- "Cable 0 (WAN)" --> LQOS["LibreQoS v3\n(Bridge transparente multi-cable\n1 planificador compartido / dir)"]
    RTR -- "Cable 1 (WAN)" --> LQOS
    LQOS -- "Cable 0 (LAN)" --> SW["Switch de Distribución\n(LAG LACP)"]
    LQOS -- "Cable 1 (LAN)" --> SW
```

Cada puerto físico WAN está emparejado 1:1 con su socio LAN: cada trama que
entra por un cable sale únicamente por su socio, igual que un cable de parcheo.
Su router y su switch ejecutan LACP (802.3ad) de extremo a extremo **a través**
de LibreQoS — LibreQoS no termina LACP ni crea bonds Linux, mientras un único
planificador compartido por dirección moldea cada circuito de abonado a través
de todos los cables.

**Reglas operativas para multi-cable:**

- **Simetría:** Pase **todos** los miembros activos de un LAG o grupo ECMP a
  través de LibreQoS. Si dispone de enlaces directos de bypass entre routers
  alrededor de LibreQoS, configúrelos como **respaldo / mayor métrica** (mayor
  costo OSPF, menor preferencia local BGP o LACP en espera) para que el 100 %
  del tráfico normal pase por LibreQoS y el bypass solo se active ante falla o
  mantenimiento.
- **Detección rápida de fallas (BFD / LACP rápido):** Configure **BFD** (en
  cables enrutados OSPF/BGP) o **LACP rápido** (1 segundo, en LAGs L2) de
  extremo a extremo en cada cable en lugar de depender solo del enlace físico.
  Si un extremo pierde enlace, LibreQoS descarta las tramas dirigidas al socio
  caído (contabilizadas en `wire_down_drops`) y nunca las redirige a otro cable.
- **MTU uniforme:** Todos los puertos de todos los cables deben compartir el
  mismo MTU en ambos lados.
- **Un solo nodo NUMA (v1) y BIOS:** Los `2×N` puertos NIC de dataplane deben
  residir en el **mismo nodo NUMA** (`lqos_preflight`, `lqos_setup` y
  `bridge_rs` rechazan despliegues multi-cable que crucen nodos NUMA en v1). En
  servidores de un solo socket AMD EPYC / Intel Xeon, configure **`NPS=1`** /
  **`Sub-NUMA Clustering = Disabled`** en BIOS para mantener todas las ranuras
  PCIe en el nodo NUMA 0; en servidores de doble socket, instale las NICs de
  dataplane en ranuras cableadas al mismo socket de CPU.
- **Dimensionamiento de workers y colas de hardware:** Cada worker sondea los
  `N` puertos por dirección (1 ráfaga por ciclo) y el número de workers activos
  está limitado por el mínimo de colas RX de hardware por puerto
  (`rx_queue_count`). Dimensione `[queues] workers` y las colas NIC según el
  rendimiento agregado total de todos los cables.
- **Allmulticast y nota para laboratorios VM / bridges Linux:** En NICs DPDK
  físicas, el modo multi-cable (`2..=8` cables) activa `allmulticast`
  automáticamente para reenviar tramas LACP (`01:80:c2:00:00:02`); el modo de
  un solo cable (2 puertos clásico) mantiene filtrado promiscuo y depende de
  que el PMD entregue protocolos lentos en modo promiscuo. En laboratorios
  virtuales con NICs virtio detrás de bridges Linux del hipervisor, asegúrese
  de que el bridge reenvíe las tramas 802.3ad en lugar de absorberlas.

## Comportamiento ante encapsulaciones y protocolos

| Protocolo / Función | Comportamiento en v3 | Notas operativas |
|---|---|---|
| **IPv4 e IPv6 (dual-stack)** | **Soportado** | La coincidencia por prefijo más largo (LPM) clasifica IPv4 e IPv6 en el mismo circuito de abonado. |
| **VLANs 802.1Q** | **Soportado** | Reenvío transparente en modo de dos puertos y multi-cable; separa las piernas en modo *on-a-stick*. |
| **PPPoE (con RADIUS)** | **Soportado** | Ubique LibreQoS donde las IPs de abonado sean visibles (consulte [Contabilidad RADIUS y circuitos dinámicos](radius-es.md) para ubicación de BNG y notas de MTU). |
| **VXLAN (UDP 4789) / Geneve (UDP 6081)** | **Soportado (opcional)** | Clasifica por `(VNI, IP interna del abonado)` mediante `libreqos_network.json` (`vxlan+ip`) cuando `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1`. |
| **CGNAT** | **Ubicar pre-NAT** | LibreQoS debe ver la dirección pre-NAT del abonado (por ejemplo `100.64.0.0/10`) para asociarla a su circuito. |
| **802.1ad QinQ (doble etiqueta)** | **Pass-through por defecto; clasificable vía `libreqos_network`** | El disector de paquetes analiza pilas VLAN/QinQ y `libreqos_network` soporta modos de coincidencia `vlan`; en caso contrario las tramas pasan de forma transparente. |
| **MPLS** | **Pass-through por defecto; clasificable vía `libreqos_network`** | El disector de paquetes analiza etiquetas MPLS y `libreqos_network` soporta modos de coincidencia `mpls`; para shaping IP LPM estándar sin reglas MPLS, ubique LibreQoS fuera del núcleo MPLS. |
| **Agregación de enlaces (LACP / LAG)** | **Paso transparente vía Multi-Wire (`1..=8` cables); bonds Linux rechazados** | No cree interfaces Linux `bond0` en los puertos DPDK. Configure `[[bridge.wires]]` en `lqos.conf` para que cada miembro del LAG cruce su propio cable WAN↔LAN mientras LACP funciona de extremo a extremo entre su router y su switch. |

## Lista de verificación de MTU y cableado

- **MTU coherente:** Asegúrese de que los puertos del switch/router a ambos
  lados de LibreQoS admitan el MTU requerido por su red (1500 estándar, o
  1508–1600+ si transporta PPPoE o VXLAN).
- **Evite funciones L2 en conflicto:** No vincule interfaces Linux `bond0` a
  DPDK (use Bridge transparente multi-cable para LAGs). Si usa STP para una
  ruta de bypass alrededor del equipo, consulte
  [Alta Disponibilidad y Rutas de Bypass](high-availability-es.md).
- **Plano de gestión separado:** Mantenga SSH, WebUI, NTP, DNS y CRM/RADIUS en
  la NIC de gestión dedicada.
- **Validación inicial:** Antes de activar el shaping puede validar el enlace y
  el mapeo de IPs en modo `observe` — consulte
  [Modos de cola, SQM y CakeCore](queue-modes-and-sqm-es.md) (recordando que
  `observe` no ofrece protección AQM/latencia mientras está activo).

---

*Verificado en `origin/develop` `90f5d45ac`.*
