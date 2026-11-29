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

## Comportamiento ante encapsulaciones y protocolos

| Protocolo / Función | Comportamiento en v3 | Notas operativas |
|---|---|---|
| **IPv4 e IPv6 (dual-stack)** | **Soportado** | La coincidencia por prefijo más largo (LPM) clasifica IPv4 e IPv6 en el mismo circuito de abonado. |
| **VLANs 802.1Q** | **Soportado** | Reenvío transparente en modo de dos puertos; separa las piernas en modo *on-a-stick*. |
| **PPPoE (con RADIUS)** | **Soportado** | Ubique LibreQoS donde las IPs de abonado sean visibles (consulte [Contabilidad RADIUS y circuitos dinámicos](radius-es.md) para ubicación de BNG y notas de MTU). |
| **VXLAN (UDP 4789) / Geneve (UDP 6081)** | **Soportado (opcional)** | Clasifica por `(VNI, IP interna del abonado)` mediante `libreqos_network.json` (`vxlan+ip`) cuando `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1`. |
| **CGNAT** | **Ubicar pre-NAT** | LibreQoS debe ver la dirección pre-NAT del abonado (por ejemplo `100.64.0.0/10`) para asociarla a su circuito. |
| **802.1ad QinQ (doble etiqueta)** | **Pass-through por defecto; clasificable vía `libreqos_network`** | El disector de paquetes analiza pilas VLAN/QinQ y `libreqos_network` soporta modos de coincidencia `vlan`; en caso contrario las tramas pasan de forma transparente. |
| **MPLS** | **Pass-through por defecto; clasificable vía `libreqos_network`** | El disector de paquetes analiza etiquetas MPLS y `libreqos_network` soporta modos de coincidencia `mpls`; para shaping IP LPM estándar sin reglas MPLS, ubique LibreQoS fuera del núcleo MPLS. |
| **Agregación de enlaces (LACP / bonds Linux)** | **Rechazado en puertos de dataplane** | `lqos_setup` rechaza interfaces en bond en los puertos DPDK. Use un enlace de mayor velocidad (25G/40G/100G) o HA/ECMP a nivel de enrutamiento. |

## Lista de verificación de MTU y cableado

- **MTU coherente:** Asegúrese de que los puertos del switch/router a ambos
  lados de LibreQoS admitan el MTU requerido por su red (1500 estándar, o
  1508–1600+ si transporta PPPoE o VXLAN).
- **Evite funciones L2 en conflicto:** No configure LACP en los puertos DPDK.
  Si usa STP para una ruta de bypass alrededor del equipo, consulte
  [Alta Disponibilidad y Rutas de Bypass](high-availability-es.md).
- **Plano de gestión separado:** Mantenga SSH, WebUI, NTP, DNS y CRM/RADIUS en
  la NIC de gestión dedicada.
- **Validación inicial:** Antes de activar el shaping puede validar el enlace y
  el mapeo de IPs en modo `observe` — consulte
  [Modos de cola, SQM y CakeCore](queue-modes-and-sqm-es.md) (recordando que
  `observe` no ofrece protección AQM/latencia mientras está activo).

---

*Verificado en `origin/develop` `90f5d45ac`.*
