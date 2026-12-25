---
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
name: mermaid2png
description: Renderiza diagramas Mermaid (.mmd) a PNG y/o SVG localmente con mermaid-cli y Chrome headless, sin servicios de terceros; el SVG es compatible con Inkscape. Usar cuando el usuario pida generar PNG/imagen, SVG o exportar un archivo .mmd.
version: 3
---

# Mermaid → PNG / SVG local

Convierte archivos `.mmd` (Mermaid) en `.png` y/o `.svg` sin usar ningún servicio web
(kroki/mermaid.ink quedan excluidos: son terceros). El SVG sale con texto nativo,
estilos inline, fondo blanco y sin `<style>`/`<foreignObject>`/`<marker>` para abrir
directamente en Inkscape.

## Requisitos

1. `node` + `npx`.
2. **Contenedor de opencode.sh**: `@mermaid-js/mermaid-cli` y el **Chromium del sistema**
   (`/usr/bin/chromium`, vía `PUPPETEER_EXECUTABLE_PATH`) están **horneados en la imagen**, junto con
   las librerías del sistema (libnspr4, libnss3, etc.). No hay que instalar nada.
3. **opencode en host**: el paquete se resuelve con `npx` (que lo baja on-demand la primera vez).
   Si Chrome falla por librerías faltantes, instalalas según tu distro:

```bash
# Debian/Ubuntu
apt-get install -y -qq libnspr4 libnss3 libdbus-1-3 libatk1.0-0 libatk-bridge2.0-0t64 \
  libatspi2.0-0 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 libgbm1 libxkbcommon0 \
  libasound2t64 libcups2 libpango-1.0-0 libcairo2 fonts-liberation
```

4. En contenedores, Chrome necesita `--no-sandbox`: el script ya lo inyecta vía
   puppeteer-config (`-p`).
5. Para SVG, `inline-svg.js` resuelve `puppeteer` solo (paquete que acompaña a `mmdc`
   en PATH, `require('puppeteer')` o cache de `npx`). Si hace falta, se fuerza con
   `PUPPETEER_MODULE=/ruta/a/puppeteer`.

## Uso

```bash
# Un diagrama -> PNG al lado (caso_1c.mmd -> caso_1c.png)
python3 scripts/mermaid2png.py caso_1c.mmd

# Salida y escala explícitas
python3 scripts/mermaid2png.py caso_1c.mmd -o flujo.png -s 3

# SVG compatible con Inkscape (caso_1c.mmd -> caso_1c.svg)
python3 scripts/mermaid2png.py caso_1c.mmd -f svg

# SVG y PNG al lado (salidas .svg y .png)
python3 scripts/mermaid2png.py caso_1c.mmd -f both

# Salida SVG explícita
python3 scripts/mermaid2png.py caso_1c.mmd -f svg -o flujo.svg

# Todos los .mmd de un árbol (ej: los 17 casos del Mapa de Mesa)
python3 scripts/mermaid2png.py --all states/

# Todos los .mmd de un árbol a SVG
python3 scripts/mermaid2png.py --all states/ -f svg
```

## Exportación SVG para Inkscape

`-f svg` ejecuta `mmdc` con `mermaid-config` (`htmlLabels:false` en raíz y `flowchart`,
`useMaxWidth:false`) y luego `scripts/inline-svg.js`:

- Parsea el SVG crudo con `DOMParser` (inerte) y lo **sanitiza antes de adjuntarlo**:
  elimina `<script>`, `<foreignObject>` (si aparece, falla para avisar que `htmlLabels`
  no se desactivó), elementos activos, atributos `on*`, `href/src` externos y CSS con
  `@import`/`url()` externa. La página corre sin red (request interception + offline).
- Vuelca `getComputedStyle()` como atributos de presentación inline, quita `<style>`,
  `class`, `style` inline, `<marker>` y refs `marker-*` (salvo `--keep-arrows`), agrega
  fondo blanco y fija `width`/`height` numéricos.
- Agrega `xml:space="preserve"` en `text`/`tspan` para que Inkscape no una palabras.
- Verifica el DOM y el XML serializado antes de escribir (escritura atómica); si queda
  contenido activo o markers no permitidos, no deja salida.
- Chrome se lanza con `--no-sandbox` porque el contenedor de `opencode.sh` es root; el
  documento que renderiza ya está sanitizado.

## Ejemplo real (este proyecto)

El caso 1c del *Mapa casos de Mesa.odt* bloqueado como `investigaciones/caso_1c.mmd`
(stateDiagram-v2 con timer de 24 h) renderiza a `investigaciones/caso_1c.png` con:

```bash
python3 scripts/mermaid2png.py /workspace/investigaciones/caso_1c.mmd
```

## Origen del Mermaid: generado desde el YAML de la FSM (opcional)

Si el flujo vive en YAML de `python-statemachine`, el .mmd NO se escribe a mano:
se deriva del archivo ejecutable (única fuente de verdad) con el extra `io`:

```python
from statemachine.io import load
sm = load("states/caso_1c_bloqueo.yaml")()
Path("caso_1c.mmd").write_text(f"{sm:mermaid}")   # Mermaid autogenerado
# luego: python3 scripts/mermaid2png.py caso_1c.mmd
```

Nota honesta: `f"{sm:mermaid}"` emite el diagrama plano (sin colores/títulos); para
diagramas "de presentación" (classDef, subgraphs) editar el .mmd generado o mantener
una plantilla aparte. El pipeline de CI (render + validación `validate=True`) usa la
derivación automática para que el diagrama nunca mienta sobre el flujo.

## Troubleshooting

| Síntoma | Causa y arreglo |
|---|---|
| `error while loading shared libraries: libnspr4.so` | Falta deps de Chrome → instalar lote de arriba (en contenedor ya están) |
| `Failed to connect to socket /run/dbus` | Warning inofensivo en contenedores |
| `Chromium instantiation failed` | Agregar `--no-sandbox` (el script ya usa `-p` con config propia) |
| `El SVG contiene <foreignObject>` | `mermaid-config` no desactivó HTML labels; usar `htmlLabels:false` en raíz y `flowchart` |
| `No se encontro puppeteer` | Definir `PUPPETEER_MODULE=/ruta/a/puppeteer` o instalar `@mermaid-js/mermaid-cli` |
| Render trancado/lento | `npx` resuelve el paquete la primera vez (~1 min); siguientes, cache |
