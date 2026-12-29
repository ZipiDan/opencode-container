#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

"""Vectoriza una imagen (line art, logos, ilustraciones en grises) a SVG usando Potrace.

Capas:
  1. Fondo (opcional, rect blanco).
  2. Sombra/gris: silueta de todo lo que no es papel (g < paper_threshold), rellena con la
     mediana de los grises medios detectados.
  3. Tinta: pixeles oscuros (g < ink_threshold), rellenos de negro.

La imagen se reescala antes de trazar para que Potrace resuelva mejor detalles finos.
"""
import argparse
import html
import math
import os
import re
import subprocess
import tempfile
from pathlib import Path

import numpy as np
from PIL import Image

# Resolver potrace solo en directorios del sistema: PATH puede incluir el venv
# del proyecto (/workspace/python/bin), escribible por un repo no confiable.
TRUSTED_BIN_DIRS = ("/usr/bin", "/usr/local/bin", "/bin")
MAX_INPUT_BYTES = 50 * 1024 * 1024
MAX_PIXELS = 50_000_000
MAX_SCALED_PIXELS = 100_000_000
MAX_SCALE = 4
DEFAULT_COLORS = 24
MAX_COLORS = 64
KMEANS_SAMPLE = 60000
KNN_CHUNK = 100000
POTRACE_TIMEOUT = 60
COLOR_RE = re.compile(r"^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$")


def find_potrace():
    for directory in TRUSTED_BIN_DIRS:
        candidate = Path(directory) / "potrace"
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    raise SystemExit("No se encontró potrace en /usr/bin, /usr/local/bin ni /bin")


def parse_args():
    parser = argparse.ArgumentParser(description="Convierte una imagen a SVG vectorial con Potrace.")
    parser.add_argument("image", type=Path, help="Imagen de entrada (PNG, JPEG, ...)")
    parser.add_argument("-o", "--output", type=Path, help="SVG de salida (por defecto: <imagen>.svg)")
    parser.add_argument("--scale", type=int, default=2, help="Factor de reescalado antes de trazar (default: 2)")
    parser.add_argument("--ink-threshold", type=int, default=None,
                        help="Umbral de tinta 0-255 (default: Otsu automatico)")
    parser.add_argument("--paper-threshold", type=int, default=248,
                        help="Pixeles >= este valor se consideran papel (default: 248)")
    parser.add_argument("--mode", choices=("contours", "tones", "color"), default=None,
                        help="Modo: contours (solo tinta), tones (tinta+grises, default), color")
    parser.add_argument("--color", action="store_true", help="Alias de --mode color")
    parser.add_argument("--colors", type=int, default=None,
                        help=f"Colores de la paleta en modo color (2-{MAX_COLORS}; default {DEFAULT_COLORS})")
    parser.add_argument("--flat", action="store_true", help="Alias de --mode contours")
    parser.add_argument("--fill", default=None, help="Color de la capa de grises (default: mediana detectada)")
    parser.add_argument("--background", default="#ffffff", help="Color de fondo, o 'none' (default: #ffffff)")
    parser.add_argument("--turdsize", type=int, default=2, help="Potrace -t: descarta manchas menores (default: 2)")
    parser.add_argument("--alphamax", type=float, default=1.0, help="Potrace -a: suavidad de esquinas (default: 1.0)")
    parser.add_argument("--opttolerance", type=float, default=0.4,
                        help="Potrace -O: tolerancia de optimizacion (default: 0.4)")
    return parser.parse_args()


def otsu_threshold(gray):
    """Umbral binario de Otsu para una imagen en escala de grises (uint8)."""
    hist = np.bincount(gray.ravel(), minlength=256).astype(np.float64)
    total = hist.sum()
    sum_all = np.dot(np.arange(256), hist)
    weight_bg = 0.0
    sum_bg = 0.0
    best_var = -1.0
    best_t = 127
    for t in range(256):
        weight_bg += hist[t]
        if weight_bg == 0:
            continue
        weight_fg = total - weight_bg
        if weight_fg == 0:
            break
        sum_bg += t * hist[t]
        mean_bg = sum_bg / weight_bg
        mean_fg = (sum_all - sum_bg) / weight_fg
        var_between = weight_bg * weight_fg * (mean_bg - mean_fg) ** 2
        if var_between > best_var:
            best_var = var_between
            best_t = t
    return best_t


def write_pbm(mask, path):
    """Guarda una mascara booleana (True = tinta) en formato PBM P4."""
    height, width = mask.shape
    packed = np.packbits(mask, axis=1)
    with open(path, "wb") as handle:
        handle.write(f"P4\n{width} {height}\n".encode())
        handle.write(packed.tobytes())


def trace_mask(mask, work_dir, name, args, potrace):
    """Ejecuta Potrace sobre una mascara y devuelve los elementos <path> generados."""
    pbm_path = Path(work_dir) / f"{name}.pbm"
    svg_path = Path(work_dir) / f"{name}.svg"
    write_pbm(mask, pbm_path)
    subprocess.run(
        [potrace, str(pbm_path), "-s", "-o", str(svg_path), "--flat",
         "-t", str(args.turdsize), "-a", str(args.alphamax), "-O", str(args.opttolerance)],
        check=True,
        capture_output=True,
        text=True,
        timeout=POTRACE_TIMEOUT,
    )
    svg_text = svg_path.read_text()
    return re.findall(r"<path[^>]*/>", svg_text, flags=re.DOTALL)


def gray_to_hex(value):
    value = round(value)
    return f"#{value:02x}{value:02x}{value:02x}"


def layer_group(paths, width, height, scale, fill):
    transform = f"translate(0,{height}) scale({0.1 / scale:.6f},{-0.1 / scale:.6f})"
    body = "\n".join(paths)
    return (f'<g transform="{transform}" fill="{html.escape(fill, quote=True)}" stroke="none">\n'
            f"{body}\n"
            f"</g>")


def validate_options(args):
    if args.scale < 1 or args.scale > MAX_SCALE:
        raise SystemExit(f"--scale debe estar entre 1 y {MAX_SCALE}")
    if args.colors is not None and not 2 <= args.colors <= MAX_COLORS:
        raise SystemExit(f"--colors debe estar entre 2 y {MAX_COLORS}")
    for name, value in (("--ink-threshold", args.ink_threshold), ("--paper-threshold", args.paper_threshold)):
        if value is not None and not 0 <= value <= 255:
            raise SystemExit(f"{name} debe estar entre 0 y 255")
    if args.turdsize < 0:
        raise SystemExit("--turdsize debe ser >= 0")
    if not math.isfinite(args.alphamax) or args.alphamax < 0:
        raise SystemExit("--alphamax debe ser un número finito >= 0")
    if not math.isfinite(args.opttolerance) or args.opttolerance <= 0:
        raise SystemExit("--opttolerance debe ser un número finito > 0")
    if args.fill is not None and not COLOR_RE.match(args.fill):
        raise SystemExit("--fill debe ser un color hex (#rgb, #rrggbb o #rrggbbaa)")
    if args.background.lower() != "none" and not COLOR_RE.match(args.background):
        raise SystemExit("--background debe ser un color hex o 'none'")


def write_text_atomic(path, text):
    """Escribe con temporal en el mismo directorio y replace (no sigue symlinks)."""
    fd, tmp_name = tempfile.mkstemp(prefix=".img2svg-", dir=path.parent)
    try:
        with os.fdopen(fd, "w") as handle:
            handle.write(text)
        os.chmod(tmp_name, 0o644)
        os.replace(tmp_name, path)
    except BaseException:
        Path(tmp_name).unlink(missing_ok=True)
        raise


def resolve_mode(args):
    selected = set()
    if args.mode:
        selected.add(args.mode)
    if args.flat:
        selected.add("contours")
    if args.color or args.colors is not None:
        selected.add("color")
    if len(selected) > 1:
        raise SystemExit("Los modos --mode/--flat/--color son excluyentes entre sí")
    return next(iter(selected)) if selected else "tones"


def color_layers(rgb, scale, ncolors):
    """KMeans para los N colores principales + KNN (NearestNeighbors) para asignar.

    Devuelve (fondo dominante, capas de color) para Potrace.
    """
    try:
        from sklearn.cluster import KMeans
        from sklearn.neighbors import NearestNeighbors
    except ImportError as exc:
        raise SystemExit("El modo color requiere scikit-learn (python3-sklearn)") from exc
    scaled = rgb.resize((rgb.width * scale, rgb.height * scale), Image.LANCZOS)
    pixels = np.asarray(scaled, dtype=np.float32).reshape(-1, 3)
    rng = np.random.default_rng(0)
    if len(pixels) > KMEANS_SAMPLE:
        sample = pixels[rng.choice(len(pixels), KMEANS_SAMPLE, replace=False)]
    else:
        sample = pixels
    model = KMeans(n_clusters=ncolors, random_state=0, n_init="auto").fit(sample)
    palette = np.clip(np.rint(model.cluster_centers_), 0, 255).astype(np.uint8)
    # KNN (k=1): cada píxel se asigna al centroide de color más cercano.
    neighbors = NearestNeighbors(n_neighbors=1, algorithm="brute", metric="euclidean")
    neighbors.fit(model.cluster_centers_)
    labels = np.empty(len(pixels), dtype=np.int32)
    for start in range(0, len(pixels), KNN_CHUNK):
        chunk = pixels[start:start + KNN_CHUNK]
        indices = neighbors.kneighbors(chunk, return_distance=False)
        labels[start:start + len(chunk)] = indices[:, 0]
    labels = labels.reshape(scaled.height, scaled.width)
    counts = np.bincount(labels.ravel(), minlength=ncolors)
    order = [i for i in np.argsort(-counts) if counts[i] > 0]
    if not order:
        raise SystemExit("La cuantización no devolvió colores")
    red, green, blue = palette[order[0]]
    dominant_fill = f"#{red:02x}{green:02x}{blue:02x}"
    layers = []
    # El color dominante va como rect de fondo; el resto se pinta por área decreciente.
    for index in order[1:]:
        red, green, blue = palette[index]
        layers.append((f"color{index}", labels == index, f"#{red:02x}{green:02x}{blue:02x}", None))
    return dominant_fill, layers


def main():
    args = parse_args()
    validate_options(args)
    mode = resolve_mode(args)
    color_mode = mode == "color"
    source = args.image
    output = args.output or source.with_suffix(".svg")
    if not source.is_file():
        raise SystemExit(f"No existe la imagen: {source}")
    if source.stat().st_size > MAX_INPUT_BYTES:
        raise SystemExit(f"Imagen demasiado grande (máximo {MAX_INPUT_BYTES // (1024 * 1024)} MiB)")

    with Image.open(source) as opened:
        width, height = opened.size
        if width * height > MAX_PIXELS:
            raise SystemExit(f"Imagen demasiado grande: {width}x{height} supera {MAX_PIXELS} píxeles")
        if width * height * args.scale * args.scale > MAX_SCALED_PIXELS:
            raise SystemExit(f"La escala {args.scale} supera el máximo de {MAX_SCALED_PIXELS} píxeles")
        rgb = opened.convert("RGB")

    color_background = None
    if color_mode:
        color_background, layers = color_layers(rgb, args.scale, args.colors or DEFAULT_COLORS)
        ink_threshold = None
    else:
        scaled = rgb.convert("L").resize((width * args.scale, height * args.scale), Image.LANCZOS)
        gray = np.array(scaled)
        ink_threshold = args.ink_threshold if args.ink_threshold is not None else otsu_threshold(gray)
        ink_mask = gray < ink_threshold
        if not ink_mask.any():
            raise SystemExit("No se detectaron pixeles de tinta; baja --ink-threshold")

        layers = []
        if mode == "tones":
            mid_mask = (gray >= ink_threshold) & (gray < args.paper_threshold)
            if mid_mask.sum() > 0.002 * gray.size:
                body_mask = gray < args.paper_threshold
                mid_value = float(np.median(gray[mid_mask]))
                fill = args.fill or gray_to_hex(mid_value)
                layers.append(("body", body_mask, fill, mid_value))
            elif args.fill:
                layers.append(("body", gray < args.paper_threshold, args.fill, None))
        layers.append(("ink", ink_mask, "#000000", None))

    potrace = find_potrace()
    with tempfile.TemporaryDirectory(prefix="img2svg_") as work_dir:
        groups = []
        summary = []
        for name, mask, fill, mid_value in layers:
            paths = trace_mask(mask, work_dir, name, args, potrace)
            if not paths:
                continue
            groups.append(layer_group(paths, width, height, args.scale, fill))
            summary.append(f"{name}: {len(paths)} path(s), fill={fill}"
                           + (f" (gris medio {mid_value:.0f})" if mid_value is not None else ""))

    if color_background is not None:
        background_rect = (f'<rect width="{width}" height="{height}" '
                           f'fill="{html.escape(color_background, quote=True)}"/>\n')
    else:
        background_rect = "" if args.background.lower() == "none" else (
            f'<rect width="{width}" height="{height}" fill="{html.escape(args.background, quote=True)}"/>\n')
    svg = (
        '<svg xmlns="http://www.w3.org/2000/svg" '
        f'width="{width}" height="{height}" viewBox="0 0 {width} {height}">\n'
        f"{background_rect}"
        + "\n".join(groups)
        + "\n</svg>\n"
    )
    write_text_atomic(output, svg)
    mode_info = (f"colors={len(layers) + 1}" if color_mode
                 else f"mode={mode}, ink<{ink_threshold}, paper>={args.paper_threshold}")
    print(f"SVG: {output} ({len(svg):,} bytes, {width}x{height}, scale={args.scale}, "
          f"{mode_info})")
    for line in summary:
        print(f"  - {line}")


if __name__ == "__main__":
    main()
