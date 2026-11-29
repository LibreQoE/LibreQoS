# Modos de Cola, SQM y CakeCore

**Versión: LibreQoS v3.** Referencia canónica sobre los modos `shape` y
`observe`, las colas hoja CakeCore, las anulaciones de SQM por circuito y
Dynamic CAKE.

## 1. Modo de cola: `shape` vs. `observe`

### Qué hace
El modo de cola del bridge controla si el bridge DPDK (`bridge_rs`) aplica la
jerarquía de shaping y AQM (`shape`) o si actúa únicamente en modo de
observación pass-through (`observe`).

| Modo | HTB/DRR jerárquico | CakeCore AQM / Protección de latencia | Telemetría por circuito |
|---|---|---|---|
| **`shape` (por defecto)** | **Activo** | **Activo** | Activa |
| **`observe`** | **Inactivo** (pass-through FIFO simple) | **Inactivo** | Activa |

### Valor predeterminado
`shape`.

### Configuración
`bridge_rs` resuelve su modo de cola desde **`/etc/libreqos/bridge.conf`**
(`"queue_mode": "shape" | "observe"`) o mediante la variable
**`LIBREQOS_DPDK_QUEUE_MODE`** en `/etc/libreqos/bridge.env` (el campo tipado
en `bridge.conf` tiene prioridad cuando está definido).

```json
{
  "schema_version": 1,
  "queue_mode": "observe"
}
```

O en `/etc/libreqos/bridge.env`:

```bash
LIBREQOS_DPDK_QUEUE_MODE=observe
```

Luego reinicie el bridge manualmente para aplicar el cambio:

```bash
sudo systemctl restart libreqos-bridge
```

```{warning}
Definir `[queues] queue_mode` en `/etc/libreqos/lqos.conf` (o usar el selector
**Queue Mode** en la WebUI) solo actualiza la configuración del plano de
control: la ruta de recarga **nunca reinicia `libreqos-bridge`** ni escribe
`bridge.conf.queue_mode` o `LIBREQOS_DPDK_QUEUE_MODE`. Para cambiar realmente
el bridge en ejecución entre `shape` y `observe`, actualice `bridge.conf` o
`bridge.env` y reinicie `libreqos-bridge`.
```

### Recomendaciones de despliegue y advertencias
- **Limite el tiempo en modo `observe`:** Úselo solo brevemente al desplegar por
  primera vez para comprobar el paso de tráfico y el mapeo de IPs a circuitos.
  En modo `observe`, los abonados **no tienen límites de velocidad ni
  protección AQM contra bufferbloat**.
- **Requiere reinicio manual del bridge:** El modo de cola se fija al arrancar
  `libreqos-bridge`, no en caliente dentro del dataplane. Cambiar entre `shape`
  y `observe` requiere reiniciar `libreqos-bridge` y produce una breve
  interrupción del tráfico. Planifíquelo en ventana de mantenimiento o tras
  drenar el tráfico a su ruta de bypass.

### Verificación
```bash
lqosd --print-seam-state
journalctl -u libreqos-bridge -n 30 --no-pager
```

---

## 2. SQM configurado y CakeCore

### Qué hace
En modo `shape`, LibreQoS v3 moldea cada circuito mediante el árbol jerárquico
HTB/DRR y adjunta una cola hoja en espacio de usuario (**CakeCore**) para
equidad por flujo y gestión activa de colas.

### Valor predeterminado
`[queues] default_sqm = "cake diffserv4"` — 4 niveles DiffServ (Bulk, Best
Effort, Video, Voice) con aislamiento justo por flujo.

### Cómo se elige la cola hoja de cada circuito

1. **Anulación por circuito o valor global:** Cada circuito usa su
   `sqm_override` (columna `sqm` en `ShapedDevices.csv`, que acepta `cake`,
   `fq_codel`, `none` o pares direccionales como `cake/none`) o, si está vacío,
   `[queues] default_sqm` en `/etc/libreqos/lqos.conf` (donde se define
   `cake diffserv4`).
2. **Valores CAKE (`cake…`):** Seleccionan una cola hoja CakeCore.
3. **Tratamiento de `fq_codel`:** `fq_codel` no tiene implementación en el
   dataplane de v3.
   - Un `sqm_override` por circuito con `fq_codel` se reescribe automáticamente
     a `cake` antes de compilar (`shaped_device.rs`).
   - Un `[queues] default_sqm = "fq_codel"` heredado de v2 se migra a `cake`
     creando copia de seguridad.
4. **Valores no CAKE (`none` u otros):** Utilizan una cola hoja FIFO.
5. **Árboles mixtos o vacíos:** Todavía no se soporta mezclar distintos tipos
   de cola hoja por circuito en el mismo árbol. Si los circuitos resuelven a
   tipos diferentes, el bridge aplica una cola uniforme a todo el árbol según
   `LIBREQOS_DPDK_LEAF_QDISC` (por defecto `codel`) y registra una advertencia.

---

## 3. CAKE estático vs. Dynamic CAKE

### Qué hace
- **CAKE estático (por defecto):** Cuando todos los circuitos usan CAKE, cada
  hoja mantiene una instancia activa de CakeCore en todo momento.
- **Dynamic CAKE (opcional):** Los circuitos inactivos mantienen una cola FIFO
  ligera y pasan automáticamente a CakeCore cuando transportan tráfico. Así la
  capacidad depende de los circuitos **activos simultáneamente**, no del total
  provisionado.

### Valor predeterminado
**Inactivo** (`LIBREQOS_DPDK_DYNAMIC_CAKE=0`).

### Configuración (activación opcional)
Agregue esta línea a `/etc/libreqos/bridge.env` (o a un drop-in en
`/etc/libreqos/bridge.env.d/`) y reinicie `libreqos-bridge`:

```bash
LIBREQOS_DPDK_DYNAMIC_CAKE=1
```

### Advertencias
- Dynamic CAKE aplica **únicamente** a un árbol 100 % CAKE arrancado desde una
  transacción. En árboles mixtos, el bridge mantiene CAKE estático y registra
  una advertencia.

### Verificación
```bash
journalctl -u libreqos-bridge -n 50 --no-pager | grep -iE "cake|qdisc|queue_mode"
```
Confirme en Node Manager que los circuitos están siendo moldeados y que el RTT
TCP bajo carga permanece controlado.

---

*Verificado en `origin/develop` `90f5d45ac`.*
