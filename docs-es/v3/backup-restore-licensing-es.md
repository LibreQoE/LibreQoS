# Licenciamiento, Copias de Seguridad y Recuperación ante Desastres

**Versión: LibreQoS v3.** Cómo funciona la licencia de circuitos en v3, qué
ocurre al superar el límite sin licencia, y cómo respaldar y restaurar un nodo
LibreQoS v3.

---

## 1. Licenciamiento y credenciales

LibreQoS v3 distingue tres credenciales independientes:

| Credencial | Dónde se configura | Qué controla |
|---|---|---|
| **Licencia de circuitos del dataplane** | WebUI (**Configuration → License & Services**) / `LIBREQOS_DPDK_LICENSE_FILE` | Número máximo de circuitos moldeados en `bridge_rs`. |
| **Licencia de LibreQoS Insight** | `[long_term_stats]` en `/etc/libreqos/lqos.conf` (WebUI **Configuration → License & Services**) | Envío de telemetría histórica y multinodo a Insight. |
| **Claves API locales (`x-bearer`)** | WebUI (**Configuration → License & Services → Local API Keys**) | Autenticación para `/api/v3`. No caducan automáticamente; rótelas manualmente si se exponen. |

### Límite de 1.000 circuitos sin licencia (*fail-closed*)

`bridge_rs` verifica la licencia firmada al arrancar (`bridge_rs/src/license.rs`):

- **Sin una licencia válida** (ausente, vencida o no verificable), el bridge
  aplica un techo seguro (*fail-closed*) de **1.000 circuitos moldeados**.
- **Qué ocurre por encima del límite:** Los circuitos que exceden los 1.000 se
  **reenvían sin shaping** — el tráfico no se descarta y los abonados siguen
  conectados, pero sin control de velocidad ni CakeCore AQM.
- **Con una licencia válida:** El bridge aplica el límite contratado o
  circuitos ilimitados según la licencia.

### Verificar el estado de la licencia

Revise **Configuration → License & Services** en Node Manager, o los registros
de arranque del bridge:

```bash
journalctl -u libreqos-bridge -n 100 --no-pager | grep -i license
```

---

## 2. Inventario de copias de seguridad

Respalde periódicamente estas rutas (y siempre antes de actualizar o migrar de
hardware):

| Ruta | Contenido |
|---|---|
| `/etc/libreqos/lqos.conf` | Configuración principal de v3 (tasas, integraciones, colas, Insight, RADIUS, StormGuard). |
| `/etc/libreqos/bridge.conf` | Configuración JSON tipada del bridge. |
| `/etc/libreqos/bridge.env` | Variables de entorno del operador (y drop-ins propios `bridge.env.d/60-*.conf`; no restaure `50-ports.conf` en hardware con NICs distintas). |
| `/var/lib/libreqos-bridge/bridge_lkg.json` | Último plan de shaping válido (LKG) para arranque inmediato. |
| `/opt/libreqos/state/` | Estado persistente y entradas compiladas de topología/shaping. |
| `/opt/libreqos/src/network.json`, `ShapedDevices.csv`, `libreqos_network.json` | Definiciones de topología y abonados (o su `lqos_directory`). |
| `/opt/libreqos/src/.keys/` | Material de claves del nodo y API. |
| `/opt/libreqos/src/lqusers.toml` (`<lqos_directory>/lqusers.toml`) | Cuentas de usuario de Node Manager. |
| Archivos de secretos RADIUS | Secretos externos referenciados desde `[radius_accounting]`. |
| Archivo de licencia | Licencia firmada del dataplane (si reside fuera de `/etc/libreqos/`). |

### Ejemplo de comando de respaldo

```bash
BK=/var/backups/libreqos-full-$(date +%Y%m%dT%H%M%S)
sudo install -d -m 0700 "$BK"
sudo tar -czf "$BK/libreqos-backup.tar.gz" \
  --ignore-failed-read \
  /etc/libreqos \
  /var/lib/libreqos-bridge/bridge_lkg.json \
  /opt/libreqos/state \
  /opt/libreqos/src/network.json \
  /opt/libreqos/src/ShapedDevices.csv \
  /opt/libreqos/src/libreqos_network.json \
  /opt/libreqos/src/lqusers.toml \
  /opt/libreqos/src/.keys
```

Guarde el archivo fuera del servidor en almacenamiento seguro (contiene
credenciales de CRM, secretos RADIUS y claves API).

---

## 3. Orden de restauración ante desastres (*bare-metal*)

Para reconstruir un nodo LibreQoS v3 fallido en hardware de reemplazo:

1. **Prepare Ubuntu Server e instale paquetes v3 emparejados**
   (`libreqos-preflight`, `libreqos`, `libreqos-dataplane`).
2. **Detenga los servicios antes de restaurar:**
   ```bash
   sudo systemctl stop libreqos-bridge libreqos-scheduler libreqos-lqosd
   ```
3. **Restaure configuración y estado en este orden:**
   - `/etc/libreqos/lqos.conf`, `bridge.conf`, `bridge.env` y drop-ins
     `60-*.conf`. *(Elimine cualquier `50-ports.conf` copiado si las direcciones
     PCI o NICs del nuevo servidor son distintas.)*
   - Archivos de topología en `/opt/libreqos/src/` (`network.json`,
     `ShapedDevices.csv`, `libreqos_network.json`, `.keys/`), `lqusers.toml`,
     secretos RADIUS y archivo de licencia.
   - `/opt/libreqos/state/` y `/var/lib/libreqos-bridge/bridge_lkg.json`.
4. **Vuelva a seleccionar los puertos en el nuevo hardware:**
   ```bash
   sudo lqos_setup tui
   ```
   Seleccione las NICs de dataplane del servidor de reemplazo y guarde para
   regenerar `50-ports.conf` y las vinculaciones DPDK.
5. **Verifique la salud antes de devolver tráfico de producción:**
   ```bash
   systemctl is-active libreqos-lqosd libreqos-scheduler libreqos-bridge
   lqosd --print-seam-state
   journalctl -u libreqos-bridge --since "-5 min" | grep FATAL
   ```

---

*Verificado en `origin/develop` `90f5d45ac`.*
