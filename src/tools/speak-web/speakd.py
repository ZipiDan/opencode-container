#!/usr/bin/python3
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

"""speakd: servicio HTTP mínimo para el mini reproductor Web de speak.

Lee el puerto y el token sólo del entorno (SPEAK_WEB_PORT, SPEAK_WEB_TOKEN),
expone index.html más una API JSON que maneja el binario `speak`
(play/pause/resume/stop/status/state/seek/voices) dentro del mismo contenedor
y canjea el token de la URL inicial por una cookie de sesión HttpOnly.

Uso:
  SPEAK_WEB_PORT=4196 SPEAK_WEB_TOKEN=<hex> speakd
"""

import hashlib
import http.server
import json
import math
import os
import secrets
import subprocess
import sys
import threading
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
MAX_SEEK_SEGUNDOS = 86400  # cota superior razonable para /api/seek
SPEAK_TIMEOUT = 15  # segundos
SESSION_COOKIE = "speak_session"
HANDLER_TIMEOUT = 10  # segundos de espera por operación de socket
MAX_CONEXIONES = 16  # tope de conexiones HTTP simultáneas

CABECERAS_SEGURIDAD = {
    "Content-Security-Policy": (
        "default-src 'self'; style-src 'self' 'unsafe-inline'; "
        "script-src 'self' 'unsafe-inline'"
    ),
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
    "Cache-Control": "no-store",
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


_SESSION_SECRET: str | None = None
SESSION_SECRET_FILE = "session-secret"


def sessionSecret() -> str:
    """Secreto de sesión persistente en XDG_STATE_HOME (sobrevive reinicios).

    La cookie se deriva de este secreto, no del token efímero del launcher;
    abrir el enlace con token una vez alcanza para que la sesión siga válida
    mientras el estado del proyecto se conserve.
    """
    global _SESSION_SECRET
    if _SESSION_SECRET is not None:
        return _SESSION_SECRET
    estado = os.environ.get("XDG_STATE_HOME") or str(Path.home() / ".local" / "state")
    dir_speak = Path(estado) / "speak-web"
    ruta = dir_speak / SESSION_SECRET_FILE
    try:
        if ruta.is_file():
            valor = ruta.read_text(encoding="utf-8").strip()
            if len(valor) >= 32:
                _SESSION_SECRET = valor
                return valor
        dir_speak.mkdir(parents=True, exist_ok=True)
        os.chmod(dir_speak, 0o700)
        valor = secrets.token_hex(32)
        tmp = ruta.with_name(f"{SESSION_SECRET_FILE}.{os.getpid()}.tmp")
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as archivo:
            archivo.write(valor)
        os.replace(tmp, ruta)
        os.chmod(ruta, 0o600)
        _SESSION_SECRET = valor
        return valor
    except OSError:
        # Sin state escribible: cookie derivada del token actual (no persiste).
        token = os.environ.get("SPEAK_WEB_TOKEN", "")
        _SESSION_SECRET = f"token:{token}"
        return _SESSION_SECRET


def sessionCookieValue(secreto: str | None = None) -> str:
    """Valor de la cookie de sesión derivado del secreto persistente."""
    valor = secreto if secreto is not None else sessionSecret()
    return hashlib.sha256(f"speak-web-session:{valor}".encode()).hexdigest()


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
    """Ejecuta `speak` (reproducción y control) sin shell."""
    return runCommand("speak", args, texto)


def parseTextRequest(datos: dict) -> tuple[tuple[str, str, str] | None, tuple[int, dict] | None]:
    """Valida texto/idioma/voz de una petición de reproducción."""
    texto = datos.get("texto")
    if not isinstance(texto, str) or not texto.strip():
        return None, (400, {"error": "texto vacío"})
    try:
        largo = len(texto.encode("utf-8"))
    except UnicodeEncodeError:
        return None, (400, {"error": "texto inválido"})
    if largo > MAX_TEXTO:
        return None, (413, {"error": "texto demasiado largo"})

    lang = datos.get("lang", "es")
    if lang not in VOCES:
        return None, (400, {"error": "idioma inválido"})

    voz = datos.get("voz")
    if voz not in VOCES[lang]:
        return None, (400, {"error": "voz inválida para el idioma"})
    return (texto, lang, voz), None


def apiStatus(_handler: "SpeakHandler") -> tuple[int, dict]:
    """GET /api/status: estado del worker TTS."""
    ok, salida = runSpeak(["status"])
    return 200, {"ok": ok, "salida": salida, "activo": "sin reproducción activa" not in salida}


def apiState(_handler: "SpeakHandler") -> tuple[int, dict]:
    """GET /api/state: estado estructurado del worker y últimas 5 reproducciones."""
    ok, salida = runSpeak(["state"])
    if not ok:
        return 502, {"ok": False, "error": salida or "speak state falló"}
    try:
        datos = json.loads(salida)
    except json.JSONDecodeError:
        return 502, {"ok": False, "error": "respuesta de estado inválida"}
    if not isinstance(datos, dict):
        return 502, {"ok": False, "error": "respuesta de estado inválida"}
    return 200, datos


def apiVoices(_handler: "SpeakHandler") -> tuple[int, dict]:
    """GET /api/voices: voces disponibles según speak."""
    ok, salida = runSpeak(["voices"])
    return 200, {"ok": ok, "salida": salida}


def apiPlay(handler: "SpeakHandler") -> tuple[int, dict]:
    """POST /api/play: valida el pedido y reproduce el texto por stdin."""
    codigo, datos = handler.readJson()
    if codigo == 413:
        return 413, {"error": "texto demasiado largo"}
    if codigo == 415:
        return 415, {"error": "Content-Type debe ser application/json"}
    if datos is None:
        return 400, {"error": "cuerpo JSON inválido"}

    validado, error = parseTextRequest(datos)
    if error is not None:
        return error
    texto, lang, voz = validado
    ok, salida = runSpeak(["play", "--lang", lang, "--voice", voz, "--file", "-"], texto)
    return 200, {"ok": ok, "salida": salida}


def apiSeek(handler: "SpeakHandler") -> tuple[int, dict]:
    """POST /api/seek: reposiciona la reproducción activa en segundos."""
    codigo, datos = handler.readJson()
    if codigo == 413:
        return 413, {"error": "cuerpo demasiado grande"}
    if codigo == 415:
        return 415, {"error": "Content-Type debe ser application/json"}
    if datos is None:
        return 400, {"error": "cuerpo JSON inválido"}

    segundos = datos.get("segundos")
    if isinstance(segundos, bool) or not isinstance(segundos, (int, float)):
        return 400, {"error": "segundos inválido"}
    try:
        valor = float(segundos)
    except (OverflowError, ValueError):
        return 400, {"error": "segundos inválido"}
    if not math.isfinite(valor) or valor < 0 or valor > MAX_SEEK_SEGUNDOS:
        return 400, {"error": "segundos inválido"}
    ok, salida = runSpeak(["seek", f"{valor:.3f}"])
    return 200, {"ok": ok, "salida": salida}


def controlAction(comando: str):
    """Acción de un verbo de control (pause/resume/stop) sobre speak."""

    def accion(_handler: "SpeakHandler") -> tuple[int, dict]:
        ok, salida = runSpeak([comando])
        return 200, {"ok": ok, "salida": salida}

    return accion


class SpeakHandler(http.server.BaseHTTPRequestHandler):
    """Atiende la página (GET /) y la API JSON (/api/*, con token)."""

    server_version = "speakd/2.0"
    timeout = HANDLER_TIMEOUT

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
        try:
            ruta = urlsplit(self.path).path
        except ValueError:
            return self.sendJson(400, {"error": "ruta inválida"})
        if ruta == "/":
            if metodo != "GET":
                return self.sendJson(405, {"error": "método no permitido"})
            return self.sendPage()
        if not ruta.startswith("/api/"):
            return self.sendJson(404, {"error": "no encontrado"})
        modo_auth = self.authMode()
        if modo_auth is None:
            return self.sendJson(401, {"error": "no autorizado"})
        if metodo != "GET" and modo_auth == "cookie" and not self.csrfValido():
            return self.sendJson(403, {"error": "origen no permitido"})
        entrada = RUTAS.get(ruta)
        if entrada is None:
            return self.sendJson(404, {"error": "no encontrado"})
        esperado, accion = entrada
        if metodo != esperado:
            return self.sendJson(405, {"error": "método no permitido"})
        codigo, datos = accion(self)
        self.sendJson(codigo, datos)

    def authMode(self) -> str | None:
        self._cookie_legacy = False
        esperado = os.environ.get("SPEAK_WEB_TOKEN", "")
        if not esperado:
            return None
        recibido = self.headers.get("X-Speak-Token", "")
        if recibido and secrets.compare_digest(recibido.encode("utf-8"), esperado.encode("utf-8")):
            return "header"
        cookie = self.sessionCookie()
        if not cookie:
            return None
        esperado_cookie = sessionCookieValue()
        if secrets.compare_digest(cookie.encode("utf-8"), esperado_cookie.encode("utf-8")):
            return "cookie"
        # Cookie de sesión antigua derivada del token: se acepta y se migra al
        # secreto persistente en la respuesta (así el navegador no queda roto).
        cookie_legacy = sessionCookieValue(esperado)
        if secrets.compare_digest(cookie.encode("utf-8"), cookie_legacy.encode("utf-8")):
            self._cookie_legacy = True
            return "cookie"
        return None

    def csrfValido(self) -> bool:
        """Exige header no simple y origen del reproductor para peticiones con cookie."""
        if self.headers.get("X-Speak-CSRF") != "1":
            return False
        host = (self.headers.get("Host") or "").strip().lower()
        if not host:
            return False
        for cabecera in ("Origin", "Referer"):
            valor = self.headers.get(cabecera)
            if not valor:
                continue
            try:
                parte = urlsplit(valor)
            except ValueError:
                return False
            return parte.scheme in ("http", "https") and (parte.netloc or "").lower() == host
        return False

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
        """Lee el cuerpo JSON: (200, dict), (400, None), (413, None) o (415, None)."""
        tipo = (self.headers.get("Content-Type") or "").split(";", 1)[0].strip().lower()
        if tipo != "application/json":
            # El cuerpo queda sin leer: no reutilizar la conexión keep-alive.
            self.close_connection = True
            return 415, None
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
        except (json.JSONDecodeError, UnicodeDecodeError, ValueError, RecursionError):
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
        cookie = sessionCookieValue()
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
        if getattr(self, "_cookie_legacy", False):
            self.send_header(
                "Set-Cookie",
                f"{SESSION_COOKIE}={sessionCookieValue()}; HttpOnly; SameSite=Strict; Path=/",
            )
            self._cookie_legacy = False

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


RUTAS = {
    "/api/status": ("GET", apiStatus),
    "/api/state": ("GET", apiState),
    "/api/voices": ("GET", apiVoices),
    "/api/play": ("POST", apiPlay),
    "/api/seek": ("POST", apiSeek),
    "/api/pause": ("POST", controlAction("pause")),
    "/api/resume": ("POST", controlAction("resume")),
    "/api/stop": ("POST", controlAction("stop")),
}


class ServidorAcotado(http.server.ThreadingHTTPServer):
    """ThreadingHTTPServer con tope de conexiones simultáneas."""

    daemon_threads = True
    allow_reuse_address = True

    def __init__(
        self,
        direccion: tuple[str, int],
        handler: type[http.server.BaseHTTPRequestHandler],
        max_conexiones: int = MAX_CONEXIONES,
    ):
        super().__init__(direccion, handler)
        self._cupo = threading.BoundedSemaphore(max(1, max_conexiones))

    def process_request(self, request, client_address) -> None:
        if not self._cupo.acquire(blocking=False):
            self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self._cupo.release()
            raise

    def process_request_thread(self, request, client_address) -> None:
        try:
            super().process_request_thread(request, client_address)
        finally:
            self._cupo.release()


def makeServer(
    host: str,
    puerto: int,
    handler: type[http.server.BaseHTTPRequestHandler] = SpeakHandler,
    max_conexiones: int = MAX_CONEXIONES,
) -> ServidorAcotado:
    """Crea el servidor multihilo acotado (los tests usan puerto efímero = 0)."""
    return ServidorAcotado((host, puerto), handler, max_conexiones)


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
