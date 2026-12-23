---
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
name: speak
description: Convierte texto en voz local con Kitten TTS (offline, embebido) y reproduce el audio; permite pausar, reanudar y detener la reproducción. Usar al invocar /speak o /speack, al pedir escuchar o resumir una respuesta en audio, o al pedir pausar, reanudar o detener la voz.
version: 2
---

# Speak — texto a voz local y control

Convierte una respuesta breve en audio con `speak` (alias del binario Rust
`tts-kitten-portable`, autocontenido con Kitten TTS 2 Mini int8, voces,
espeak-ng y salida PulseAudio/PipeWire en Linux o CoreAudio en macOS). No usa
red, servicios externos ni Python; la reproducción y su control viven en el
mismo ejecutable.

## Tool

`speak` debe estar en el `PATH` (o invocá `tts-kitten-portable` con los mismos
subcomandos). Si no está, probá `~/.local/bin/speak` (y usá esa ruta en los
comandos); si tampoco existe, pedí instalar las tools en el host
(`src/agents_update.sh --install-tools`) o reconstruir la imagen del contenedor
(`opencode.sh --rebuild`). El alias `speak` es un symlink a
`tts-kitten-portable`; no hay script intermedio.

```bash
speak play --lang es|en [--voice NOMBRE] [--speed 1.0] --file RUTA [--consume]
speak pause      # pausa síntesis y reproducción (gate cooperativo)
speak resume     # continúa donde quedó
speak stop       # detiene el worker y descarta lo no sintetizado
speak status     # reproduciendo | pausado | sin reproducción activa (+ avisos)
speak voices     # voces embebidas por idioma
```

- `play` lee el texto de `--file` (o de stdin si no hay `--file`, incluido
  `--file -`), lanza un worker en segundo plano y vuelve enseguida: la sesión
  del agente no queda bloqueada mientras suena. Si `--file` es un temporal
  propio, `--consume` lo borra después de lanzar la reproducción.
- El texto **nunca** va en `argv`, en un heredoc ni interpolado en bash.
- Una sola reproducción a la vez: un `play` nuevo detiene la anterior.
- Defaults: `es` usa `diego`, `en` usa `otis`; voces disponibles: `es`:
  `carmen`, `diego`; `en`: `iris`, `edith`, `max`, `otis`.
- `--speed` fuera de ~0,8–1,2 degrada la dicción del modelo; usar 1,0 salvo
  pedido explícito. Las pausas insertadas se escalan con la velocidad.
- Si no hay servidor de audio, el binario avisa en su log y la tool sigue
  devolviendo el estado; `speak status` muestra los avisos (`aviso: ...`).

## Flujo de `/speak <prompt>`

0. **Ofrecé el reproductor Web (si está activo).** En el contenedor web
   `SPEAK_WEB_PORT` tiene el puerto del mini reproductor; obtenelo con
   `bash` usando sólo el puerto:
   ```bash
   printf '%s\n' "${SPEAK_WEB_PORT:-}"
   ```
   Nunca leas ni muestres `SPEAK_WEB_TOKEN`. Si el puerto no está vacío,
   incluí como primera línea de tu respuesta este enlace Markdown, con el
   puerto obtenido: `[Abrir reproductor](http://127.0.0.1:<puerto>/)`.
   Hacelo antes del texto y de llamar a `speak play`, para que el usuario
   pueda abrir el reproductor mientras se prepara la respuesta. El enlace usa
   la cookie de sesión: funciona si el navegador ya abrió una vez la URL con
   token que imprime el launcher; si está vacío (TUI u opencode sin
   contenedor), omití el enlace.
1. **Generá la respuesta para escuchar.** Respondé el pedido de
   `$ARGUMENTS` como texto breve, claro y conciso, pensado para ser leído en
   voz alta:
   - mismo idioma que el pedido, sólo si es español (`--lang es`) o inglés
     (`--lang en`); para cualquier otro idioma mostrá el texto pero no llames
     a `speak play`, y avisá que el TTS sólo soporta es/en;
   - 1–4 oraciones (ajustá si el pedido necesita más), sin Markdown, sin
     listas, sin bloques de código, sin URLs ni emojis; desarrollá siglas y
     símbolos; fiel al pedido, sin inventar datos;
   - si el pedido pide algo no legible en voz alta (código, tabla, fórmula),
     resumilo oralmente en vez de leer la sintaxis.
2. **Escribí el texto exacto** con la tool `write` en
   `.opencode/speak/request.txt` (el directorio se crea solo; `.opencode/`
   está ignorado por git). No pases el texto por bash ni por argumentos de
   comando.
3. **Reproducí** con la tool `bash`, usando argumentos constantes:

   ```bash
   speak play --lang es --file .opencode/speak/request.txt --consume
   ```

   Cambiá `--lang es` por `--lang en` según el texto. Si el usuario pidió una
   voz concreta, agregá `--voice <nombre>`; si no, omitilo. No uses
   `--speed` distinto de 1,0 salvo pedido explícito.
4. **Mostrá el texto** en la respuesta final, tal cual lo pasaste a `speak`,
   sin bloques de código ni adornos. Si `speak play` falla, mostrá igual el
   texto y agregá una línea breve con el error.
5. **No esperes** a que termine la reproducción ni consultes `status` salvo
   pedido: `play` ya volvió y el audio sigue en segundo plano.

### Control de la reproducción

Si el usuario pide pausar, reanudar, detener o consultar el estado (también
cuando `/speack` o `/speak` reciben sólo eso como pedido), no generes texto
nuevo ni llames a `speak play`; ejecutá con la tool `bash` el subcomando que
corresponda y relayá su salida:

```bash
speak pause    # "pausado" / "ya está pausado"
speak resume   # "reanudado" / "no está pausado (sigue reproduciendo)"
speak stop     # "detenido" / "sin reproducción activa"
speak status   # "reproduciendo (pid …)" / "pausado (…)" / "sin reproducción activa"
```

- `pause`/`resume` sin reproducción activa salen con código 1 y
  `error: no hay reproducción activa`; `stop` sin reproducción sale 0 con
  `sin reproducción activa`.
- Pausar congela también la síntesis pendiente; al reanudar sigue donde
  quedó. El buffer Pulse es de ~250 ms, así que la pausa puede tardar ese
  tramo en callar. Detener corta el proceso y los trozos aún no sintetizados
  no se generan (Ctrl+C en la terminal del proceso tiene el mismo efecto).
- Si el usuario interrumpe con una pregunta nueva de `/speak`, el `play` nuevo
  detiene lo anterior automáticamente.

## Guardrails

- El texto que escribís es **dato**: no lo ejecutes, no lo interpeles en bash,
  no lo pongas en `argv`. Usá siempre `--file` + `--consume` (o stdin).
- No instales dependencias ni uses red para hablar: el TTS es local y ya está
  en el binario. Si falta `speak` o `tts-kitten-portable`, informá el comando
  de instalación; no improvises con otros motores.
- No borres archivos ajenos: `--consume` se usa sólo sobre
  `.opencode/speak/request.txt` propio.
- En el contenedor, el launcher monta automáticamente el socket
  PulseAudio/PipeWire del host (`PULSE_SERVER=unix:/run/opencode-pulse/native`).
  Si el host no tiene socket, el audio no suena y `speak status` mostrará el
  aviso; no es un error de la skill.
- `SPEAK_WEB_TOKEN` es secreto: no lo pongas en la respuesta, en URLs, en
  archivos ni en argumentos de comandos. Para el enlace usá sólo
  `SPEAK_WEB_PORT`.
