# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

"""Tests de speakd con un `speak` falso en PATH (sin audio real)."""

import hashlib
import json
import os
import socket
import stat
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from typing import ClassVar
from unittest import mock

RAIZ = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(RAIZ))

import speakd

TOKEN = "0123456789abcdef0123456789abcdef"

# `speak` falso: registra argv y stdin en FAKE_SPEAK_DIR y responde por comando.
SPEAK_FALSO = """\
#!/usr/bin/python3
import json
import os
import sys

log_dir = os.environ["FAKE_SPEAK_DIR"]
with open(os.path.join(log_dir, "argv.jsonl"), "a", encoding="utf-8") as log:
    log.write(json.dumps(sys.argv[1:], ensure_ascii=False) + "\\n")

comando = sys.argv[1] if len(sys.argv) > 1 else ""
if comando == "play":
    with open(os.path.join(log_dir, "stdin.bin"), "wb") as salida:
        salida.write(sys.stdin.buffer.read())
    print("reproduciendo (pid 1234)")
elif comando == "status":
    if os.path.exists(os.path.join(log_dir, "activo")):
        print("reproduciendo (pid 1234)")
    else:
        print("sin reproducción activa")
elif comando == "state":
    ruta = os.path.join(log_dir, "estado.json")
    if os.path.exists(ruta):
        with open(ruta, encoding="utf-8") as entrada:
            print(entrada.read())
    else:
        print(json.dumps({"ok": True, "activo": False, "pausado": False, "job": None, "historial": []}))
elif comando == "seek":
    print("reproduciendo desde " + sys.argv[2] + " s (pid 1234, idioma=es, voz=diego)")
elif comando == "voices":
    print("es (por defecto: diego):\\n  - carmen\\n  - diego")
elif comando in ("pause", "resume", "stop"):
    print({"pause": "pausado", "resume": "reanudado", "stop": "detenido"}[comando])
else:
    print("comando desconocido: " + comando, file=sys.stderr)
    sys.exit(2)
"""


class SilentHandler(speakd.SpeakHandler):
    """Handler sin logs de acceso para mantener limpia la salida de los tests."""

    def log_message(self, format, *args):
        pass


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """Permite inspeccionar el 303 que canjea el token por la cookie."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class CapturingHandler(speakd.SpeakHandler):
    """Handler que conserva los logs para verificar qué se registra."""

    mensajes: ClassVar[list[str]] = []

    def log_message(self, format, *args):
        type(self).mensajes.append(format % args)


class SpeakdTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.fake_dir = Path(cls.tmp.name)
        binario = cls.fake_dir / "speak"
        binario.write_text(SPEAK_FALSO, encoding="utf-8")
        binario.chmod(binario.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

        cls.env_patch = mock.patch.dict(
            os.environ,
            {
                "PATH": f"{cls.fake_dir}:{os.environ.get('PATH', '')}",
                "SPEAK_WEB_TOKEN": TOKEN,
                "FAKE_SPEAK_DIR": str(cls.fake_dir),
                "XDG_STATE_HOME": str(cls.fake_dir / "state"),
            },
        )
        cls.env_patch.start()
        speakd._SESSION_SECRET = None

        cls.server = speakd.makeServer("127.0.0.1", 0, SilentHandler)
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()
        cls.base = f"http://127.0.0.1:{cls.server.server_address[1]}"

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        cls.thread.join(timeout=5)
        cls.env_patch.stop()
        cls.tmp.cleanup()

    def pedir(
        self,
        ruta,
        metodo="GET",
        cuerpo=None,
        token=TOKEN,
        cookie=None,
        headers=None,
        tipo="application/json",
    ):
        datos = None
        if cuerpo is not None:
            datos = cuerpo if isinstance(cuerpo, bytes) else json.dumps(cuerpo).encode("utf-8")
        pedido = urllib.request.Request(self.base + ruta, data=datos, method=metodo)
        if token is not None:
            pedido.add_header("X-Speak-Token", token)
        if cookie is not None:
            pedido.add_header("Cookie", cookie)
        if datos is not None and tipo is not None:
            pedido.add_header("Content-Type", tipo)
        for nombre, valor in (headers or {}).items():
            pedido.add_header(nombre, valor)
        try:
            with urllib.request.urlopen(pedido, timeout=10) as respuesta:
                return respuesta.status, json.loads(respuesta.read())
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read())

    def canjear_token(self):
        opener = urllib.request.build_opener(NoRedirect)
        pedido = urllib.request.Request(self.base + "/?token=" + TOKEN)
        try:
            opener.open(pedido, timeout=10)
        except urllib.error.HTTPError as error:
            return error
        self.fail("el canje del token debía responder con una redirección")

    def cookie_sesion(self):
        return self.canjear_token().headers["Set-Cookie"].split(";", 1)[0]

    def limpiar_registro(self):
        for nombre in ("argv.jsonl", "stdin.bin", "activo", "estado.json"):
            (self.fake_dir / nombre).unlink(missing_ok=True)

    def ultimo_argv(self):
        lineas = (self.fake_dir / "argv.jsonl").read_text(encoding="utf-8").splitlines()
        return json.loads(lineas[-1])

    # --- autenticación -----------------------------------------------------

    def test_sin_token_es_401(self):
        codigo, datos = self.pedir("/api/status", token=None)
        self.assertEqual(codigo, 401)
        self.assertEqual(datos, {"error": "no autorizado"})

    def test_token_incorrecto_es_401(self):
        codigo, datos = self.pedir("/api/status", token="token-malo")
        self.assertEqual(codigo, 401)
        self.assertEqual(datos, {"error": "no autorizado"})

    def test_token_valido_es_200(self):
        codigo, datos = self.pedir("/api/status")
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])
        self.assertFalse(datos["activo"])
        self.assertIn("sin reproducción activa", datos["salida"])

    def test_state_requiere_autenticacion(self):
        codigo, _ = self.pedir("/api/state", token=None)
        self.assertEqual(codigo, 401)

    def test_token_canjea_por_cookie_httponly(self):
        respuesta = self.canjear_token()
        self.assertEqual(respuesta.code, 303)
        self.assertEqual(respuesta.headers["Location"], "/")
        set_cookie = respuesta.headers["Set-Cookie"]
        self.assertIn("speak_session=", set_cookie)
        self.assertIn("HttpOnly", set_cookie)
        self.assertIn("SameSite=Strict", set_cookie)
        self.assertNotIn(TOKEN, set_cookie)

    def test_cookie_valida_es_200(self):
        codigo, datos = self.pedir("/api/status", token=None, cookie=self.cookie_sesion())
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])

    def test_cookie_incorrecta_es_401(self):
        codigo, datos = self.pedir("/api/status", token=None, cookie="speak_session=malo")
        self.assertEqual(codigo, 401)
        self.assertEqual(datos, {"error": "no autorizado"})

    def test_token_invalido_en_url_es_401(self):
        codigo, datos = self.pedir("/?token=token-malo", token=None)
        self.assertEqual(codigo, 401)
        self.assertEqual(datos, {"error": "no autorizado"})

    def test_cookie_persiste_aunque_cambie_el_token(self):
        cookie = self.cookie_sesion()
        with mock.patch.dict(os.environ, {"SPEAK_WEB_TOKEN": "token-nuevo-de-otro-arranque"}):
            codigo, datos = self.pedir("/api/state", token=None, cookie=cookie)
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])

    def test_cookie_legacy_se_migra_a_secreto_persistente(self):
        legacy = hashlib.sha256(f"speak-web-session:{TOKEN}".encode()).hexdigest()
        pedido = urllib.request.Request(self.base + "/api/state")
        pedido.add_header("Cookie", f"speak_session={legacy}")
        with urllib.request.urlopen(pedido, timeout=10) as respuesta:
            self.assertEqual(respuesta.status, 200)
            set_cookie = respuesta.headers.get("Set-Cookie", "")
        self.assertIn("speak_session=", set_cookie)
        self.assertIn("HttpOnly", set_cookie)
        cookie_nueva = set_cookie.split(";", 1)[0]
        self.assertNotEqual(cookie_nueva, f"speak_session={legacy}")
        codigo, _ = self.pedir("/api/state", token=None, cookie=cookie_nueva)
        self.assertEqual(codigo, 200)

    # --- CSRF / validación de origen ---------------------------------------

    def test_post_con_cookie_sin_csrf_es_403(self):
        self.limpiar_registro()
        cookie = self.cookie_sesion()
        codigo, datos = self.pedir(
            "/api/pause",
            metodo="POST",
            token=None,
            cookie=cookie,
            headers={"Origin": self.base},
        )
        self.assertEqual(codigo, 403)
        self.assertIn("error", datos)
        self.assertFalse((self.fake_dir / "argv.jsonl").exists())

    def test_post_con_cookie_y_origen_ajeno_es_403(self):
        cookie = self.cookie_sesion()
        codigo, _ = self.pedir(
            "/api/stop",
            metodo="POST",
            token=None,
            cookie=cookie,
            headers={"X-Speak-CSRF": "1", "Origin": "http://127.0.0.1:3000"},
        )
        self.assertEqual(codigo, 403)

    def test_post_con_cookie_y_referer_ajeno_es_403(self):
        cookie = self.cookie_sesion()
        codigo, _ = self.pedir(
            "/api/resume",
            metodo="POST",
            token=None,
            cookie=cookie,
            headers={"X-Speak-CSRF": "1", "Referer": "https://evil.example/pagina"},
        )
        self.assertEqual(codigo, 403)

    def test_post_con_cookie_csrf_y_origen_ok(self):
        cookie = self.cookie_sesion()
        codigo, datos = self.pedir(
            "/api/pause",
            metodo="POST",
            token=None,
            cookie=cookie,
            headers={"X-Speak-CSRF": "1", "Origin": self.base},
        )
        self.assertEqual(codigo, 200)
        self.assertIn("pausado", datos["salida"])

    def test_post_con_cookie_csrf_y_referer_ok(self):
        cookie = self.cookie_sesion()
        codigo, datos = self.pedir(
            "/api/pause",
            metodo="POST",
            token=None,
            cookie=cookie,
            headers={"X-Speak-CSRF": "1", "Referer": self.base + "/"},
        )
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])

    def test_post_con_token_header_no_exige_csrf(self):
        codigo, datos = self.pedir("/api/pause", metodo="POST")
        self.assertEqual(codigo, 200)
        self.assertIn("pausado", datos["salida"])

    # --- página ------------------------------------------------------------

    def test_pagina_sin_token(self):
        with urllib.request.urlopen(self.base + "/", timeout=10) as respuesta:
            self.assertEqual(respuesta.status, 200)
            self.assertIn("text/html", respuesta.headers["Content-Type"])
            self.assertEqual(
                respuesta.headers["X-Content-Type-Options"], "nosniff"
            )
            self.assertEqual(respuesta.headers["Referrer-Policy"], "no-referrer")
            self.assertEqual(respuesta.headers["Cache-Control"], "no-store")
            self.assertIn(
                "default-src 'self'", respuesta.headers["Content-Security-Policy"]
            )
            html = respuesta.read().decode("utf-8")
        self.assertIn("<!DOCTYPE html>", html)

    def test_token_no_aparece_en_log(self):
        CapturingHandler.mensajes.clear()
        server = speakd.makeServer("127.0.0.1", 0, CapturingHandler)
        hilo = threading.Thread(target=server.serve_forever, daemon=True)
        hilo.start()
        try:
            base = f"http://127.0.0.1:{server.server_address[1]}"
            with urllib.request.urlopen(base + "/?token=" + TOKEN, timeout=10) as respuesta:
                self.assertEqual(respuesta.status, 200)
        finally:
            server.shutdown()
            server.server_close()
            hilo.join(timeout=5)
        logs = "\n".join(CapturingHandler.mensajes)
        self.assertIn("GET /", logs)
        self.assertNotIn(TOKEN, logs)
        self.assertNotIn("token=", logs)

    def test_index_html_autocontenido_y_seguro(self):
        html = (RAIZ / "index.html").read_text(encoding="utf-8")
        # Sin recursos externos: nada de http(s):// más allá de comentarios.
        self.assertNotRegex(html, r"""(src|href)\s*=\s*["']https?://""")
        self.assertNotIn("@import", html)
        # La sesión vive en una cookie HttpOnly: la página no maneja el token.
        self.assertNotIn("sessionStorage", html)
        self.assertNotIn("X-Speak-Token", html)
        self.assertNotIn("?token=", html)
        # La salida de speak se muestra como texto, nunca como HTML.
        self.assertIn("textContent", html)
        self.assertNotIn("innerHTML", html)
        # La API por cookie manda el header CSRF no simple y no cachea fetch.
        self.assertIn("X-Speak-CSRF", html)
        self.assertIn('cache: "no-store"', html)
        self.assertIn("sesión no válida", html)
        # El popup se abre desde el click y comparte la cookie de sesión.
        self.assertIn('window.open("/"', html)
        self.assertIn("window.close()", html)
        self.assertIn("popup=yes", html)
        # Progreso, saltos de ±10/5 segundos y seek sobre el worker real.
        self.assertIn('id="progreso"', html)
        self.assertIn('data-saltar="-10"', html)
        self.assertIn('data-saltar="-5"', html)
        self.assertIn('data-saltar="5"', html)
        self.assertIn('data-saltar="10"', html)
        self.assertIn("/api/state", html)
        self.assertIn("/api/seek", html)
        self.assertIn("/api/play", html)
        self.assertIn("historial", html)
        self.assertIn("chunks", html)
        self.assertNotIn("/api/synth", html)

    # --- estado y voces ----------------------------------------------------

    def test_status_activo(self):
        (self.fake_dir / "activo").touch()
        try:
            codigo, datos = self.pedir("/api/status")
        finally:
            (self.fake_dir / "activo").unlink()
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["activo"])

    def test_state_sin_reproduccion(self):
        self.limpiar_registro()
        codigo, datos = self.pedir("/api/state")
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])
        self.assertFalse(datos["activo"])
        self.assertIsNone(datos["job"])
        self.assertEqual(datos["historial"], [])
        self.assertEqual(self.ultimo_argv(), ["state"])

    def test_state_devuelve_worker_e_historial(self):
        self.limpiar_registro()
        estado = {
            "ok": True,
            "activo": True,
            "pausado": False,
            "job": {
                "pid": 1234,
                "lang": "es",
                "voice": "diego",
                "texto": "Hola mundo",
                "chunks": [
                    {"indice": 1, "texto": "Hola mundo", "chars": 10, "estado": "sonando", "audio_ms": 1000, "pausa_ms": 0}
                ],
                "chunk_actual": 1,
                "sintetizando": None,
                "progreso_ms": 250,
                "total_ms": 1000,
                "terminado": False,
                "error": "",
            },
            "historial": [
                {"texto": "Hola mundo", "lang": "es", "voice": "diego", "pid": 1234, "fecha_ms": 1766000000000}
            ],
        }
        (self.fake_dir / "estado.json").write_text(json.dumps(estado), encoding="utf-8")
        codigo, datos = self.pedir("/api/state")
        self.assertEqual(codigo, 200)
        self.assertEqual(datos, estado)
        self.assertEqual(self.ultimo_argv(), ["state"])

    def test_state_salida_invalida_es_502(self):
        self.limpiar_registro()
        (self.fake_dir / "estado.json").write_text("no es json", encoding="utf-8")
        codigo, datos = self.pedir("/api/state")
        self.assertEqual(codigo, 502)
        self.assertFalse(datos["ok"])

    def test_voices(self):
        codigo, datos = self.pedir("/api/voices")
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])
        self.assertIn("carmen", datos["salida"])
        self.assertEqual(self.ultimo_argv(), ["voices"])

    # --- play --------------------------------------------------------------

    def test_play_valido_usa_stdin_y_no_argv(self):
        self.limpiar_registro()
        texto = "hola ñandú, secreto-1234"
        codigo, datos = self.pedir(
            "/api/play",
            metodo="POST",
            cuerpo={"texto": texto, "lang": "es", "voz": "diego"},
        )
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])
        argv = self.ultimo_argv()
        self.assertEqual(argv, ["play", "--lang", "es", "--voice", "diego", "--file", "-"])
        self.assertNotIn(texto, " ".join(argv))
        self.assertEqual((self.fake_dir / "stdin.bin").read_bytes(), texto.encode("utf-8"))

    def test_play_idioma_invalido(self):
        codigo, datos = self.pedir(
            "/api/play", metodo="POST", cuerpo={"texto": "hola", "lang": "fr", "voz": "diego"}
        )
        self.assertEqual(codigo, 400)
        self.assertIn("error", datos)

    def test_play_voz_de_otro_idioma(self):
        codigo, _ = self.pedir(
            "/api/play", metodo="POST", cuerpo={"texto": "hola", "lang": "en", "voz": "carmen"}
        )
        self.assertEqual(codigo, 400)

    def test_play_voz_invalida(self):
        codigo, _ = self.pedir(
            "/api/play", metodo="POST", cuerpo={"texto": "hola", "lang": "es", "voz": "no-existe"}
        )
        self.assertEqual(codigo, 400)

    def test_play_texto_vacio(self):
        codigo, datos = self.pedir(
            "/api/play", metodo="POST", cuerpo={"texto": "", "lang": "es", "voz": "diego"}
        )
        self.assertEqual(codigo, 400)
        self.assertEqual(datos, {"error": "texto vacío"})

    def test_play_texto_demasiado_largo(self):
        # 32769 caracteres multibyte = 65538 bytes UTF-8 (> 65536).
        texto = "á" * 32769
        self.assertGreater(len(texto.encode("utf-8")), speakd.MAX_TEXTO)
        codigo, datos = self.pedir(
            "/api/play", metodo="POST", cuerpo={"texto": texto, "lang": "es", "voz": "diego"}
        )
        self.assertEqual(codigo, 413)
        self.assertEqual(datos, {"error": "texto demasiado largo"})

    def test_play_texto_en_el_limite(self):
        texto = "a" * speakd.MAX_TEXTO
        codigo, datos = self.pedir(
            "/api/play", metodo="POST", cuerpo={"texto": texto, "lang": "es", "voz": "diego"}
        )
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])

    def test_play_json_invalido(self):
        codigo, datos = self.pedir("/api/play", metodo="POST", cuerpo=b"{no es json")
        self.assertEqual(codigo, 400)
        self.assertEqual(datos, {"error": "cuerpo JSON inválido"})

    def test_play_exige_content_type_json(self):
        for tipo in (None, "text/plain", "application/x-www-form-urlencoded"):
            codigo, datos = self.pedir(
                "/api/play",
                metodo="POST",
                cuerpo={"texto": "hola", "lang": "es", "voz": "diego"},
                tipo=tipo,
            )
            self.assertEqual(codigo, 415, tipo)
            self.assertIn("Content-Type", datos["error"])

    def test_play_acepta_content_type_con_charset(self):
        codigo, datos = self.pedir(
            "/api/play",
            metodo="POST",
            cuerpo={"texto": "hola", "lang": "es", "voz": "diego"},
            tipo="application/json; charset=utf-8",
        )
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])

    def test_play_rechaza_surrogate_aislado(self):
        crudo = b'{"texto":"\\ud800","lang":"es","voz":"diego"}'
        codigo, datos = self.pedir("/api/play", metodo="POST", cuerpo=crudo)
        self.assertEqual(codigo, 400)
        self.assertEqual(datos, {"error": "texto inválido"})

    # --- seek --------------------------------------------------------------

    def test_seek_valido_formatea_segundos(self):
        self.limpiar_registro()
        codigo, datos = self.pedir("/api/seek", metodo="POST", cuerpo={"segundos": 12.5})
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])
        self.assertIn("12.500", datos["salida"])
        self.assertEqual(self.ultimo_argv(), ["seek", "12.500"])

    def test_seek_rechaza_valores_invalidos(self):
        for cuerpo in (
            {"segundos": -1},
            {"segundos": "5"},
            {"segundos": True},
            {"segundos": None},
            {"segundos": 1e308},
            {"segundos": 10**400},
            {"segundos": speakd.MAX_SEEK_SEGUNDOS + 1},
            {},
        ):
            codigo, datos = self.pedir("/api/seek", metodo="POST", cuerpo=cuerpo)
            self.assertEqual(codigo, 400, cuerpo)
            self.assertIn("error", datos)

    def test_conexion_parcial_se_cierra_por_timeout(self):
        class HandlerCorto(speakd.SpeakHandler):
            timeout = 0.2

            def log_message(self, format, *args):
                pass

        server = speakd.makeServer("127.0.0.1", 0, HandlerCorto, max_conexiones=1)
        hilo = threading.Thread(target=server.serve_forever, daemon=True)
        hilo.start()
        try:
            with socket.create_connection(("127.0.0.1", server.server_address[1]), timeout=2) as sock:
                sock.sendall(b"GET / HTTP/1.1\r\n")
                sock.settimeout(2)
                try:
                    respuesta = sock.recv(1024)
                except ConnectionResetError:
                    respuesta = b""
            self.assertEqual(respuesta, b"")
        finally:
            server.shutdown()
            server.server_close()
            hilo.join(timeout=5)

    def test_seek_json_invalido(self):
        codigo, datos = self.pedir("/api/seek", metodo="POST", cuerpo=b"{no es json")
        self.assertEqual(codigo, 400)
        self.assertEqual(datos, {"error": "cuerpo JSON inválido"})

    # --- control -----------------------------------------------------------

    def test_pause_resume_stop(self):
        for ruta, esperado in (
            ("/api/pause", "pausado"),
            ("/api/resume", "reanudado"),
            ("/api/stop", "detenido"),
        ):
            codigo, datos = self.pedir(ruta, metodo="POST")
            self.assertEqual(codigo, 200)
            self.assertTrue(datos["ok"])
            self.assertIn(esperado, datos["salida"])

    # --- errores de ruta y método ------------------------------------------

    def test_synth_eliminado(self):
        codigo, _ = self.pedir("/api/synth", metodo="POST", cuerpo={"texto": "hola"})
        self.assertEqual(codigo, 404)
        codigo, _ = self.pedir("/api/audio/abc/1")
        self.assertEqual(codigo, 404)

    def test_metodo_no_permitido(self):
        codigo, datos = self.pedir("/api/play", metodo="GET")
        self.assertEqual(codigo, 405)
        self.assertIn("error", datos)

    def test_ruta_desconocida(self):
        codigo, _ = self.pedir("/api/no-existe")
        self.assertEqual(codigo, 404)


if __name__ == "__main__":
    unittest.main()
