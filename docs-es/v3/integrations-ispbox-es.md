# Integración con ISPBox

**Versión: LibreQoS v3.**

## Resumen

Use esta integración cuando ISPBox sea su fuente de verdad CRM/NMS.

## Configuración básica

1. Configure `[topology]` (`source = "ispbox"`) y `[ispbox_integration]` en `/etc/libreqos/lqos.conf` (o desde **Configuración → ISPBox** en la WebUI).
2. Ejecute una importación manual de prueba:
   ```bash
   sudo /opt/libreqos/venv/bin/python /opt/libreqos/src/integrationISPBox.py
   ```
3. Habilite la sincronización periódica mediante `libreqos-scheduler`.

## Notas operativas

- Requiere una clave Bearer de la API con el permiso `network.read` y la URL completa del endpoint (`https://<workspace>.ispbox.net/api/v1/libreqos`).
- La integración importa sitios, puntos de acceso y circuitos con IDs estables para LibreQoS v3.
- `network.json` queda para despliegues DIY o manuales.
- Use la WebUI para validar que la importación terminó correctamente.

## Referencia completa

- [Guía completa de ISPBox (en inglés)](https://libreqos.readthedocs.io/en/latest/docs/v3/integrations-ispbox.html)
- [Operación de LibreQoS v3 (en inglés)](https://libreqos.readthedocs.io/en/latest/docs/v3/operate.html)
