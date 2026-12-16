# Entradas de Topología y Abonados

**Versión: LibreQoS v3.** Dónde lee LibreQoS v3 la jerarquía de red y los
circuitos de abonados, y cómo elegir entre archivos clásicos, integraciones CRM
y `libreqos_network.json`.

```{important}
Los archivos de topología y abonados residen en **`lqos_directory`** (por
defecto **`/opt/libreqos/src`**), **no** en `/etc/libreqos/`.
```

## Elegir la fuente de topología

Configure la fuente activa en la WebUI en **Configuration → Data Sources** (o
en `[topology]` dentro de `/etc/libreqos/lqos.conf`):

| Fuente | Archivos (`lqos_directory`) | Ideal para |
|---|---|---|
| **Integración CRM/NMS incluida** | `<state_directory>/topology/topology_import.json` generado por `libreqos-scheduler` | ISPs que usan UISP, Splynx, Sonar, Powercode, VISP, Netzur, ISPBox o WISPGate. Véase [Integraciones](integrations-es.md). |
| **Archivos clásicos (`network.json` + `ShapedDevices.csv`)** | `/opt/libreqos/src/network.json` + `/opt/libreqos/src/ShapedDevices.csv` | Scripts propios de facturación/sincronización con clasificación IPv4/IPv6 LPM. |
| **LibreQoS Network (`libreqos_network.json`)** | `/opt/libreqos/src/libreqos_network.json` | Despliegues VXLAN/MDU con coincidencia `vxlan+ip` `(VNI, IP interna)`. |

Al seleccionar **LibreQoS network**, los editores de `ShapedDevices.csv` y
`network.json` quedan bloqueados para evitar conflictos entre fuentes.

## `network.json` (Jerarquía)

Define el árbol de sitios, torres, backhauls y APs con límites de descarga y
subida en Mbps:

```json
{
  "Tower_North": {
    "downloadBandwidthMbps": 1000,
    "uploadBandwidthMbps": 1000,
    "children": {
      "AP_North_Sector1": {
        "downloadBandwidthMbps": 400,
        "uploadBandwidthMbps": 150
      }
    }
  }
}
```

- **Sin nodos virtuales en v3:** Cualquier nodo con `"virtual": true` de v2.0
  se moldea como un sitio real en v3. `bridge_rs` ejecuta árboles profundos de
  forma nativa.
- Mantenga los nombres de sitio/AP coherentes con la columna `Parent Node` de
  `ShapedDevices.csv`.

## `ShapedDevices.csv` (Abonados)

Lista cada circuito de abonado, su nodo padre, direcciones/prefijos IPv4 e IPv6
y tasas mínimas y máximas en Mbps:

```text
Circuit ID,Circuit Name,Device ID,Device Name,Parent Node,Parent Node ID,Anchor Node ID,MAC,IPv4,IPv6,Download Min Mbps,Upload Min Mbps,Download Max Mbps,Upload Max Mbps,Comment,sqm
cust-101,Jane Doe,cpe-101,CPE 101,AP_North_Sector1,,,00:11:22:33:44:55,100.64.1.10/32,2001:db8:1::/56,25,10,100,25,Residencial 100M,
```

- **Dual-stack:** Un circuito con prefijos IPv4 e IPv6 comparte una sola cola y
  un solo plan.
- **SQM por circuito (`sqm`):** Déjelo vacío para heredar `[queues] default_sqm`
  (`cake diffserv4`), o indique un valor específico (véase
  [Modos de cola, SQM y CakeCore](queue-modes-and-sqm-es.md)).
- **Identidad RADIUS:** Para circuitos PPPoE o DHCP-RADIUS, coloque el nombre
  de usuario o la MAC en la columna `MAC` (véase [RADIUS](radius-es.md)).

## `libreqos_network.json` (Circuitos de túnel)

Utilizado en despliegues VXLAN/Geneve donde las IPs de abonado se reutilizan
entre MDUs o VNIs:

- El modo de coincidencia es `vxlan+ip` (`schema_version: 2`), combinando
  `(VNI, IP interna)`.
- Requiere `LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1` en un archivo drop-in bajo
  `/etc/libreqos/bridge.env.d/` (desactivado por defecto).
- **`tunnel_circuits.json` está retirado** y ya no se lee. Use
  `/opt/libreqos/src/bin/lqos_convert_tunnel_circuits` para migrar.

## Actualizaciones atómicas seguras (scripts propios)

Cuando automatice la escritura de `network.json`, `ShapedDevices.csv` o
`libreqos_network.json`:

1. Escriba primero en un archivo temporal en el **mismo directorio**
   (`/opt/libreqos/src/`).
2. Renómbrelo atómicamente (`mv`) sobre el archivo destino. Nunca trunque ni
   edite el archivo en sitio mientras `lqosd` lo supervisa.
3. Verifique la aceptación en los registros:
   ```bash
   journalctl -u libreqos-lqosd -n 50 --no-pager
   ```
   Un archivo rechazado se descarta por completo y el último plan válido
   permanece activo.

---

*Verificado en `origin/develop` `90f5d45ac`.*
