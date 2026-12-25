# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

"""Tests de mermaid2png (unitarios + integración SVG con node/mmdc)."""

import shutil
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

RAIZ = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(RAIZ))

import mermaid2png

NODE = shutil.which("node")
MMDC = shutil.which("mmdc")


class SeguridadSvgTest(unittest.TestCase):
    def test_assert_safe_svg_rechaza_script_y_borra_el_archivo(self):
        with tempfile.TemporaryDirectory() as tmp:
            svg = Path(tmp) / "malo.svg"
            svg.write_text('<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>')
            with self.assertRaises(RuntimeError):
                mermaid2png.assertSafeSvg(svg)
            self.assertFalse(svg.exists())

    def test_assert_safe_svg_rechaza_marker_salvo_keep_arrows(self):
        with tempfile.TemporaryDirectory() as tmp:
            svg = Path(tmp) / "flechas.svg"
            svg.write_text('<svg xmlns="http://www.w3.org/2000/svg"><marker id="a"/></svg>')
            with self.assertRaises(RuntimeError):
                mermaid2png.assertSafeSvg(svg)
            svg.write_text('<svg xmlns="http://www.w3.org/2000/svg"><marker id="a"/></svg>')
            mermaid2png.assertSafeSvg(svg, keep_arrows=True)
            self.assertTrue(svg.exists())


@unittest.skipUnless(NODE and MMDC, "requiere node + mmdc (entorno del contenedor)")
class InlineSvgTest(unittest.TestCase):
    def test_inline_svg_sanitiza_y_conserva_texto(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            entrada = tmp_path / "entrada.svg"
            salida = tmp_path / "salida.svg"
            entrada.write_text(
                '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" '
                'viewBox="0 0 40 20" onload="alert(1)">'
                "<style>@import url(https://evil.example/x.css);</style>"
                "<script>alert(2)</script>"
                '<a xlink:href="https://evil.example/"><text onclick="alert(3)">Hola  mundo</text></a>'
                '<path d="M0 0L1 1" stroke="#000"/>'
                "</svg>",
                encoding="utf-8",
            )
            result = subprocess.run(
                [NODE, str(mermaid2png.INLINE_SVG_JS), str(entrada), str(salida)],
                capture_output=True,
                text=True,
                timeout=120,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            svg = salida.read_text(encoding="utf-8")
            for prohibido in ("<script", "<style", "onload=", "onclick=", "evil.example", "@import"):
                self.assertNotIn(prohibido, svg)
            self.assertIn('xml:space="preserve"', svg)
            self.assertIn('id="svg-white-background"', svg)
            ET.fromstring(svg)

    def test_inline_svg_rechaza_foreign_object_sin_salida(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            entrada = tmp_path / "fo.svg"
            salida = tmp_path / "fo-out.svg"
            entrada.write_text(
                '<svg xmlns="http://www.w3.org/2000/svg"><foreignObject>'
                '<body xmlns="http://www.w3.org/1999/xhtml"><script>alert(1)</script></body>'
                "</foreignObject></svg>",
                encoding="utf-8",
            )
            result = subprocess.run(
                [NODE, str(mermaid2png.INLINE_SVG_JS), str(entrada), str(salida)],
                capture_output=True,
                text=True,
                timeout=120,
                check=False,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(salida.exists())

    def test_render_mmd_to_svg_genera_svg_limpio(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            mmd = tmp_path / "simple.mmd"
            svg = tmp_path / "simple.svg"
            mmd.write_text('flowchart LR\n    A["Menu de rescate"] --> B["Fin"]\n', encoding="utf-8")
            out = mermaid2png.renderMmdToSvg(mmd, svg_path=svg)
            self.assertEqual(out, svg)
            text = svg.read_text(encoding="utf-8")
            for prohibido in ("<style", "<script", "<foreignObject", "<marker", "marker-end="):
                self.assertNotIn(prohibido, text)
            self.assertIn('xml:space="preserve"', text)
            self.assertIn('fill="none"', text)
            ET.fromstring(text)


if __name__ == "__main__":
    unittest.main()
