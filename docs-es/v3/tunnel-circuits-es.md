# Circuitos de túnel (VXLAN VNI + IP de abonado)

**Versión: LibreQoS v3.** Use circuitos de túnel cuando sus abonados se
encuentran detrás de túneles VXLAN y sus direcciones se reutilizan entre sitios
(MDUs), de modo que la IP por sí sola no identifica el circuito. LibreQoS
empareja cada paquete por su **VNI más la IP del abonado dentro del túnel**:

- Varios abonados pueden compartir un VNI, cada uno con sus propias IPs o CIDRs.
- Un abonado puede tener prefijos IPv4 e IPv6 compartiendo un circuito y plan.
- El mismo `/24` puede repetirse en distintos VNIs.

Los circuitos de túnel se escriben en **`libreqos_network.json`** con modo de
coincidencia **`vxlan+ip`**. Puede editarlos en la WebUI en
**Config → LibreQoS network**.

> `tunnel_circuits.json` (VNI + VLAN) está **retirado** y ya no se lee. Para
> migrar desde ese archivo, consulte
> {ref}`Migrar desde tunnel_circuits.json <v3-migrating-tunnel-circuits-es>`.

## Requisitos previos

- **El bridge debe ver el tráfico todavía encapsulado:** ubique el shaper entre
  los extremos del túnel y el núcleo, no tras la desencapsulación.
- **VXLAN estándar en UDP 4789** (también se analiza Geneve en UDP 6081). No se
  soportan encabezados de extensión VXLAN.
- **La IP del abonado es el primer encabezado IP dentro de la carga VXLAN**
  (dirección pre-NAT del cliente).
- **Fuente única de topología:** "LibreQoS network" bloquea los editores de
  `ShapedDevices.csv` y `network.json`.
- **Licencia para el total de circuitos:** sin licencia el bridge moldea hasta
  1.000 circuitos; el resto se reenvía sin shaping.

## 1. Activar la clasificación de túneles

Está **desactivada por defecto**. Mientras esté desactivada, los circuitos se
cargan pero no moldean tráfico y `lqosd` registra una advertencia.

```bash
echo 'LIBREQOS_DPDK_TUNNEL_CLASSIFICATION=1' | sudo tee /etc/libreqos/bridge.env.d/60-tunnel.conf
sudo systemctl restart libreqos-bridge
```

No edite `50-ports.conf`; lo gestiona `lqos_setup`.

## 2. Seleccionar la fuente de topología

En la WebUI, abra **Config → Integration** y elija **LibreQoS network** como
fuente de topología.

## 3. Escribir los circuitos

Use **Config → LibreQoS network** o escriba
`/opt/libreqos/src/libreqos_network.json` directamente:

```json
{
  "schema_version": 2,
  "match": { "mode": "vxlan+ip" },
  "topology": [ { "id": "demo-lab", "type": "site", "name": "Demo Lab" } ],
  "circuits": [
    { "id": "unit-1000", "parent": "demo-lab", "display_name": "Unit 1000",
      "plan": { "commit_down_mbps": 100, "commit_up_mbps": 20, "ceil_down_mbps": 100, "ceil_up_mbps": 20 },
      "match": { "vni": 14400, "prefixes": ["10.1.1.0/24", "2001:db8:100::/56"] } }
  ]
}
```

El archivo admite hasta 65.536 prefijos y 8 MiB. Dos prefijos en el **mismo**
VNI no pueden solaparse; el mismo prefijo en **distintos** VNIs sí es válido.

## 4. Entrega segura (cuando escribe el archivo usted mismo)

- **Escritura atómica:** escriba un archivo temporal en el mismo directorio y
  renómbrelo sobre `libreqos_network.json`. Nunca edite en sitio ni use enlaces
  simbólicos.
- **Envíe siempre el conjunto completo:** cualquier circuito omitido se elimina.

## 5. Comprobación

- El editor muestra **accepted** o el motivo del rechazo (un archivo rechazado
  se descarta íntegro y sigue activo el último válido).
- `journalctl -u libreqos-lqosd | grep -i libreqos_network` muestra el estado.

(v3-migrating-tunnel-circuits-es)=
## Migrar desde `tunnel_circuits.json`

1. Convierta el archivo antiguo:
   ```bash
   sudo /opt/libreqos/src/bin/lqos_convert_tunnel_circuits \
       /opt/libreqos/src/tunnel_circuits.json --out /tmp/libreqos_network.json
   ```
   La herramienta sale con estado `2` para recordarle añadir los prefijos
   (`match.prefixes`) a cada circuito.
2. Añada las IPs/CIDRs de cada abonado en `match.prefixes`.
3. Seleccione **LibreQoS network** como fuente de topología y guarde el archivo
   en `/opt/libreqos/src/libreqos_network.json`.
4. Elimine `/opt/libreqos/src/tunnel_circuits.json`.
