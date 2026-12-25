#!/usr/bin/env node
// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

/*
 * inline-svg.js — Convierte un SVG de Mermaid en un SVG compatible con Inkscape.
 *
 * Uso: node inline-svg.js <entrada.svg> <salida.svg> [--keep-arrows]
 *
 * Salida: texto nativo con estilos de presentación inline, fondo blanco y sin
 * <style>/<script>/<foreignObject> (ni <marker> salvo --keep-arrows).
 *
 * Seguridad: el SVG de entrada se trata como dato no confiable.
 *   1. Se parsea con DOMParser (XML, inerte) y se sanitiza ANTES de adjuntarlo:
 *      se eliminan elementos activos/fuera de SVG, atributos on*, href/src
 *      externos y CSS con @import o url() externas. <foreignObject> se rechaza.
 *   2. La página no tiene red (request interception + offline mode).
 *   3. Recién entonces se importa el árbol al documento para leer
 *      getComputedStyle() y volcar las propiedades como atributos inline.
 *   4. Se verifica el DOM y el SVG serializado antes de escribir la salida.
 * Chromium corre con --no-sandbox porque el contenedor de opencode es root.
 */

'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');
const { createRequire } = require('module');

const PROPS = [
  'fill', 'fill-opacity', 'fill-rule',
  'stroke', 'stroke-width', 'stroke-opacity', 'stroke-dasharray', 'stroke-dashoffset',
  'stroke-linecap', 'stroke-linejoin', 'stroke-miterlimit',
  'font-family', 'font-size', 'font-weight', 'font-style',
  'text-anchor', 'dominant-baseline', 'opacity', 'visibility',
  'shape-rendering', 'paint-order', 'color',
];

const DANGEROUS_ELEMENTS = new Set([
  'script', 'foreignobject', 'iframe', 'object', 'embed', 'link', 'meta', 'base',
  'audio', 'video', 'canvas', 'handler', 'listener',
  'animate', 'animatemotion', 'animatetransform', 'set', 'discard',
]);

const MAX_INPUT_BYTES = 100 * 1024 * 1024;

function isExecutable(pathname) {
  try {
    fs.accessSync(pathname, fs.constants.X_OK);
    return fs.statSync(pathname).isFile();
  } catch (_) {
    return false;
  }
}

function loadPuppeteerFromPath(module_path) {
  try {
    return require(module_path);
  } catch (_) {
    return null;
  }
}

// Resuelve puppeteer sin shell: env, require normal, paquete que acompaña a mmdc
// en PATH (createRequire) o cache de npx en host.
function resolvePuppeteer() {
  const tried = [];
  if (process.env.PUPPETEER_MODULE) {
    tried.push(process.env.PUPPETEER_MODULE);
    const mod = loadPuppeteerFromPath(process.env.PUPPETEER_MODULE);
    if (mod) return mod;
  }
  tried.push('puppeteer');
  try {
    return require('puppeteer');
  } catch (_) {
    /* seguir con las otras rutas */
  }
  const path_dirs = (process.env.PATH || '').split(path.delimiter).filter(Boolean);
  for (const dir of path_dirs) {
    const mmdc_path = path.join(dir, 'mmdc');
    if (isExecutable(mmdc_path)) {
      try {
        const real = fs.realpathSync(mmdc_path);
        const mod = createRequire(real)('puppeteer');
        if (mod) return mod;
      } catch (_) {
        /* mmdc sin puppeteer visible: probar candidatos hermanos */
      }
    }
    const node_modules = path.resolve(dir, '..');
    for (const candidate of [
      path.join(node_modules, 'puppeteer'),
      path.join(node_modules, '@mermaid-js', 'mermaid-cli', 'node_modules', 'puppeteer'),
    ]) {
      tried.push(candidate);
      const mod = loadPuppeteerFromPath(candidate);
      if (mod) return mod;
    }
  }
  const npx_roots = new Set();
  npx_roots.add(path.join(os.homedir(), '.npm', '_npx'));
  if (process.env.npm_config_cache) npx_roots.add(path.join(process.env.npm_config_cache, '_npx'));
  for (const npx_root of npx_roots) {
    try {
      for (const entry of fs.readdirSync(npx_root, { withFileTypes: true })) {
        if (!entry.isDirectory()) continue;
        const candidate = path.join(npx_root, entry.name, 'node_modules', 'puppeteer');
        tried.push(candidate);
        const mod = loadPuppeteerFromPath(candidate);
        if (mod) return mod;
      }
    } catch (_) {
      /* sin cache de npx en esa ruta */
    }
  }
  throw new Error(
    'No se encontro puppeteer. Instala @mermaid-js/mermaid-cli o define ' +
    'PUPPETEER_MODULE=/ruta/a/puppeteer. Ultimas rutas probadas: ' + tried.slice(-3).join(', ')
  );
}

function writeAtomically(output_path, content) {
  const dir = path.dirname(output_path);
  const tmp_path = path.join(dir, `.${path.basename(output_path)}.${process.pid}.tmp`);
  try {
    fs.writeFileSync(tmp_path, content, { encoding: 'utf8', mode: 0o644, flag: 'wx' });
    fs.renameSync(tmp_path, output_path);
  } catch (err) {
    try {
      fs.unlinkSync(tmp_path);
    } catch (_) {
      /* el temporal puede no haberse creado */
    }
    throw err;
  }
}

async function convertSvg(input_path, output_path, keep_arrows) {
  const stat = fs.statSync(input_path);
  if (!stat.isFile()) throw new Error(`La entrada no es un archivo: ${input_path}`);
  if (stat.size > MAX_INPUT_BYTES) {
    throw new Error(`SVG de entrada demasiado grande (${stat.size} bytes, tope ${MAX_INPUT_BYTES})`);
  }
  const raw_svg = fs.readFileSync(input_path, 'utf8');
  if (/<!DOCTYPE|<!ENTITY/i.test(raw_svg)) {
    throw new Error('El SVG de entrada contiene DOCTYPE/ENTITY; no se acepta XML con entidades');
  }

  const puppeteer = resolvePuppeteer();
  const browser = await puppeteer.launch({
    args: ['--no-sandbox', '--disable-setuid-sandbox', '--disable-gpu'],
  });
  try {
    const page = await browser.newPage();
    await page.setOfflineMode(true);
    await page.setRequestInterception(true);
    page.on('request', (request) => {
      request.abort().catch(() => {});
    });

    const result = await page.evaluate(
      (raw_svg_text, keep_arrows_flag, style_props, dangerous_tags) => {
        const SVG_NS = 'http://www.w3.org/2000/svg';
        const XML_NS = 'http://www.w3.org/XML/1998/namespace';
        const external_url_re = /url\s*\(\s*['"]?(?!#)/i;
        const import_re = /@import\b/i;
        const dangerous_set = new Set(dangerous_tags);

        // Parseo XML inerte: el contenido de entrada todavía no toca el documento.
        const parsed = new DOMParser().parseFromString(raw_svg_text, 'image/svg+xml');
        const parse_error = parsed.querySelector('parsererror');
        if (parse_error) {
          throw new Error('SVG de entrada invalido: ' + (parse_error.textContent || '').slice(0, 200));
        }
        const root = parsed.documentElement;
        if (!root || root.localName !== 'svg' || root.namespaceURI !== SVG_NS) {
          throw new Error('El archivo de entrada no contiene un <svg> valido');
        }
        if (Array.from(parsed.querySelectorAll('*')).some((el) => el.localName.toLowerCase() === 'foreignobject')) {
          throw new Error(
            'El SVG contiene <foreignObject>: active htmlLabels=false (raiz y flowchart) en mermaid-config'
          );
        }

        let removed_elements = 0;
        let removed_styles = 0;
        let removed_attrs = 0;

        // Fuera de SVG o etiquetas activas.
        for (const el of Array.from(root.querySelectorAll('*'))) {
          if (el.namespaceURI !== SVG_NS || dangerous_set.has(el.localName.toLowerCase())) {
            el.remove();
            removed_elements++;
          }
        }
        // Hojas de estilo con carga externa: se descartan completas.
        for (const style_el of Array.from(root.querySelectorAll('style'))) {
          const css = style_el.textContent || '';
          if (import_re.test(css) || external_url_re.test(css)) {
            style_el.remove();
            removed_styles++;
          }
        }
        // Atributos activos o con URL externa.
        for (const el of [root, ...root.querySelectorAll('*')]) {
          for (const attr of Array.from(el.attributes)) {
            const local = attr.localName.toLowerCase();
            const value = (attr.value || '').trim();
            let drop = local.startsWith('on');
            if (!drop) {
              if (local === 'href' || local === 'xlink:href') drop = !value.startsWith('#');
              else if (['src', 'srcset', 'action', 'formaction', 'srcdoc', 'xml:base'].includes(local)) drop = true;
              else if (local === 'style' && (import_re.test(value) || external_url_re.test(value))) drop = true;
            }
            if (drop) {
              el.removeAttribute(attr.name);
              removed_attrs++;
            }
          }
        }

        // Recién ahora el árbol sanitizado se adjunta al documento.
        const svg = document.importNode(root, true);
        document.body.appendChild(svg);

        // Volcar computed styles a atributos de presentación inline.
        for (const el of Array.from(svg.querySelectorAll('*'))) {
          const cs = getComputedStyle(el);
          for (const prop of style_props) {
            const value = cs.getPropertyValue(prop);
            if (value) el.setAttribute(prop, value);
          }
        }
        // Quitar CSS/JS/clases/estilos inline: ya están como atributos.
        for (const el of Array.from(svg.querySelectorAll('style, script'))) el.remove();
        for (const el of [svg, ...svg.querySelectorAll('*')]) {
          el.removeAttribute('class');
          el.removeAttribute('style');
        }
        // Flechas/markers
        if (!keep_arrows_flag) {
          for (const el of Array.from(svg.querySelectorAll('marker'))) el.remove();
          for (const el of [svg, ...svg.querySelectorAll('*')]) {
            el.removeAttribute('marker-start');
            el.removeAttribute('marker-mid');
            el.removeAttribute('marker-end');
          }
        }
        // Dimensiones explícitas + fondo blanco
        const vb = (svg.getAttribute('viewBox') || '').trim().split(/[\s,]+/).map(Number);
        const has_view_box = vb.length === 4 && vb.every((n) => !Number.isNaN(n));
        if (has_view_box) {
          const w = svg.getAttribute('width');
          const h = svg.getAttribute('height');
          if (!w || w.endsWith('%') || !h || h.endsWith('%')) {
            svg.setAttribute('width', String(vb[2]));
            svg.setAttribute('height', String(vb[3]));
          }
          for (const old of Array.from(svg.querySelectorAll('#svg-white-background'))) old.remove();
          const rect = document.createElementNS(SVG_NS, 'rect');
          rect.setAttribute('id', 'svg-white-background');
          rect.setAttribute('x', String(vb[0]));
          rect.setAttribute('y', String(vb[1]));
          rect.setAttribute('width', String(vb[2]));
          rect.setAttribute('height', String(vb[3]));
          rect.setAttribute('fill', '#ffffff');
          rect.setAttribute('stroke', 'none');
          svg.insertBefore(rect, svg.firstChild);
        }
        // Inkscape une palabras sin esto (ej.: "Menu de rescate" -> "Menuderescate").
        for (const el of Array.from(svg.querySelectorAll('text, tspan'))) {
          el.setAttributeNS(XML_NS, 'xml:space', 'preserve');
        }
        svg.setAttribute('xmlns', SVG_NS);

        // Verificación en el DOM antes de serializar.
        let event_attributes = 0;
        let external_refs = 0;
        let style_attributes = 0;
        let dangerous_elements = 0;
        const unsafe_attr_names = ['src', 'srcset', 'action', 'formaction', 'srcdoc', 'xml:base'];
        for (const el of [svg, ...svg.querySelectorAll('*')]) {
          if (dangerous_set.has(el.localName.toLowerCase())) dangerous_elements++;
          for (const attr of Array.from(el.attributes)) {
            const local = attr.localName.toLowerCase();
            if (local.startsWith('on')) event_attributes++;
            if (local === 'style') style_attributes++;
            if (local === 'href' || local === 'xlink:href') {
              if (!(attr.value || '').trim().startsWith('#')) external_refs++;
            } else if (unsafe_attr_names.includes(local)) {
              external_refs++;
            }
          }
        }
        const dom_counts = {
          script: svg.querySelectorAll('script').length,
          style: svg.querySelectorAll('style').length,
          foreignObject: svg.querySelectorAll('foreignObject').length,
          marker: svg.querySelectorAll('marker').length,
          markerRefs: svg.querySelectorAll('[marker-start],[marker-mid],[marker-end]').length,
          dangerousElements: dangerous_elements,
        };
        if (
          dom_counts.script || dom_counts.style || dom_counts.foreignObject || dom_counts.dangerousElements ||
          event_attributes || external_refs || style_attributes
        ) {
          throw new Error(
            'La verificacion de seguridad del SVG fallo: ' +
            JSON.stringify({ ...dom_counts, event_attributes, external_refs, style_attributes })
          );
        }
        if (!keep_arrows_flag && (dom_counts.marker || dom_counts.markerRefs)) {
          throw new Error('La verificacion de marcadores del SVG fallo: ' + JSON.stringify(dom_counts));
        }
        const serialized = '<?xml version="1.0" encoding="UTF-8"?>\n' + new XMLSerializer().serializeToString(svg);
        return {
          serialized,
          event_attributes,
          external_refs,
          style_attributes,
          removed_elements,
          removed_styles,
          removed_attrs,
        };
      },
      raw_svg,
      keep_arrows,
      PROPS,
      [...DANGEROUS_ELEMENTS]
    );

    const counts = {
      style: (result.serialized.match(/<style\b/g) || []).length,
      script: (result.serialized.match(/<script\b/g) || []).length,
      foreignObject: (result.serialized.match(/<foreignObject\b/g) || []).length,
      marker: (result.serialized.match(/<marker\b/g) || []).length,
      markerRefs: (result.serialized.match(/\smarker-(?:start|mid|end)=/g) || []).length,
      eventAttributes: result.event_attributes,
      externalRefs: result.external_refs,
      styleAttributes: result.style_attributes,
      text: (result.serialized.match(/<text\b/g) || []).length,
      path: (result.serialized.match(/<path\b/g) || []).length,
      pathFillNone: (result.serialized.match(/<path\b[^>]*\bfill="none"/g) || []).length,
      background: result.serialized.includes('id="svg-white-background"') ? 1 : 0,
      xmlSpacePreserve: (result.serialized.match(/xml:space="preserve"/g) || []).length,
    };
    if (
      counts.foreignObject || counts.style || counts.script ||
      counts.eventAttributes || counts.externalRefs || counts.styleAttributes
    ) {
      throw new Error('El SVG resultante contiene contenido activo: ' + JSON.stringify(counts));
    }
    if (!keep_arrows && (counts.marker || counts.markerRefs)) {
      throw new Error('El SVG resultante conserva markers: ' + JSON.stringify(counts));
    }

    writeAtomically(output_path, result.serialized);
    console.log('inline-svg: escrito', output_path, `(${result.serialized.length} bytes)`);
    console.log('inline-svg: verificacion', JSON.stringify(counts));
    console.log(
      'inline-svg: sanitizado',
      JSON.stringify({
        removed_elements: result.removed_elements,
        removed_styles: result.removed_styles,
        removed_attrs: result.removed_attrs,
      })
    );
    return counts;
  } finally {
    await browser.close();
  }
}

async function main() {
  const args = process.argv.slice(2);
  const keep_arrows = args.includes('--keep-arrows');
  const files = args.filter((a) => a !== '--keep-arrows');
  if (files.length !== 2) {
    console.error('Uso: node inline-svg.js <entrada.svg> <salida.svg> [--keep-arrows]');
    process.exit(1);
  }
  const [input, output] = files;
  await convertSvg(input, output, keep_arrows);
}

main().catch((err) => {
  console.error('ERROR:', err.message || err);
  process.exit(1);
});
