# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

"""Tests de speakd con un `speak` falso en PATH (sin audio real)."""

import json
import os
import stat
import sys
import tempfile
import threading
import time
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
elif comando == "voices":
    print("es (por defecto: diego):\\n  - carmen\\n  - diego")
elif comando in ("pause", "resume", "stop"):
    print({"pause": "pausado", "resume": "reanudado", "stop": "detenido"}[comando])
else:
    print("comando desconocido: " + comando, file=sys.stderr)
    sys.exit(2)
"""

# `tts-kitten-portable` falso: escribe dos trozos WAV y anuncia cada uno.
TTS_FALSO = """\
#!/usr/bin/python3
import json
import os
import sys
import wave

log_dir = os.environ["FAKE_SPEAK_DIR"]
with open(os.path.join(log_dir, "tts-argv.jsonl"), "a", encoding="utf-8") as log:
    log.write(json.dumps(sys.argv[1:], ensure_ascii=False) + "\\n")

sys.stdin.buffer.read()
args = sys.argv[1:]
out_dir = args[args.index("--out-dir") + 1]
os.makedirs(out_dir, exist_ok=True)
print("tts-kitten-portable: idioma=es voz=diego trozos=2 max_chars=200 speed=1 hilos=4 reproducir=no", flush=True)
for indice, frames in ((1, 2400), (2, 4800)):
    ruta = os.path.join(out_dir, f"chunk-{indice:03d}.wav")
    with wave.open(ruta, "wb") as salida:
        salida.setnchannels(1)
        salida.setsampwidth(2)
        salida.setframerate(24000)
        salida.writeframes(b"\\x00\\x00" * frames)
    print(
        f"trozo {indice:03d}: 10 chars, 12 fonemas, {frames / 24000:.2f}s audio, "
        "1 ms synth, RTF 0.01, pausa 50 ms",
        flush=True,
    )
print("wavs en " + os.path.join(out_dir, "combined.wav"), flush=True)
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
        for nombre, contenido in (
            ("speak", SPEAK_FALSO),
            ("tts-kitten-portable", TTS_FALSO),
        ):
            binario = cls.fake_dir / nombre
            binario.write_text(contenido, encoding="utf-8")
            binario.chmod(binario.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

        cls.env_patch = mock.patch.dict(
            os.environ,
            {
                "PATH": f"{cls.fake_dir}:{os.environ.get('PATH', '')}",
                "SPEAK_WEB_TOKEN": TOKEN,
                "FAKE_SPEAK_DIR": str(cls.fake_dir),
            },
        )
        cls.env_patch.start()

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

    def pedir(self, ruta, metodo="GET", cuerpo=None, token=TOKEN, cookie=None):
        datos = None
        if cuerpo is not None:
            datos = cuerpo if isinstance(cuerpo, bytes) else json.dumps(cuerpo).encode("utf-8")
        pedido = urllib.request.Request(self.base + ruta, data=datos, method=metodo)
        if token is not None:
            pedido.add_header("X-Speak-Token", token)
        if cookie is not None:
            pedido.add_header("Cookie", cookie)
        if datos is not None:
            pedido.add_header("Content-Type", "application/json")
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

    def esperar_job(self, job_id, limite=100):
        for _ in range(limite):
            codigo, estado = self.pedir(f"/api/synth/{job_id}")
            self.assertEqual(codigo, 200)
            if estado["listo"]:
                return estado
            time.sleep(0.05)
        self.fail("la síntesis no terminó a tiempo")

    def limpiar_registro(self):
        for nombre in ("argv.jsonl", "stdin.bin", "activo", "tts-argv.jsonl"):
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

    # --- página ------------------------------------------------------------

    def test_pagina_sin_token(self):
        with urllib.request.urlopen(self.base + "/", timeout=10) as respuesta:
            self.assertEqual(respuesta.status, 200)
            self.assertIn("text/html", respuesta.headers["Content-Type"])
            self.assertEqual(
                respuesta.headers["X-Content-Type-Options"], "nosniff"
            )
            self.assertEqual(respuesta.headers["Referrer-Policy"], "no-referrer")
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
        # El popup se abre desde el click y comparte la cookie de sesión.
        self.assertIn('window.open("/"', html)
        self.assertIn("window.close()", html)
        self.assertIn("popup=yes", html)
        # Progreso y saltos de ±10/5 segundos.
        self.assertIn('id="progreso"', html)
        self.assertIn('data-saltar="-10"', html)
        self.assertIn('data-saltar="-5"', html)
        self.assertIn('data-saltar="5"', html)
        self.assertIn('data-saltar="10"', html)
        # Reproduce por trozos a medida que llegan.
        self.assertIn("/api/synth/", html)
        self.assertIn("duracionTotal", html)

    # --- estado y voces ----------------------------------------------------

    def test_status_activo(self):
        (self.fake_dir / "activo").touch()
        try:
            codigo, datos = self.pedir("/api/status")
        finally:
            (self.fake_dir / "activo").unlink()
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["activo"])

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

    # --- synth + audio -----------------------------------------------------

    def test_synth_genera_trozos_y_audio_con_range(self):
        self.limpiar_registro()
        texto = "hola síntesis"
        codigo, datos = self.pedir(
            "/api/synth",
            metodo="POST",
            cuerpo={"texto": texto, "lang": "es", "voz": "diego"},
        )
        self.assertEqual(codigo, 200)
        self.assertTrue(datos["ok"])
        job_id = datos["job"]
        estado = self.esperar_job(job_id)
        self.assertTrue(estado["ok"])
        self.assertEqual(len(estado["chunks"]), 2)
        self.assertAlmostEqual(estado["duracion_total"], 0.3, places=2)
        self.assertEqual(estado["chunks"][0]["url"], f"/api/audio/{job_id}/1")
        args = json.loads(
            (self.fake_dir / "tts-argv.jsonl").read_text(encoding="utf-8").splitlines()[-1]
        )
        self.assertIn("--no-play", args)
        self.assertNotIn(texto, " ".join(args))

        audio_url = estado["chunks"][0]["url"]
        codigo, _ = self.pedir(audio_url, token=None)
        self.assertEqual(codigo, 401)

        cookie = self.cookie_sesion()
        pedido = urllib.request.Request(self.base + audio_url)
        pedido.add_header("Cookie", cookie)
        with urllib.request.urlopen(pedido, timeout=10) as respuesta:
            self.assertEqual(respuesta.status, 200)
            self.assertEqual(respuesta.headers["Content-Type"], "audio/wav")
            self.assertEqual(respuesta.headers["Accept-Ranges"], "bytes")
            cuerpo = respuesta.read()
        self.assertTrue(cuerpo.startswith(b"RIFF"))

        pedido = urllib.request.Request(self.base + audio_url)
        pedido.add_header("Cookie", cookie)
        pedido.add_header("Range", "bytes=0-3")
        with urllib.request.urlopen(pedido, timeout=10) as respuesta:
            self.assertEqual(respuesta.status, 206)
            self.assertEqual(respuesta.headers["Content-Range"], f"bytes 0-3/{len(cuerpo)}")
            self.assertEqual(respuesta.read(), b"RIFF")

    def test_cancelar_job(self):
        codigo, datos = self.pedir(
            "/api/synth",
            metodo="POST",
            cuerpo={"texto": "hola", "lang": "es", "voz": "diego"},
        )
        self.assertEqual(codigo, 200)
        job_id = datos["job"]
        codigo, respuesta = self.pedir(f"/api/synth/{job_id}/cancel", metodo="POST")
        self.assertEqual(codigo, 200)
        self.assertTrue(respuesta["ok"])
        codigo, _ = self.pedir("/api/synth/00000000000000000000000000000000")
        self.assertEqual(codigo, 404)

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

    def test_metodo_no_permitido(self):
        codigo, datos = self.pedir("/api/play", metodo="GET")
        self.assertEqual(codigo, 405)
        self.assertIn("error", datos)

    def test_ruta_desconocida(self):
        codigo, _ = self.pedir("/api/no-existe")
        self.assertEqual(codigo, 404)


if __name__ == "__main__":
    unittest.main()
