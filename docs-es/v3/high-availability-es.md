# Alta Disponibilidad y Rutas de Bypass

**Versión: LibreQoS v3.** Cómo diseñar una ruta de bypass en red o un esquema
activo/respaldo alrededor de un nodo LibreQoS v3, y cómo se comporta v3 durante
reinicios de servicios y mantenimiento planificado.

```{important}
**Sin bypass óptico ni NICs con bypass por hardware:** LibreQoS v3 **no**
soporta switches de bypass óptico externos ni tarjetas NIC con bypass por
hardware. Para resiliencia ante fallos del servidor, cortes eléctricos o
reinicios de mantenimiento, configure una **ruta de bypass a nivel de red
alrededor del equipo LibreQoS** mediante OSPF, BGP o STP.
```

## Qué sobrevive localmente y qué requiere bypass en red

| Evento | Comportamiento local de LibreQoS v3 | ¿Requiere bypass en red? |
|---|---|---|
| Reinicio o caída de `libreqos-lqosd` | `libreqos-bridge` sigue reenviando y aplicando shaping con el último plan aplicado. | No |
| Caída de `libreqos-bridge` | `systemd` reinicia el bridge y reanuda el shaping desde `bridge_lkg.json` (breve corte durante el reinicio). | Opcional (reduce el impacto al tiempo de convergencia) |
| Actualización de kernel, reinicio, fallo eléctrico o de hardware | Los enlaces del dataplane caen mientras el host está apagado. | **Sí** — OSPF/BGP/STP desvía el tráfico alrededor del nodo |
| Cambio planificado de `queue_mode` o de puertos DPDK | El reinicio supervisado del bridge o cambio de puertos interrumpe el dataplane. | **Sí** — drene el tráfico primero hacia la ruta de respaldo |

## Arquitectura recomendada: Bypass activo / respaldo en red

Ubique LibreQoS v3 en la **ruta preferida (menor costo)** entre sus routers o
switches, y mantenga una **ruta paralela en espera** — ya sea un enlace directo
sin shaping o un segundo servidor LibreQoS v3 en respaldo — controlada por
enrutamiento dinámico (OSPF o BGP) o Spanning Tree (STP/RSTP).

```{mermaid}
flowchart LR
    R1["Router Core / Borde"]
    R2["Router / Switch de Distribución"]
    LQOS["LibreQoS v3 Principal\n(Preferida: costo OSPF 1)"]
    BK["Ruta de Respaldo\n(Bypass directo o LibreQoS v3 secundario\ncosto OSPF 100)"]

    R1 --- LQOS --- R2
    R1 -. "Fallo / Mantenimiento" .- BK -. "Fallo / Mantenimiento" .- R2
```

### Opción A: OSPF Activo / Respaldo (Recomendado en núcleos enrutados)

Ejecute OSPF (idealmente junto con **BFD** para detección sub-segundo) en ambas
rutas entre el router de borde y el de distribución:

- **Ruta principal (a través de LibreQoS v3):** `ip ospf cost 1` (preferida).
- **Ruta de respaldo (bypass directo o segundo LibreQoS v3):** `ip ospf cost 100`.

Comportamiento:
1. **Operación normal:** Todo el tráfico de abonados atraviesa el LibreQoS v3
   principal.
2. **Fallo:** Si el nodo principal se apaga, reinicia o deja de reenviar,
   BFD/OSPF derriba la adyacencia y converge automáticamente hacia la ruta de
   costo 100.
3. **Recuperación:** Una vez validado el nodo principal, OSPF restaura la ruta
   de costo 1 (o puede bajar el costo manualmente tras verificar el servicio).

### Opción B: BGP Activo / Respaldo

Si sus enlaces entre borde y distribución usan eBGP o iBGP, aplique la misma
preferencia determinista mediante **Local Preference** (salida) y **AS-path
prepending / MED** (entrada), combinados con BFD.

### Opción C: Bypass de Capa 2 con RSTP / MSTP

En despliegues puramente de Capa 2, puede instalar un enlace directo de bypass
entre el switch superior y el inferior con mayor costo de puerto STP para que
RSTP lo mantenga bloqueado en operación normal y lo desbloquee si cae la ruta a
través de LibreQoS.

- Pruebe siempre el tiempo de convergencia STP y el paso de BPDUs en una
  ventana de laboratorio antes de depender de conmutación L2 en producción.
- Cuando sea posible, prefiera **OSPF/BGP enrutado + BFD** sobre STP por su
  convergencia más rápida y drenaje de mantenimiento más predecible.

## Procedimiento de mantenimiento planificado

1. **Verifique la ruta de respaldo/bypass:** confirme que está activa,
   enrutable y con capacidad suficiente para el tráfico actual.
2. **Drene el tráfico fuera de LibreQoS v3** subiendo el costo OSPF de la ruta
   principal (por ejemplo `1 → 500`) o ajustando la preferencia BGP, y confirme
   que el tráfico pasó al respaldo.
3. **Realice el mantenimiento** (actualización de paquetes, reinicio,
   `lqos_setup`, etc.).
4. **Valide LibreQoS v3 antes de devolver el tráfico:**
   ```bash
   systemctl is-active libreqos-lqosd libreqos-scheduler libreqos-bridge
   lqosd --print-seam-state
   ```
5. **Restaure la preferencia de ruta** (`cost 1`) y verifique caudal, RTT y
   shaping en vivo en Node Manager.

## Supervivencia del plano de gestión

Coloque siempre la interfaz de gestión de LibreQoS en una **VLAN de gestión
fuera de banda o enrutada por separado** que no cruce el bridge DPDK. Si su
acceso SSH/WebUI atraviesa el bridge, cualquier parada del dataplane cortará la
gestión remota y requerirá consola física o IPMI/iLO.

## Lista de verificación de Alta Disponibilidad

- [ ] Ruta de bypass o respaldo (OSPF/BGP/STP) configurada y documentada.
- [ ] BFD (para OSPF/BGP) ajustado y probado en ventana de mantenimiento.
- [ ] Capacidad de la ruta de respaldo validada para horas pico.
- [ ] El acceso administrativo (SSH/WebUI/IPMI) sobrevive a una caída total del dataplane.
- [ ] Se realizan simulacros periódicos de conmutación y retorno (por ejemplo trimestrales).

---

*Verificado en `origin/develop` `90f5d45ac`.*
