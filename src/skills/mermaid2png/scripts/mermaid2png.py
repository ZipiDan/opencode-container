#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

# mermaid2png.py — renderiza diagramas Mermaid (.mmd) a PNG y/o SVG localmente.
# Pipeline: npx @mermaid-js/mermaid-cli sobre el Chromium del sistema (sin servicios de terceros).
# SVG: mmdc con htmlLabels=false -> inline-svg.js (sanitiza, inlinea CSS, fondo blanco).
# Uso:  python3 mermaid2png.py caso_1c.mmd            -> caso_1c.png al lado
#       python3 mermaid2png.py caso_1c.mmd -o out.png -s 3
#       python3 mermaid2png.py caso_1c.mmd -f svg     -> caso_1c.svg al lado
import argparse
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

PUPPETEER_FLAGS = ["--no-sandbox", "--disable-setuid-sandbox", "--disable-gpu"]
SCRIPTS_DIR = Path(__file__).resolve().parent
INLINE_SVG_JS = SCRIPTS_DIR / "inline-svg.js"
MERMAID_SVG_CONFIG = {
    "theme": "default",
    "htmlLabels": False,
    "flowchart": {"htmlLabels": False, "useMaxWidth": False},
}
SVG_FORBIDDEN_TAGS = ("<style", "<script", "<foreignObject", "<iframe", "<object", "<embed")
SVG_FORBIDDEN_ARROWS = ("<marker", "marker-start=", "marker-mid=", "marker-end=")


def mmdcCommand() -> list[str]:
    """Usa el mmdc del sistema si está en PATH; si no, cae a npx (host)."""
    if shutil.which("mmdc"):
        return ["mmdc"]
    return ["npx", "--yes", "@mermaid-js/mermaid-cli"]


def runMmdc(args: list[str], label: str) -> None:
    """Ejecuta mmdc sin shell y convierte un fallo en RuntimeError legible."""
    cmd = [*mmdcCommand(), *args]
    result = subprocess.run(cmd, capture_output=True, text=True, timeout=300, check=False)
    if result.returncode != 0:
        tail = (result.stderr or result.stdout).strip().splitlines()[-5:]
        raise RuntimeError(f"{label}:\n  " + "\n  ".join(tail))


def writePuppeteerConfig(directory: Path) -> Path:
    """Config de puppeteer en el temporal: Chrome necesita --no-sandbox en contenedores."""
    cfg_path = directory / "puppeteer-config.json"
    cfg_path.write_text(json.dumps({"args": PUPPETEER_FLAGS}), encoding="utf-8")
    return cfg_path


def renderMmdToPng(mmd_path: Path, png_path: Path | None = None, scale: int = 2, background: str = "white") -> Path:
    """Genera el PNG desde un archivo .mmd. Si png_path es None, deriva el nombre."""
    if not mmd_path.is_file():
        raise FileNotFoundError(f"No existe el diagrama: {mmd_path}")
    out = png_path or mmd_path.with_suffix(".png")

    with tempfile.TemporaryDirectory(prefix="mermaid2png-") as tmp_dir:
        cfg_path = writePuppeteerConfig(Path(tmp_dir))
        runMmdc(
            [
                "-i",
                str(mmd_path),
                "-o",
                str(out),
                "-b",
                background,
                "-s",
                str(scale),
                "-p",
                str(cfg_path),
            ],
            f"mmdc fallo para {mmd_path}",
        )
        if not out.is_file():
            raise RuntimeError(f"mmdc no genero el PNG: {out}")
    return out


def assertSafeSvg(svg_path: Path, keep_arrows: bool = False) -> None:
    """Rechaza un SVG resultante con etiquetas activas (defensa en profundidad)."""
    text = svg_path.read_text(encoding="utf-8").lower()
    forbidden = list(SVG_FORBIDDEN_TAGS)
    if not keep_arrows:
        forbidden.extend(SVG_FORBIDDEN_ARROWS)
    bad = [token for token in forbidden if token.lower() in text]
    if bad:
        svg_path.unlink(missing_ok=True)
        raise RuntimeError("SVG resultante rechazado por verificacion: " + ", ".join(bad))


def renderMmdToSvg(
    mmd_path: Path,
    svg_path: Path | None = None,
    keep_arrows: bool = False,
    background: str = "white",
) -> Path:
    """Genera un SVG compatible con Inkscape desde un .mmd, sin servicios externos."""
    if not mmd_path.is_file():
        raise FileNotFoundError(f"No existe el diagrama: {mmd_path}")
    if not INLINE_SVG_JS.is_file():
        raise RuntimeError(f"Falta el helper {INLINE_SVG_JS}")
    node_path = shutil.which("node")
    if not node_path:
        raise RuntimeError("Falta 'node' en PATH (lo necesita inline-svg.js)")
    if not shutil.which("mmdc") and not shutil.which("npx"):
        raise RuntimeError("Falta 'mmdc' o 'npx' en PATH (los necesita mermaid-cli)")
    out = svg_path or mmd_path.with_suffix(".svg")

    with tempfile.TemporaryDirectory(prefix="mermaid-svg-") as tmp_dir:
        tmp = Path(tmp_dir)
        raw = tmp / "raw.svg"
        puppeteer_cfg = writePuppeteerConfig(tmp)
        mermaid_cfg = tmp / "mermaid-config.json"
        mermaid_cfg.write_text(json.dumps(MERMAID_SVG_CONFIG), encoding="utf-8")
        runMmdc(
            [
                "-p",
                str(puppeteer_cfg),
                "-c",
                str(mermaid_cfg),
                "-i",
                str(mmd_path),
                "-o",
                str(raw),
                "-b",
                background,
            ],
            f"mmdc (SVG) fallo para {mmd_path}",
        )
        if not raw.is_file():
            raise RuntimeError(f"mmdc no genero el SVG crudo: {raw}")

        node_cmd = [node_path, str(INLINE_SVG_JS), str(raw), str(out)]
        if keep_arrows:
            node_cmd.append("--keep-arrows")
        result = subprocess.run(node_cmd, capture_output=True, text=True, timeout=300, check=False)
        if result.returncode != 0 or not out.is_file():
            tail = (result.stderr or result.stdout).strip().splitlines()[-5:]
            raise RuntimeError(f"inline-svg fallo para {mmd_path}:\n  " + "\n  ".join(tail))
        assertSafeSvg(out, keep_arrows=keep_arrows)
    return out


def renderAllInDir(
    source_dir: Path,
    output_format: str = "png",
    scale: int = 2,
    keep_arrows: bool = False,
) -> list[Path]:
    """Renderiza cada .mmd encontrado recursivamente (ej: los 17 casos del repo)."""
    if not source_dir.is_dir():
        raise FileNotFoundError(f"No existe el directorio: {source_dir}")
    made: list[Path] = []
    for mmd in sorted(source_dir.rglob("*.mmd")):
        if output_format in ("png", "both"):
            made.append(renderMmdToPng(mmd, scale=scale))
        if output_format in ("svg", "both"):
            made.append(renderMmdToSvg(mmd, keep_arrows=keep_arrows))
    return made


def main():
    parser = argparse.ArgumentParser(description="Mermaid (.mmd) -> PNG/SVG local, sin servicios externos")
    parser.add_argument("mmd", nargs="*", type=Path, help="archivos .mmd a renderizar (o --all DIR)")
    parser.add_argument("-o", "--output", type=Path, help="salida PNG o SVG (solo con UN archivo y un formato)")
    parser.add_argument("-s", "--scale", type=int, default=2, help="factor de escala para PNG (def. 2)")
    parser.add_argument("-b", "--background", default="white", help="color de fondo (def. white)")
    parser.add_argument(
        "-f",
        "--format",
        choices=("png", "svg", "both"),
        default="png",
        help="formato de salida: png (def.), svg o both",
    )
    parser.add_argument(
        "--keep-arrows",
        action="store_true",
        help="conservar <marker> en SVG (no recomendado para Inkscape)",
    )
    parser.add_argument("--all", type=Path, metavar="DIR", help="renderizar todos los *.mmd de un directorio")
    args = parser.parse_args()

    try:
        if args.all and args.output:
            parser.error("-o no es valido con --all")
        if args.keep_arrows and args.format == "png":
            parser.error("--keep-arrows solo aplica con -f svg o -f both")
        if args.all:
            made = renderAllInDir(
                args.all,
                output_format=args.format,
                scale=args.scale,
                keep_arrows=args.keep_arrows,
            )
            for out in made:
                print(f"OK  {out}")
            return 0
        if not args.mmd:
            parser.error("indica al menos un archivo .mmd o usa --all DIR")
        if args.output and len(args.mmd) > 1:
            parser.error("-o solo es valido con un unico .mmd")
        if args.output and args.format == "both":
            parser.error("-o no es valido con -f both (las salidas usan el nombre del .mmd)")
        for mmd in args.mmd:
            outputs = []
            if args.format in ("png", "both"):
                outputs.append(
                    renderMmdToPng(
                        mmd,
                        png_path=args.output if args.output and args.format == "png" else None,
                        scale=args.scale,
                        background=args.background,
                    )
                )
            if args.format in ("svg", "both"):
                outputs.append(
                    renderMmdToSvg(
                        mmd,
                        svg_path=args.output if args.output and args.format == "svg" else None,
                        keep_arrows=args.keep_arrows,
                        background=args.background,
                    )
                )
            for out in outputs:
                print(f"OK  {mmd} -> {out}")
    except (RuntimeError, FileNotFoundError, OSError) as err:
        print(f"ERROR: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
