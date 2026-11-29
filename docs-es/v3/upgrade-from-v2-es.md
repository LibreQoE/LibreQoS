# Actualizar de LibreQoS v2.0 a v3

**Versión: LibreQoS v3.** No actualice un host v2 en producción sin vía de
retorno. Haga una instantánea o respaldo primero, tenga acceso por consola si
la administración cruza el bridge y evite hacerlo sobre un enlace remoto
inestable: el proceso incluye un reinicio.

v3 toma las dos NICs de dataplane para DPDK en lugar de un bridge Linux, por lo
que el bridge de v2 debe retirarse de netplan antes de vincular los puertos.

## 1. Agregar el repositorio v3 y conservar el de v2

El repositorio de v2 (`repo.libreqos.com`) no contiene v3. Agregue el
repositorio v3:

```bash
curl -fsSL https://packages.libreqos.com/keys/libreqos-packages-keyring.gpg \
  | sudo tee /usr/share/keyrings/libreqos-packages-keyring.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/libreqos-packages-keyring.gpg] https://packages.libreqos.com stable main" \
  | sudo tee /etc/apt/sources.list.d/libreqos.list
sudo apt-get update
```

Otros archivos de origen v2 se desactivan con sufijo `.v2-disabled`, sin
borrarse. **Conserve `/usr/share/keyrings/libreqos-archive-keyring.gpg`**: la
reversión a v2 lo necesita.

## 2. Ejecutar la comprobación preflight

```bash
sudo apt-get install -y libreqos-preflight && libreqos-v3-preflight
```

Informa `PASS` / `WARN` / `BLOCK` sobre hardware, compilación de `network.json`
y `ShapedDevices.csv`, licencia e instalación actual. **Un `BLOCK` significa
detenerse aquí**; el host permanece en v2.

Preste atención a estas líneas:

- `netplan: bridge br0 over ... (adoption required)`: ejecute el paso 4.
- `OPERATOR-CONSOLE REQUIRED`: la administración parece usar el bridge. No
  continúe sin acceso por consola.

## 3. Instalar v3

```bash
sudo apt-get install -y libreqos libreqos-dataplane
```

Instalar `libreqos` detiene los demonios de v2. Si la instalación se rechaza
por un `BLOCK`, reinicie los servicios v2 y corrija el bloqueo antes de
reintentar. Sus configuraciones de v2 se leen en sitio sin sobrescribirse.

## 4. Retirar los puertos de dataplane del bridge Linux de v2

v3 no usa un bridge Linux; `lqos_setup` **no** edita netplan.

- **Si la administración está en el bridge v2** (tiene dirección IP), muévala
  primero a otro puerto. Al vincular los puertos a DPDK se retiran del kernel.
- **Elimine el bridge v2 de netplan:** borre el bridge y sus miembros del
  archivo correspondiente (normalmente `/etc/netplan/libreqos.yaml`), guarde
  una copia de respaldo y ejecute `sudo netplan apply`.

## 5. Finalizar la configuración

Ejecute `sudo lqos_setup tui`, seleccione el par de NICs y active. Los
servicios arrancan y `libreqos-bridge-bind.service` vincula las NICs a DPDK.

## 6. Revisar la configuración migrada

- **Tasas:** provienen de `[dataplane] download_mbps` / `upload_mbps` en
  `/etc/libreqos/lqos.conf` (copia de respaldo `.pre-s7.bak`). Elimine
  `/etc/lqos.conf` una vez confirmada la migración.
- **`bridge.conf`:** es estricto (`deny_unknown_fields`). Retire cualquier
  bloque `bandwidth` o clave `circuit_capacity` heredada.
- **Claves v2 retiradas:** se ignoran; consulte
  [Novedades en v3](whats-new-es.md).
- **Intervalo UISP:** `uisp_reporting_interval_seconds` pasa a
  `integration_common.queue_refresh_interval_mins`.

## 7. Verificar

Use las {ref}`comprobaciones de instalación <v3-verify-es>` y confirme con
`lqosd --print-seam-state` que el bridge está conectado y aplicando shaping.

## 8. Revertir a v2 si es necesario

1. Restaure el bridge v2 en netplan desde la copia del paso 4 y ejecute
   `sudo netplan apply` desde la consola.
2. Ejecute la reversión usando un `.deb` de v2 guardado o el archivo v2:
   ```bash
   sudo libreqos-v3-rollback --deb <ruta-al-v2.deb>
   # o
   sudo libreqos-v3-rollback --from-archive <version-v2>
   ```
3. Reinicie el servidor.
