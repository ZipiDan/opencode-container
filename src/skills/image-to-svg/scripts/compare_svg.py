#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

"""Renderiza un SVG con Chromium y lo compara contra una imagen de referencia.

Genera:
  - <salida>_render.png: el SVG rasterizado al tamano de la referencia.
  - <salida>.png: comparacion lado a lado (referencia | render | diferencias en rojo).
Imprime metricas de similitud: SSIM, PSNR, MAE e IoU de tinta.
"""
import argparse
import io
import os
import pwd
import re
import subprocess
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path

import numpy as np
from PIL import Image

CHROME_CANDIDATES = ("chromium", "chromium-browser", "google-chrome", "google-chrome-stable")
# Rutas de sistema: PATH puede incluir el venv del proyecto (/workspace/python/bin).
TRUSTED_BIN_DIRS = ("/usr/bin", "/usr/local/bin", "/bin")
MAX_SVG_BYTES = 20 * 1024 * 1024
MAX_PIXELS = 50_000_000
CHROME_TIMEOUT = 60
BLOCKED_SVG_TAGS = {
    "script", "style", "foreignobject", "iframe", "object", "embed", "audio", "video",
    "animate", "animatemotion", "animatetransform", "set", "handler",
}
URL_ATTR_RE = re.compile(r"url\(\s*['\"]?([^)'\"]+)", re.IGNORECASE)


def parse_args():
    parser = argparse.ArgumentParser(description="Renderiza un SVG y lo compara con una imagen de referencia.")
    parser.add_argument("svg", type=Path, help="SVG a evaluar")
    parser.add_argument("reference", type=Path, help="Imagen de referencia (PNG/JPEG)")
    parser.add_argument("-o", "--output", type=Path, default=Path("comparacion.png"),
                        help="PNG de comparacion lado a lado (default: comparacion.png)")
    parser.add_argument("--ink-mask", type=int, default=128,
                        help="Umbral de tinta para IoU (default: 128)")
    parser.add_argument("--render", type=Path, default=None,
                        help="PNG rasterizado (default: <salida>_render.png)")
    return parser.parse_args()


def find_chrome():
    for directory in TRUSTED_BIN_DIRS:
        for candidate in CHROME_CANDIDATES:
            path = Path(directory) / candidate
            if path.is_file() and os.access(path, os.X_OK):
                return str(path)
    raise SystemExit("No se encontro Chromium/Chrome en /usr/bin, /usr/local/bin ni /bin")


def has_external_css(value):
    if "@import" in value.lower() or "javascript:" in value.lower() or "expression(" in value.lower():
        return True
    return any(not target.strip().startswith("#") for target in URL_ATTR_RE.findall(value))


def load_svg(svg_path):
    """Lee y sanitiza: rechaza contenido activo o referencias externas."""
    if svg_path.stat().st_size > MAX_SVG_BYTES:
        raise SystemExit(f"SVG demasiado grande (máximo {MAX_SVG_BYTES // (1024 * 1024)} MiB)")
    text = svg_path.read_text()
    lowered_text = text.lower()
    if "<!doctype" in lowered_text or "<!entity" in lowered_text:
        raise SystemExit("SVG rechazado: no se aceptan DOCTYPE/ENTITY")
    if "<?xml-stylesheet" in lowered_text:
        raise SystemExit("SVG rechazado: no se acepta xml-stylesheet")
    try:
        root = ET.fromstring(text)
    except ET.ParseError as exc:
        raise SystemExit(f"SVG invalido: {exc}") from exc
    for elem in root.iter():
        tag = elem.tag.rsplit("}", 1)[-1].lower()
        if tag in BLOCKED_SVG_TAGS:
            raise SystemExit(f"SVG rechazado: elemento <{tag}> no permitido")
        for name, value in elem.attrib.items():
            attr = name.rsplit("}", 1)[-1].lower()
            if attr.startswith("on"):
                raise SystemExit(f"SVG rechazado: atributo de evento '{attr}' no permitido")
            if attr == "style":
                raise SystemExit("SVG rechazado: atributo style no permitido")
            lowered = value.strip().lower()
            if attr in ("href", "src") and not lowered.startswith(
                ("#", "data:image/png", "data:image/jpeg", "data:image/gif", "data:image/webp")
            ):
                raise SystemExit(f"SVG rechazado: referencia externa en '{attr}'")
            if has_external_css(value):
                raise SystemExit(f"SVG rechazado: CSS externo en atributo '{attr}'")
        if elem.text and has_external_css(elem.text):
            raise SystemExit("SVG rechazado: CSS externo en contenido")
    return text


def write_bytes_atomic(path, data):
    """Escribe con temporal en el mismo directorio y replace (no sigue symlinks)."""
    fd, tmp_name = tempfile.mkstemp(prefix=".compare_svg-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
        os.chmod(tmp_name, 0o644)
        os.replace(tmp_name, path)
    except BaseException:
        Path(tmp_name).unlink(missing_ok=True)
        raise


def render_svg(svg_text, width, height, png_path):
    """Rasteriza el SVG a exactamente width x height usando Chromium headless."""
    if width * height > MAX_PIXELS:
        raise SystemExit(f"Dimensiones demasiado grandes: {width}x{height}")
    with tempfile.TemporaryDirectory(prefix="compare_svg_") as work_dir:
        work = Path(work_dir)
        os.chmod(work, 0o755)
        svg_file = work / "input.svg"
        svg_file.write_text(svg_text)
        os.chmod(svg_file, 0o644)
        # El SVG se carga como <img> (sin scripts ni recursos externos) dentro de
        # un HTML con CSP; si somos root, Chromium baja a 'nobody'.
        html_file = work / "render.html"
        html_file.write_text(
            "<!doctype html><meta charset=\"utf-8\">"
            "<meta http-equiv=\"Content-Security-Policy\" "
            "content=\"default-src 'none'; img-src file:; style-src 'unsafe-inline'\">"
            "<style>html,body{margin:0;padding:0;overflow:hidden}img{display:block}</style>"
            f"<img src=\"{svg_file.as_uri()}\" width=\"{width}\" height=\"{height}\">"
        )
        os.chmod(html_file, 0o644)
        profile_dir = work / "profile"
        profile_dir.mkdir(mode=0o700)
        shot = profile_dir / "render.png"
        command = [find_chrome(), "--headless"]
        run_kwargs = {}
        env = {
            "PATH": "/usr/bin:/bin",
            "HOME": str(profile_dir),
            "XDG_CONFIG_HOME": str(profile_dir / ".config"),
            "XDG_CACHE_HOME": str(profile_dir / ".cache"),
            "XDG_DATA_HOME": str(profile_dir / ".local" / "share"),
        }
        if os.geteuid() == 0:
            try:
                nobody = pwd.getpwnam("nobody")
            except KeyError as exc:
                raise SystemExit("No se pudo bajar privilegios: falta el usuario nobody") from exc
            os.chown(profile_dir, nobody.pw_uid, nobody.pw_gid)
            run_kwargs = {"user": nobody.pw_uid, "group": nobody.pw_gid}
            command.append("--no-sandbox")
        command += [
            "--disable-gpu", "--hide-scrollbars", "--disable-crash-reporter", "--disable-breakpad",
            "--disable-background-networking", "--disable-component-update", "--disable-remote-fonts",
            "--disable-sync", "--disable-extensions", "--disable-plugins",
            "--no-first-run", "--disable-features=Translate",
            "--host-resolver-rules=MAP * ~NOTFOUND",
            "--proxy-server=http://127.0.0.1:1", "--proxy-bypass-list=<-loopback>",
            "--force-device-scale-factor=1", f"--user-data-dir={profile_dir}",
            f"--window-size={width},{height}", f"--screenshot={shot}", html_file.as_uri(),
        ]
        subprocess.run(command, check=True, capture_output=True, text=True,
                       timeout=CHROME_TIMEOUT, env=env, **run_kwargs)
        if not shot.is_file():
            raise SystemExit("Chromium completo sin generar la captura")
        write_bytes_atomic(png_path, shot.read_bytes())


def load_pair(svg, reference, render_path):
    with Image.open(reference) as opened:
        width, height = opened.size
        if width * height > MAX_PIXELS:
            raise SystemExit(f"Imagen de referencia demasiado grande: {width}x{height}")
        reference_img = opened.convert("RGB")
    svg_text = load_svg(svg)
    render_svg(svg_text, width, height, render_path)
    with Image.open(render_path) as opened_render:
        render_img = opened_render.convert("RGB")
    if render_img.size != (width, height):
        raise SystemExit(f"El render salio {render_img.size}, se esperaba {(width, height)}")
    return reference_img, render_img


def compute_metrics(reference_img, render_img, ink_mask):
    ref = np.array(reference_img.convert("L"), dtype=np.float64)
    out = np.array(render_img.convert("L"), dtype=np.float64)
    abs_diff = np.abs(ref - out)
    metrics = {
        "mae": float(abs_diff.mean()),
        "psnr": float(10.0 * np.log10(255.0 ** 2 / max((abs_diff ** 2).mean(), 1e-12))),
    }
    try:
        from skimage.metrics import structural_similarity
        metrics["ssim"] = float(structural_similarity(ref, out, data_range=255))
    except ImportError:
        metrics["ssim"] = None
    ink_ref, ink_out = ref < ink_mask, out < ink_mask
    union = (ink_ref | ink_out).sum()
    metrics["iou"] = float((ink_ref & ink_out).sum() / union) if union else 1.0
    return metrics, abs_diff


def build_comparison(reference_img, render_img, abs_diff, output_path):
    width, height = reference_img.size
    canvas = Image.new("RGB", (width * 3, height), "white")
    canvas.paste(reference_img, (0, 0))
    canvas.paste(render_img, (width, 0))
    boost = np.clip(abs_diff * 4.0, 0, 255).astype(np.uint8)
    # Fondo blanco, desviaciones en rojo proporcionales a la diferencia x4
    diff_rgb = np.stack([np.full_like(boost, 255), 255 - boost, 255 - boost], axis=-1)
    canvas.paste(Image.fromarray(diff_rgb, "RGB"), (width * 2, 0))
    buffer = io.BytesIO()
    canvas.save(buffer, format="PNG")
    write_bytes_atomic(output_path, buffer.getvalue())


def main():
    args = parse_args()
    if not args.svg.is_file() or not args.reference.is_file():
        raise SystemExit("SVG o imagen de referencia inexistente")
    render_path = args.render or args.output.with_name(args.output.stem + "_render.png")
    reference_img, render_img = load_pair(args.svg, args.reference, render_path)
    metrics, abs_diff = compute_metrics(reference_img, render_img, args.ink_mask)
    build_comparison(reference_img, render_img, abs_diff, args.output)
    print(f"Referencia : {args.reference}")
    print(f"SVG        : {args.svg}")
    print(f"Render     : {render_path}")
    print(f"Comparacion: {args.output} (izq: referencia | centro: render | der: diff x4 en rojo)")
    print(f"SSIM       : {metrics['ssim']:.5f}" if metrics["ssim"] is not None else "SSIM       : n/a")
    print(f"PSNR       : {metrics['psnr']:.2f} dB")
    print(f"MAE        : {metrics['mae']:.3f} niveles (0-255)")
    print(f"IoU tinta  : {metrics['iou']:.4f} (umbral {args.ink_mask})")


if __name__ == "__main__":
    main()
