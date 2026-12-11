# Integración con Powercode

**Versión: LibreQoS v3.**

## Resumen

Use esta integración cuando Powercode sea su fuente de verdad CRM/NMS.

## Configuración básica

1. Configure Powercode en `/etc/libreqos/lqos.conf`.
2. Ejecute una importación manual de prueba.
3. Habilite sincronización por scheduler.

## Notas operativas

- `ShapedDevices.csv` se regenera en cada sincronización.
- Cuando la API REST de Powercode está disponible, la integración importa automáticamente la jerarquía de sitios y puntos de acceso.

## Topología de AP y sitio (API REST)

Con la misma clave de API, la integración consulta:

- `GET /uapi/equipment/Equipments` para obtener el `parent_equipment_id` de cada CPE y el `site_id` de cada punto de acceso.
- `GET /uapi/network/Sites` para obtener los nombres y coordenadas de los sitios.

Cada suscriptor se asigna al punto de acceso que sirve su CPE, y cada punto de acceso se asigna a su sitio. Los suscriptores cuyo CPE no tiene equipo padre se asignan a `Unassigned / Root` en lugar de descartarse.

Powercode no expone el ancho de banda por AP o por sitio en estos endpoints. Los nodos importados llevan una tasa `integration_default`, de modo que el sondeo de AP puede reemplazarla con una capacidad medida. Una anulación del operador sigue teniendo prioridad sobre el sondeo.

Si las llamadas REST no están disponibles, la integración registra una advertencia e importa la topología plana como antes.

## Referencia completa

- [Guía completa de Powercode (en inglés)](https://libreqos.readthedocs.io/en/latest/docs/v3/integrations-powercode.html)
- [Operación de LibreQoS v3 (en inglés)](https://libreqos.readthedocs.io/en/latest/docs/v3/operate.html)
