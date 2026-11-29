# Documentación de LibreQoS v3

**Versión: LibreQoS v3.** Estas páginas cubren únicamente la versión v3. Para
la versión anterior, consulte la documentación archivada de LibreQoS v2.0 en el
[índice principal](../index.rst).

En v3 desaparece el datapath de kernel Linux (`tc`/eBPF) de v2.0. Un bridge DPDK
en espacio de usuario (`bridge_rs`) realiza el shaping, y `lqosd` proporciona el
plano de control, la API local (`/api/v3`) y el panel de Node Manager.

- **¿Nuevo despliegue ISP?** Comience con [Requisitos del sistema](requirements-es.md), [Despliegue en red](network-deployment-es.md) e [Instalar LibreQoS v3](install-es.md).
- **¿Actualizando desde v2.0?** Siga [Actualizar de LibreQoS v2.0 a v3](upgrade-from-v2-es.md).
- **¿Operando un nodo en vivo?** Consulte [Operar LibreQoS v3](operate-es.md), [Licenciamiento, Copias de Seguridad y Recuperación ante Desastres](backup-restore-licensing-es.md) y [Resolución de problemas](troubleshooting-es.md).

```{warning}
**Las instrucciones de v2.0 no aplican a v3.** Las páginas que describen el
datapath de kernel (`tc`, eBPF, XDP), el planificador `lqos_bakery`, el motor de
actualización en Python o el servicio Flask `lqos_api` son exclusivas de v2.0.
No las siga en un host v3.
```

## Resumen y Arquitectura

```{toctree}
:maxdepth: 1

whats-new-es
architecture-es
glossary-es
```

## Planificación y Despliegue

```{toctree}
:maxdepth: 1

requirements-es
ubuntu-server-es
network-deployment-es
high-availability-es
install-es
upgrade-from-v2-es
```

## Configuración y Shaping

```{toctree}
:maxdepth: 1

configuration-lqos-conf-es
topology-inputs-es
bridge-conf-env-es
queue-modes-and-sqm-es
power-es
tunnel-circuits-es
```

## Integraciones y APIs

```{toctree}
:maxdepth: 1

integrations-es
radius-es
```

## Uso de LibreQoS v3

```{toctree}
:maxdepth: 1

node-manager-i18n-es
```

## Operaciones, Seguridad y Resolución de Problemas

```{toctree}
:maxdepth: 1

operate-es
https-caddy-es
backup-restore-licensing-es
troubleshooting-es
known-limitations-es
```
