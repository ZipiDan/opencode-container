#!/usr/bin/python3
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

"""speakd: servicio HTTP mínimo para el mini reproductor Web de speak.

Lee el puerto y el token sólo del entorno (SPEAK_WEB_PORT, SPEAK_WEB_TOKEN),
expone index.html más una API JSON que maneja el binario `speak`
(play/pause/resume/stop/status/voices) dentro del mismo contenedor y canjea
el token de la URL inicial por una cookie de sesión HttpOnly.

Uso:
  SPEAK_WEB_PORT=4196 SPEAK_WEB_TOKEN=<hex> speakd
"""

import hashlib
import http.server
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import threading
import uuid
import wave
from http.cookies import CookieError, SimpleCookie
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

# Voces embebidas por idioma (las mismas que reporta `speak voices`).
VOCES = {
    "es": ("carmen", "diego"),
    "en": ("iris", "edith", "max", "otis"),
}

MAX_TEXTO = 65536  # bytes UTF-8 del texto a reproducir
MAX_CUERPO = 1024 * 1024  # tope defensivo del cuerpo JSON completo
SPEAK_TIMEOUT = 15  # segundos
SESSION_COOKIE = "speak_session"
MAX_JOBS = 3  # últimos trabajos de síntesis conservados


class SynthJob:
    """Trabajo de síntesis incremental: los WAV de trozos se sirven al aparecer."""

    def __init__(self, job_id: str, directorio: Path):
        self.id = job_id
        self.directorio = directorio
        self.proceso: subprocess.Popen | None = None
        self.chunks: list[float] = []
        self.esperados = 0
        self.terminado = False
        self.error = ""


JOBS_LOCK = threading.Lock()
JOBS: dict[str, SynthJob] = {}
JOB_ACTIVO: str | None = None
_AUDIO_ROOT: Path | None = None

CABECERAS_SEGURIDAD = {
    "Content-Security-Policy": (
        "default-src 'self'; style-src 'self' 'unsafe-inline'; "
        "script-src 'self' 'unsafe-inline'"
    ),
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
}

# Página estática: junto al script (repo/tests) o en la ruta de instalación.
PAGINA_JUNTO_AL_SCRIPT = Path(__file__).resolve().parent / "index.html"
PAGINA_INSTALADA = Path("/usr/local/share/speak-web/index.html")


def paginaPath() -> Path | None:
    """Devuelve la primera index.html existente, o None."""
    for ruta in (PAGINA_JUNTO_AL_SCRIPT, PAGINA_INSTALADA):
        if ruta.is_file():
            return ruta
    return None


def sessionCookieValue(token: str) -> str:
    """Valor de la cookie de sesión derivado del token (nunca el token crudo)."""
    return hashlib.sha256(f"speak-web-session:{token}".encode()).hexdigest()


def runCommand(
    executable: str,
    args: list[str],
    texto: str | None = None,
    timeout: float = SPEAK_TIMEOUT,
) -> tuple[bool, str]:
    """Ejecuta un binario sin shell y devuelve (ok, stdout+stderr).

    El texto viaja por stdin (nunca por argv ni interpolado).
    """
    try:
        proceso = subprocess.run(
            [executable, *args],
            input=None if texto is None else texto.encode("utf-8"),
            capture_output=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return False, f"tiempo agotado esperando a {executable}"
    except OSError as error:
        return False, f"no se pudo ejecutar {executable}: {error}"
    salida = (proceso.stdout + proceso.stderr).decode("utf-8", "replace").strip()
    return proceso.returncode == 0, salida


def runSpeak(args: list[str], texto: str | None = None) -> tuple[bool, str]:
    """Ejecuta `speak` (control del worker TTS) sin shell."""
    return runCommand("speak", args, texto)


def parseTextRequest(datos: dict) -> tuple[tuple[str, str, str] | None, tuple[int, dict] | None]:
    """Valida texto/idioma/voz de una petición de reproducción o síntesis."""
    texto = datos.get("texto")
    if not isinstance(texto, str) or not texto.strip():
        return None, (400, {"error": "texto vacío"})
    if len(texto.encode("utf-8")) > MAX_TEXTO:
        return None, (413, {"error": "texto demasiado largo"})

    lang = datos.get("lang", "es")
    if lang not in VOCES:
        return None, (400, {"error": "idioma inválido"})

    voz = datos.get("voz")
    if voz not in VOCES[lang]:
        return None, (400, {"error": "voz inválida para el idioma"})
    return (texto, lang, voz), None


def audioRoot() -> Path:
    """Directorio temporal privado (0700) donde viven los trabajos de síntesis."""
    global _AUDIO_ROOT
    with JOBS_LOCK:
        if _AUDIO_ROOT is None:
            _AUDIO_ROOT = Path(tempfile.mkdtemp(prefix="speak-web-audio-"))
        return _AUDIO_ROOT


def duracionWav(ruta: Path) -> float | None:
    """Duración en segundos de un WAV, o None si todavía no es legible."""
    try:
        with wave.open(str(ruta), "rb") as wav:
            tasa = wav.getframerate()
            return wav.getnframes() / tasa if tasa > 0 else None
    except (OSError, wave.Error):
        return None


def detenerJob(job: SynthJob | None) -> None:
    """Termina el proceso de síntesis de un trabajo si sigue corriendo."""
    if job is None or job.proceso is None or job.proceso.poll() is not None:
        return
    job.proceso.terminate()
    try:
        job.proceso.wait(timeout=1)
    except subprocess.TimeoutExpired:
        job.proceso.kill()


def registrarJob(job: SynthJob) -> None:
    """Guarda el trabajo y elimina los más viejos (conserva MAX_JOBS)."""
    with JOBS_LOCK:
        JOBS[job.id] = job
        while len(JOBS) > MAX_JOBS:
            primero = next(iter(JOBS))
            if primero == job.id:
                break
            viejo = JOBS.pop(primero)
            shutil.rmtree(viejo.directorio, ignore_errors=True)


def leerSynth(job: SynthJob) -> None:
    """Lee la salida de `tts-kitten-portable` y registra cada trozo terminado."""
    global JOB_ACTIVO
    ultimas: list[str] = []
    proceso = job.proceso
    try:
        if proceso is not None and proceso.stdout is not None:
            for cruda in proceso.stdout:
                linea = cruda.decode("utf-8", "replace").rstrip()
                if not linea:
                    continue
                ultimas.append(linea)
                del ultimas[:-5]
                coincidencia = re.search(r"trozos=(\d+)", linea)
                if coincidencia:
                    with JOBS_LOCK:
                        job.esperados = int(coincidencia.group(1))
                coincidencia = re.match(r"trozo\s+(\d+):", linea)
                if coincidencia:
                    indice = int(coincidencia.group(1))
                    ruta = job.directorio / f"chunk-{indice:03d}.wav"
                    duracion = duracionWav(ruta)
                    if duracion is not None:
                        with JOBS_LOCK:
                            while len(job.chunks) < indice:
                                job.chunks.append(0.0)
                            job.chunks[indice - 1] = duracion
    except OSError as error:
        with JOBS_LOCK:
            job.error = f"error leyendo la síntesis: {error}"
    finally:
        codigo = proceso.wait() if proceso is not None else 1
        with JOBS_LOCK:
            job.terminado = True
            if codigo != 0 and not job.error:
                job.error = ultimas[-1] if ultimas else f"tts salió con código {codigo}"
            if JOB_ACTIVO == job.id:
                JOB_ACTIVO = None


def iniciarSynth(texto: str, lang: str, voz: str) -> tuple[int, dict]:
    """Arranca la síntesis incremental y devuelve enseguida el id del trabajo."""
    global JOB_ACTIVO
    with JOBS_LOCK:
        anterior = JOBS.get(JOB_ACTIVO) if JOB_ACTIVO else None
    detenerJob(anterior)

    job_id = uuid.uuid4().hex
    job = SynthJob(job_id, audioRoot() / job_id)
    try:
        job.directorio.mkdir(mode=0o700)
    except OSError as exc:
        return 500, {"ok": False, "error": f"no se pudo preparar el audio: {exc}"}

    try:
        proceso = subprocess.Popen(
            [
                "tts-kitten-portable",
                "--no-play",
                "--lang",
                lang,
                "--voice",
                voz,
                "--out-dir",
                str(job.directorio),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
    except OSError as exc:
        shutil.rmtree(job.directorio, ignore_errors=True)
        return 500, {"ok": False, "error": f"no se pudo iniciar la síntesis: {exc}"}

    job.proceso = proceso
    with JOBS_LOCK:
        JOB_ACTIVO = job.id
    registrarJob(job)
    hilo = threading.Thread(target=leerSynth, args=(job,), daemon=True)
    hilo.start()
    try:
        if proceso.stdin is not None:
            proceso.stdin.write(texto.encode("utf-8"))
            proceso.stdin.close()
    except (BrokenPipeError, OSError) as exc:
        detenerJob(job)
        with JOBS_LOCK:
            job.error = f"no se pudo enviar el texto: {exc}"
        return 500, {"ok": False, "error": job.error}
    return 200, {"ok": True, "job": job.id}


def estadoSynth(job_id: str) -> dict | None:
    """Estado JSON de un trabajo de síntesis, o None si no existe."""
    with JOBS_LOCK:
        job = JOBS.get(job_id)
        if job is None:
            return None
        chunks = [
            {"url": f"/api/audio/{job_id}/{indice + 1}", "duracion": duracion}
            for indice, duracion in enumerate(job.chunks)
            if duracion > 0
        ]
        return {
            "ok": not job.error,
            "job": job_id,
            "listo": job.terminado,
            "error": job.error,
            "esperados": job.esperados,
            "chunks": chunks,
            "duracion_total": round(sum(item["duracion"] for item in chunks), 3),
        }


def cancelarSynth(job_id: str) -> bool:
    """Cancela un trabajo de síntesis; devuelve False si no existe."""
    global JOB_ACTIVO
    with JOBS_LOCK:
        job = JOBS.get(job_id)
        if job is None:
            return False
        if not job.error:
            job.error = "cancelado"
        job.terminado = True
        if JOB_ACTIVO == job_id:
            JOB_ACTIVO = None
    detenerJob(job)
    return True


def parseRange(valor: str, total: int) -> tuple[int, int] | None:
    """Interpreta un único `Range: bytes=inicio-fin`, o None si es inválido."""
    if not valor.startswith("bytes=") or "," in valor or total <= 0:
        return None
    inicio_txt, _, fin_txt = valor[6:].partition("-")
    try:
        if inicio_txt == "":
            sufijo = int(fin_txt)
            if sufijo <= 0:
                return None
            inicio = max(0, total - sufijo)
            fin = total - 1
        else:
            inicio = int(inicio_txt)
            fin = int(fin_txt) if fin_txt else total - 1
    except ValueError:
        return None
    if inicio < 0 or inicio >= total or fin < inicio:
        return None
    return inicio, min(fin, total - 1)


def apiStatus(_handler: "SpeakHandler") -> tuple[int, dict]:
    """GET /api/status: estado del worker TTS."""
    ok, salida = runSpeak(["status"])
    return 200, {"ok": ok, "salida": salida, "activo": "sin reproducción activa" not in salida}


def apiVoices(_handler: "SpeakHandler") -> tuple[int, dict]:
    """GET /api/voices: voces disponibles según speak."""
    ok, salida = runSpeak(["voices"])
    return 200, {"ok": ok, "salida": salida}


def apiPlay(handler: "SpeakHandler") -> tuple[int, dict]:
    """POST /api/play: valida el pedido y reproduce el texto por stdin."""
    codigo, datos = handler.readJson()
    if codigo == 413:
        return 413, {"error": "texto demasiado largo"}
    if datos is None:
        return 400, {"error": "cuerpo JSON inválido"}

    validado, error = parseTextRequest(datos)
    if error is not None:
        return error
    texto, lang, voz = validado
    ok, salida = runSpeak(["play", "--lang", lang, "--voice", voz, "--file", "-"], texto)
    return 200, {"ok": ok, "salida": salida}


def apiSynth(handler: "SpeakHandler") -> tuple[int, dict]:
    """POST /api/synth: inicia la síntesis incremental para el reproductor Web."""
    codigo, datos = handler.readJson()
    if codigo == 413:
        return 413, {"error": "texto demasiado largo"}
    if datos is None:
        return 400, {"error": "cuerpo JSON inválido"}

    validado, error = parseTextRequest(datos)
    if error is not None:
        return error
    texto, lang, voz = validado
    return iniciarSynth(texto, lang, voz)


def controlAction(comando: str):
    """Acción de un verbo de control (pause/resume/stop) sobre speak."""

    def accion(_handler: "SpeakHandler") -> tuple[int, dict]:
        ok, salida = runSpeak([comando])
        return 200, {"ok": ok, "salida": salida}

    return accion


class SpeakHandler(http.server.BaseHTTPRequestHandler):
    """Atiende la página (GET /) y la API JSON (/api/*, con token)."""

    server_version = "speakd/1.0"

    def log_request(self, code: int | str = "-", size: int | str = "-") -> None:
        """Registra la petición sin query: el token viaja en ?token= al abrir la página."""
        self.log_message(
            '"%s %s %s" %s %s',
            self.command,
            urlsplit(self.path).path,
            self.request_version,
            str(code),
            str(size),
        )

    def do_GET(self) -> None:  # nombre impuesto por http.server
        self.dispatch("GET")

    def do_POST(self) -> None:  # nombre impuesto por http.server
        self.dispatch("POST")

    def dispatch(self, metodo: str) -> None:
        ruta = urlsplit(self.path).path
        if ruta == "/":
            if metodo != "GET":
                return self.sendJson(405, {"error": "método no permitido"})
            return self.sendPage()
        if not ruta.startswith("/api/"):
            return self.sendJson(404, {"error": "no encontrado"})
        if not self.isAuthorized():
            return self.sendJson(401, {"error": "no autorizado"})
        if ruta.startswith("/api/audio/"):
            if metodo != "GET":
                return self.sendJson(405, {"error": "método no permitido"})
            return self.sendAudio(ruta.removeprefix("/api/audio/"))
        if ruta.startswith("/api/synth/"):
            return self.dispatchSynth(ruta, metodo)
        entrada = RUTAS.get(ruta)
        if entrada is None:
            return self.sendJson(404, {"error": "no encontrado"})
        esperado, accion = entrada
        if metodo != esperado:
            return self.sendJson(405, {"error": "método no permitido"})
        codigo, datos = accion(self)
        self.sendJson(codigo, datos)

    def dispatchSynth(self, ruta: str, metodo: str) -> None:
        resto = ruta.removeprefix("/api/synth/")
        if resto.endswith("/cancel"):
            if metodo != "POST":
                return self.sendJson(405, {"error": "método no permitido"})
            job_id = resto.removesuffix("/cancel")
            if not cancelarSynth(job_id):
                return self.sendJson(404, {"error": "no encontrado"})
            return self.sendJson(200, {"ok": True})
        if metodo != "GET":
            return self.sendJson(405, {"error": "método no permitido"})
        estado = estadoSynth(resto)
        if estado is None:
            return self.sendJson(404, {"error": "no encontrado"})
        return self.sendJson(200, estado)

    def isAuthorized(self) -> bool:
        esperado = os.environ.get("SPEAK_WEB_TOKEN", "")
        if not esperado:
            return False
        recibido = self.headers.get("X-Speak-Token", "")
        if recibido and secrets.compare_digest(recibido.encode("utf-8"), esperado.encode("utf-8")):
            return True
        cookie = self.sessionCookie()
        esperado_cookie = sessionCookieValue(esperado)
        return bool(cookie) and secrets.compare_digest(
            cookie.encode("utf-8"), esperado_cookie.encode("utf-8")
        )

    def sessionCookie(self) -> str:
        """Valor de la cookie de sesión de la petición, o cadena vacía."""
        galletas = SimpleCookie()
        try:
            galletas.load(self.headers.get("Cookie", ""))
        except CookieError:
            return ""
        morsel = galletas.get(SESSION_COOKIE)
        return morsel.value if morsel else ""

    def readJson(self) -> tuple[int, dict | None]:
        """Lee el cuerpo JSON: (200, dict), (400, None) o (413, None) si excede el tope."""
        try:
            largo = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            return 400, None
        if largo <= 0:
            return 400, None
        if largo > MAX_CUERPO:
            # No se lee el cuerpo: se corta la conexión para no desincronizarla.
            self.close_connection = True
            return 413, None
        crudo = self.rfile.read(largo)
        try:
            datos = json.loads(crudo)
        except (json.JSONDecodeError, UnicodeDecodeError):
            return 400, None
        if not isinstance(datos, dict):
            return 400, None
        return 200, datos

    def sendJson(self, codigo: int, datos: dict) -> None:
        cuerpo = json.dumps(datos, ensure_ascii=False).encode("utf-8")
        self.sendResponse(codigo, "application/json; charset=utf-8", cuerpo)

    def sendPage(self) -> None:
        parametros = parse_qs(urlsplit(self.path).query)
        token = (parametros.get("token") or [""])[0]
        if token:
            esperado = os.environ.get("SPEAK_WEB_TOKEN", "")
            if not esperado or not secrets.compare_digest(token.encode("utf-8"), esperado.encode("utf-8")):
                return self.sendJson(401, {"error": "no autorizado"})
            return self.sendSessionRedirect()
        ruta = paginaPath()
        if ruta is None:
            return self.sendJson(500, {"error": "index.html no encontrado"})
        self.sendResponse(200, "text/html; charset=utf-8", ruta.read_bytes())

    def sendSessionRedirect(self) -> None:
        """Canjea el token de la URL por una cookie HttpOnly y redirige a `/`."""
        cookie = sessionCookieValue(os.environ.get("SPEAK_WEB_TOKEN", ""))
        self.send_response(303)
        self.send_header("Location", "/")
        self.send_header(
            "Set-Cookie",
            f"{SESSION_COOKIE}={cookie}; HttpOnly; SameSite=Strict; Path=/",
        )
        self.send_header("Content-Length", "0")
        self.sendSecurityHeaders()
        self.end_headers()

    def sendSecurityHeaders(self) -> None:
        for nombre, valor in CABECERAS_SEGURIDAD.items():
            self.send_header(nombre, valor)

    def sendBytes(
        self,
        codigo: int,
        tipo: str,
        cuerpo: bytes,
        extra: dict[str, str] | None = None,
    ) -> None:
        self.send_response(codigo)
        self.send_header("Content-Type", tipo)
        self.send_header("Content-Length", str(len(cuerpo)))
        for nombre, valor in (extra or {}).items():
            self.send_header(nombre, valor)
        self.sendSecurityHeaders()
        self.end_headers()
        self.wfile.write(cuerpo)

    def sendResponse(self, codigo: int, tipo: str, cuerpo: bytes) -> None:
        self.sendBytes(codigo, tipo, cuerpo)

    def sendAudio(self, referencia: str) -> None:
        """Sirve un WAV de trozo, con soporte de Range para seek del navegador."""
        partes = referencia.split("/")
        if len(partes) != 2 or not partes[1].isdigit():
            return self.sendJson(404, {"error": "no encontrado"})
        job_id, numero_txt = partes
        numero = int(numero_txt)
        with JOBS_LOCK:
            job = JOBS.get(job_id)
            if job is None or numero < 1 or numero > len(job.chunks) or job.chunks[numero - 1] <= 0:
                return self.sendJson(404, {"error": "no encontrado"})
            ruta = job.directorio / f"chunk-{numero:03d}.wav"
        try:
            datos = ruta.read_bytes()
        except OSError:
            return self.sendJson(404, {"error": "no encontrado"})
        rango = self.headers.get("Range")
        if rango:
            limites = parseRange(rango, len(datos))
            if limites is None:
                return self.sendBytes(
                    416,
                    "application/json; charset=utf-8",
                    json.dumps({"error": "rango inválido"}).encode("utf-8"),
                    {"Content-Range": f"bytes */{len(datos)}", "Accept-Ranges": "bytes"},
                )
            inicio, fin = limites
            parte = datos[inicio : fin + 1]
            return self.sendBytes(
                206,
                "audio/wav",
                parte,
                {
                    "Accept-Ranges": "bytes",
                    "Content-Range": f"bytes {inicio}-{fin}/{len(datos)}",
                },
            )
        self.sendBytes(200, "audio/wav", datos, {"Accept-Ranges": "bytes"})


RUTAS = {
    "/api/status": ("GET", apiStatus),
    "/api/voices": ("GET", apiVoices),
    "/api/play": ("POST", apiPlay),
    "/api/synth": ("POST", apiSynth),
    "/api/pause": ("POST", controlAction("pause")),
    "/api/resume": ("POST", controlAction("resume")),
    "/api/stop": ("POST", controlAction("stop")),
}


def makeServer(
    host: str,
    puerto: int,
    handler: type[http.server.BaseHTTPRequestHandler] = SpeakHandler,
) -> http.server.ThreadingHTTPServer:
    """Crea el servidor multihilo (los tests usan puerto efímero = 0)."""
    return http.server.ThreadingHTTPServer((host, puerto), handler)


def parsePort(valor: str) -> int | None:
    """Puerto TCP válido (1-65535) desde texto, o None."""
    if not valor.isdigit():
        return None
    numero = int(valor)
    return numero if 1 <= numero <= 65535 else None


def main() -> int:
    """Arranca speakd leyendo puerto y token sólo del entorno."""
    if not os.environ.get("SPEAK_WEB_TOKEN"):
        print("speakd: falta SPEAK_WEB_TOKEN", file=sys.stderr)
        return 1
    puerto = parsePort(os.environ.get("SPEAK_WEB_PORT", ""))
    if puerto is None:
        print("speakd: falta SPEAK_WEB_PORT o es inválido", file=sys.stderr)
        return 1

    servidor = makeServer("0.0.0.0", puerto)
    print(f"speakd escuchando en 0.0.0.0:{puerto}", file=sys.stderr, flush=True)
    try:
        servidor.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        servidor.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
