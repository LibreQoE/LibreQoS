# Arquitectura de LibreQoS v3

**Versión: LibreQoS v3.** Cómo se integran el plano de datos (dataplane), el
plano de control y el planificador en v3.

LibreQoS v3 reemplaza la pila de kernel Linux de v2.0 (`tc` HTB/CAKE +
eBPF/XDP) por una separación limpia entre un **dataplane DPDK en espacio de
usuario** (`bridge_rs`) y un **plano de control** (`lqosd` +
`libreqos-scheduler`).

```{mermaid}
flowchart LR
    subgraph ControlPlane["Plano de Control (lqosd + libreqos-scheduler)"]
        CRM["CRM / NMS / RADIUS\no archivos de topología"] --> SCHED["libreqos-scheduler"]
        SCHED --> COMP["Compilador integrado de lqosd"]
        COMP --> UI["WebUI (:9123) y\nAPI Local (/api/v3)"]
        COMP --> INS["LibreQoS Insight /\nNetFlow v5 y v9"]
    end

    subgraph Dataplane["Dataplane DPDK (bridge_rs)"]
        WAN["NIC hacia Internet\n(puerto DPDK)"] <--> WK["Workers DPDK\n(HTB/DRR + CakeCore)"]
        WK <--> LAN["NIC hacia Abonados\n(puerto DPDK)"]
        LKG[("Last-Known-Good\nbridge_lkg.json")] -. "arranque / reinicio" .-> WK
    end

    COMP -- "Canal de control\n(transacciones de shaping)" --> WK
    WK -- "Socket de analítica\n(RTT, tasas y descartes por dirección)" --> COMP
```

## Componentes principales

| Componente | Paquete | Función |
|---|---|---|
| `bridge_rs` (`libreqos-bridge`) | `libreqos-dataplane` | Bridge DPDK de Capa 2 en espacio de usuario, clasificador de paquetes, planificador jerárquico HTB/DRR y AQM CakeCore. |
| `lqosd` (`libreqos-lqosd`) | `libreqos` | Plano de control, compilador de topología, WebUI Node Manager (`:9123`), API local (`/api/v3`), receptor de contabilidad RADIUS, StormGuard, exportador NetFlow v5/v9 y enlace con Insight. |
| `libreqos-scheduler` | `libreqos` | Ejecuta las integraciones CRM/NMS (incluido UISP) según programación y entrega la topología normalizada a `lqosd`. |
| `lqos_setup` | `libreqos` | Asistente TUI y CLI para vincular NICs a DPDK, planificar puertos, reservar hugepages y configurar parámetros iniciales. |
| `libreqos-power` | `libreqos` | Aplica al arranque el perfil de energía/frecuencia de CPU configurado. |

## Separación entre plano de datos y plano de control

Un principio clave de v3 es que **el reenvío y el shaping no dependen de que el
plano de control esté activo**:

- **Supervivencia ante caídas del plano de control:** Si `libreqos-lqosd` se
  detiene, falla o se reinicia, `libreqos-bridge` sigue reenviando y aplicando
  shaping con la última configuración aplicada.
- **Arranque con Last-Known-Good (LKG):** Cada transacción de shaping aceptada
  se guarda en `/var/lib/libreqos-bridge/bridge_lkg.json`. Tras un reinicio del
  servidor o del bridge, `libreqos-bridge` arranca aplicando shaping de
  inmediato desde el LKG sin esperar a que `lqosd` o el CRM sincronicen.
- **Coincidencia de versiones:** `libreqos`, `libreqos-preflight` y
  `libreqos-dataplane` deben instalarse siempre en exactamente la misma versión
  para mantener compatibles los canales de control y analítica.

## Shaping jerárquico y CakeCore

- **Árboles profundos nativos (sin nodos virtuales):** A diferencia de v2.0,
  `bridge_rs` ejecuta de forma nativa jerarquías profundas sitio → torre → AP →
  circuito entre los workers DPDK. Los nodos marcados como `virtual` en el
  `network.json` de v2 se moldean como sitios reales en v3.
- **DRR / HTB jerárquico:** Aplica tasas garantizadas (`commit`/`min`) y
  máximas (`ceil`/`max`) en cada nivel del árbol preservando el préstamo justo
  entre nodos hermanos.
- **CakeCore AQM:** Cada circuito moldeado ejecuta la implementación CAKE en
  espacio de usuario de LibreQoS (por defecto `cake diffserv4`) para aislamiento
  de flujos y baja latencia. Consulte
  [Modos de cola, SQM y CakeCore](queue-modes-and-sqm-es.md) para ver CAKE
  estático vs dinámico y el modo `observe`.
- **Ubicación en workers:** Al publicar un plan, el bridge reparte sitios y APs
  entre los núcleos worker de DPDK. El rebalanceo automático en vivo
  (*autobalancing*) está **desactivado por defecto**.

## Telemetría y observabilidad

- **Medición por dirección:** El bridge mide RTT TCP en vivo, retransmisiones,
  caudal y descartes por separado en descarga y subida, enviando instantáneas
  a `lqosd` por el socket de analítica.
- **Mapas de calor de 15 minutos:** Node Manager muestra valores exactos por
  minuto en una ventana deslizante de 15 minutos en lugar de medianas.
- **Visibilidad de tráfico no mapeado (Unknown IP):** El tráfico que no
  coincide con ningún circuito se reenvía sin shaping (best-effort) y aparece
  en la vista Unknown IP para detectar mapeos faltantes en el CRM.

---

*Verificado en `origin/develop` `90f5d45ac`.*
