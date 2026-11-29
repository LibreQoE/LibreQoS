# Instalar LibreQoS v3

**Versión: LibreQoS v3.** LibreQoS v3 combina el dataplane DPDK con el plano de
control `lqosd`. Elija la ruta adecuada para su host:

- **Instalación limpia:** un servidor nuevo con Ubuntu Server 26.04 (abajo).
- **Actualización:** un host que ya ejecuta v3 (abajo).
- **De v2.0 a v3:** un host v2 en producción. Véase
  [Actualizar de LibreQoS v2.0 a v3](upgrade-from-v2-es.md).

## Antes de empezar

Consulte [Requisitos del sistema](requirements-es.md) para el hardware. En
resumen:

- Ubuntu Server 26.04 LTS (recomendado) con root/sudo. 24.04 LTS sigue estando
  soportado.
- Dos NICs de dataplane soportadas, o una para un enlace troncal *on-a-stick*.
  Las NICs de dataplane no deben tener dirección IP ni bridge/bond/VLAN encima.
- Hugepages: `libreqos-hugepages-numa` reserva al menos 3072 × 2 MiB (6 GiB) en
  el nodo NUMA de la NIC de dataplane y escala según el número de circuitos. Si
  falla la reserva inicial, añada `default_hugepagesz=2M hugepages=3072` a la
  línea de comandos del kernel y reinicie.
- Proxmox/VM: use el dispositivo virtio moderno `1af4:1041` con
  `disable-legacy=on` en ambas NICs de dataplane.
- Si este host ejecutó v2 anteriormente, puede quedar un `/etc/lqos.conf`
  antiguo; elimínelo tras migrar para que el respaldo del bridge no lea tasas
  obsoletas.
- La instalación no necesita acceso a Internet más allá del repositorio apt de
  LibreQoS: las dependencias Python vienen dentro del paquete `libreqos`.

## Canales de publicación

El repositorio de LibreQoS v3 tiene tres canales (*apt suites*). Use `stable`
salvo que soporte de LibreQoS le pida probar una versión candidata.

| Canal | Contenido | Quién debe usarlo |
|---|---|---|
| `stable` | Versiones publicadas | Hosts de producción |
| `beta` | Candidatas previas a `stable` | Hosts de prueba y canario |
| `nightly` | Rama de desarrollo diaria | Solo desarrolladores de LibreQoS |

El canal es la palabra tras la URL en `/etc/apt/sources.list.d/libreqos.list`.

**Pasar un host v3 beta a `stable`:**

```bash
sudo sed -i 's# beta main# stable main#' /etc/apt/sources.list.d/libreqos.list
sudo apt-get update && sudo apt-get upgrade
```

## Instalación limpia

```bash
# 1. Agregar el repositorio de LibreQoS v3
curl -fsSL https://packages.libreqos.com/keys/libreqos-packages-keyring.gpg \
  | sudo tee /usr/share/keyrings/libreqos-packages-keyring.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/libreqos-packages-keyring.gpg] https://packages.libreqos.com stable main" \
  | sudo tee /etc/apt/sources.list.d/libreqos.list
sudo apt-get update

# 2. Comprobar el host (PASS / WARN / BLOCK; deténgase ante BLOCK)
sudo apt-get install -y libreqos-preflight && libreqos-v3-preflight

# 3. Instalar
sudo apt-get install -y libreqos libreqos-dataplane

# 4. Configuración inicial: NICs, tasas, usuarios y activación
sudo lqos_setup tui
```

`libreqos-dataplane` exige exactamente la misma versión de `libreqos`, por lo
que apt instala siempre un conjunto emparejado. Luego
{ref}`verifique la instalación <v3-verify-es>`.

### Recorrido inicial en `lqos_setup`

Dentro de `sudo lqos_setup tui`, complete estas pantallas en orden antes de
guardar:

1. **Modo de bridge / red:** Elija bridge en línea de dos puertos o troncal
   *on-a-stick* de una sola interfaz (con `lan_vlan` / `wan_vlan`).
2. **Interfaces:** Seleccione los puertos DPDK hacia Internet (`to_internet`) y
   hacia abonados (`to_network`). Nunca seleccione la NIC de administración.
3. **Tasas del enlace:** Introduzca la capacidad raíz de descarga y subida en
   Mbps.
4. **Rangos IP permitidos:** Confirme los prefijos IPv4/IPv6 de abonados.
5. **Usuarios:** Cree su cuenta administrativa inicial de Node Manager. (El
   HTTPS opcional con Caddy se configura después en la WebUI en
   **Configuration → SSL Setup**.)
6. **Guardar y activar:** Escribe `/etc/libreqos/lqos.conf`, genera
   `/etc/libreqos/bridge.env.d/50-ports.conf`, vincula las NICs a DPDK y
   arranca los servicios v3.

Subcomandos CLI útiles fuera de la TUI:

- `sudo lqos_setup ports-plan --wan <WAN_BDF> --lan <LAN_BDF> --dry-run` —
  previsualiza el plan de puertos y workers (p. ej. `0000:01:00.0`).
- `sudo lqos_setup bind-nics --unbind` — devuelve los puertos DPDK a sus
  drivers de kernel originales (detiene el shaping).
- `sudo lqos_setup power-apply --dry-run` — muestra el plan de perfil de
  energía de CPU.

### Ciclo de vida de paquetes y actualizaciones

- Actualice siempre `libreqos-preflight`, `libreqos` y `libreqos-dataplane`
  juntos en exactamente la misma versión.
- Desactive las actualizaciones automáticas desatendidas para paquetes
  `libreqos*` en shapers de producción para que los reinicios del dataplane
  solo ocurran en ventanas de mantenimiento con el tráfico drenado hacia su
  ruta de bypass.

(v3-verify-es)=
## Verificar

```bash
dpkg -l 'libreqos*' | grep ^ii
systemctl is-active libreqos-lqosd libreqos-scheduler libreqos-bridge
journalctl -u libreqos-bridge --since "-10 min" | grep FATAL
```

Espere la misma versión en los tres paquetes, `active` tres veces y ninguna
línea `FATAL`. El bridge puede reiniciarse una o dos veces durante su primera
activación; es normal mientras termine en `active`. Si falla, consulte
[Resolución de problemas](troubleshooting-es.md).

(v3-beta-upgrade-es)=
## Actualizar

```bash
sudo apt-get update && sudo apt-get upgrade
```

Los paquetes reinician los servicios automáticamente. Conserve sus archivos de
configuración editados si apt pregunta, y ejecute las
{ref}`mismas verificaciones <v3-verify-es>`.

Si apt informa que paquetes `libreqos` están retenidos (*kept back*),
instálelos explícitamente por nombre:

```bash
sudo apt-get install libreqos libreqos-dataplane libreqos-preflight
```

En el primer arranque tras una actualización, el bridge puede registrar
`section_validation=rejected:placement_budget` seguido de
`Placement ownership ACTIVE`. Esto indica reubicación de circuitos entre
workers, no un fallo.
