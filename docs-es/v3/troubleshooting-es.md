# Resolución de problemas en LibreQoS v3

**Versión: LibreQoS v3.** Fallos frecuentes en v3 y dónde revisar. Los pasos de
resolución de problemas de v2.0 no aplican a v3.

## Primero: recopile el paquete de soporte

```bash
sudo libreqos-support-bundle /tmp
```

Adjunte el archivo `.tar.gz` resultante a cualquier ticket de soporte. Para
revisar los registros localmente:

```bash
journalctl -u libreqos-bridge -n 200 --no-pager
journalctl -u libreqos-lqosd   -n 200 --no-pager
journalctl -u libreqos-setup   -n 200 --no-pager
```

## La instalación está bloqueada

- **Preflight BLOCK:** el host no es compatible (SO antiguo, par de NICs no
  soportado o la configuración de red no compila en v3). Corrija el motivo
  indicado y vuelva a instalar. Si ha confirmado que no aplica, puede forzarlo:
  ```bash
  sudo env LQOS_PREFLIGHT_FORCE=1 apt-get install libreqos
  ```
- **Hugepages:** si falla la reserva de páginas de 2 MiB, añada
  `default_hugepagesz=2M hugepages=3072` a la línea de comandos del kernel y
  reinicie. Preflight bloquea cuando las páginas no están reservadas ni hay
  memoria libre para reservarlas; solo advierte cuando existe margen suficiente.

## Setup nunca se ejecutó

El paquete está instalado pero no existe `/etc/libreqos/lqos.conf`. Ejecute:

```bash
sudo lqos_setup tui
```

Termine con **Save**. Si los servicios permanecen detenidos, inícielos:

```bash
sudo systemctl enable --now libreqos-lqosd libreqos-scheduler
```

## `lqosd` no arranca

Si `journalctl -u libreqos-lqosd` indica `no configuration at
/etc/libreqos/lqos.conf`, ejecute `sudo lqos_setup tui`. Tras cinco fallos
seguidos, reinicie el estado en systemd:

```bash
sudo systemctl reset-failed libreqos-lqosd
sudo systemctl start libreqos-lqosd
```

## El bridge espera en `tx=absent`

El bridge no reenvía hasta que LibreQoS publica un plan de shaping. Compruebe
`journalctl -u libreqos-lqosd -u libreqos-scheduler` y que sus entradas de
topología (`ShapedDevices.csv`, `network.json`, `libreqos_network.json` o una
integración) estén cargadas.

## Cambiar los puertos del dataplane

1. Ejecute `sudo lqos_setup tui` y abra **Interfaces**.
2. Elija **Release bound ports** (detiene el bridge y devuelve los puertos al
   kernel; **no hay shaping hasta volver a guardar**).
3. Seleccione los nuevos puertos y guarde.

## El bridge rechaza arrancar

- **`invalid runtime config … unknown field`:** `/etc/libreqos/bridge.conf`
  contiene una clave desconocida. Elimine la clave que indica el error.
- **Fallo de comprobación de puertos:** una NIC de dataplane aún tiene IP,
  bridge, bond, VLAN o macvlan encima. Retírelos (véase el paso 4 de
  [Actualizar de v2.0 a v3](upgrade-from-v2-es.md)).

## El panel está en blanco mientras fluye tráfico

`lqosd` no recibe estadísticas del bridge. Verifique que
`LIBREQOS_ANALYTICS_SOCKET` coincida en `libreqos-bridge` y `libreqos-lqosd`.

## El canal de control cae al cerrar sesión SSH

`RemoveIPC` de `systemd` elimina la memoria compartida al cerrar la última
sesión del usuario propietario. Compruebe que exista
`/etc/systemd/logind.conf.d/50-libreqos-ipc.conf` (reinstale
`libreqos-dataplane` y reinicie `systemd-logind` si falta) y no inicie sesión
SSH como el usuario de servicio de LibreQoS.

## El shaping no volvió tras reiniciar

El bridge arranca desde `/var/lib/libreqos-bridge/bridge_lkg.json`. Verifique
que `LIBREQOS_LKG_FILE` en `bridge.env` apunte a `/var/lib/libreqos-bridge/` y
no a `/run`.
