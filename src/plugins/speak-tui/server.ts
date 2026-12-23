// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

import { spawn } from "node:child_process"
import { accessSync, constants, readFileSync } from "node:fs"
import { homedir } from "node:os"
import { delimiter, join } from "node:path"
import { Plugin } from "@opencode/plugin"
import { SpeakRpc, type SpeakSalida, type SpeakStatus } from "./rpc.js"

const MAX_TEXTO_BYTES = 65536
const TIMEOUT_MS = 15000

const VOCES_POR_IDIOMA = {
  es: ["carmen", "diego"],
  en: ["iris", "edith", "max", "otis"],
} as const

type Idioma = keyof typeof VOCES_POR_IDIOMA
type EntradaPlay = { texto: string; lang: string; voz?: string }

function esEjecutable(ruta: string): boolean {
  try {
    accessSync(ruta, constants.X_OK)
    return true
  } catch {
    return false
  }
}

function buscarEnPath(nombre: string): string | undefined {
  const valor_path = process.env.PATH ?? ""
  for (const directorio of valor_path.split(delimiter)) {
    if (!directorio) continue
    const candidato = join(directorio, nombre)
    if (esEjecutable(candidato)) return candidato
  }
  return undefined
}

// Orden pedido por el contrato: SPEAK_BIN, luego speak en PATH y, por último, ~/.local/bin/speak.
function resolverBinario(): { binario?: string; error?: string } {
  const candidatos: string[] = []
  const desde_env = process.env.SPEAK_BIN
  if (desde_env && desde_env.trim().length > 0) candidatos.push(desde_env)

  const desde_path = buscarEnPath("speak")
  if (desde_path) candidatos.push(desde_path)

  const home = process.env.HOME ?? homedir()
  candidatos.push(join(home, ".local", "bin", "speak"))

  for (const candidato of candidatos) {
    if (esEjecutable(candidato)) return { binario: candidato }
  }
  return { error: "No se encontró el binario speak (SPEAK_BIN, PATH o ~/.local/bin/speak)." }
}

function mensajeDeError(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function combinarSalida(stdout: string, stderr: string): string {
  if (stdout.length > 0 && stderr.length > 0) return `${stdout}${stderr}`
  return stdout || stderr
}

function ejecutarSpeak(
  binario: string,
  argumentos: string[],
  texto?: string,
  signal?: AbortSignal,
): Promise<SpeakSalida> {
  return new Promise((resolve) => {
    let stdout = ""
    let stderr = ""
    let resuelto = false
    let temporizador: ReturnType<typeof setTimeout> | undefined

    const finalizar = (resultado: SpeakSalida) => {
      if (resuelto) return
      resuelto = true
      if (temporizador) clearTimeout(temporizador)
      resolve(resultado)
    }

    let hijo
    try {
      hijo = spawn(binario, argumentos, {
        shell: false,
        stdio: ["pipe", "pipe", "pipe"],
        signal,
      })
    } catch (error) {
      finalizar({ ok: false, salida: `No se pudo ejecutar speak: ${mensajeDeError(error)}` })
      return
    }

    temporizador = setTimeout(() => {
      hijo.kill("SIGKILL")
      finalizar({
        ok: false,
        salida: `speak ${argumentos[0] ?? ""} excedió el tiempo límite (${TIMEOUT_MS / 1000} s).`,
      })
    }, TIMEOUT_MS)

    hijo.stdout?.setEncoding("utf8")
    hijo.stderr?.setEncoding("utf8")
    hijo.stdout?.on("data", (trozo: string) => {
      stdout += trozo
    })
    hijo.stderr?.on("data", (trozo: string) => {
      stderr += trozo
    })

    hijo.on("error", (error) => {
      finalizar({ ok: false, salida: `No se pudo ejecutar speak: ${mensajeDeError(error)}` })
    })

    hijo.on("close", (codigo, senal) => {
      const salida = combinarSalida(stdout, stderr)
      if (codigo === 0) {
        finalizar({ ok: true, salida })
        return
      }
      const detalle = senal ? ` (señal ${senal})` : codigo !== null ? ` (código ${codigo})` : ""
      finalizar({ ok: false, salida: salida || `speak falló${detalle}` })
    })

    // El proceso puede cerrar stdin antes de consumirlo; evitar un EPIPE no manejado.
    hijo.stdin?.on("error", () => {})
    if (texto !== undefined) hijo.stdin?.end(texto)
    else hijo.stdin?.end()
  })
}

function parsearStatus(salida: string): { activo: boolean; pausado: boolean } {
  return {
    activo: !salida.includes("sin reproducción activa"),
    pausado: salida.includes("pausado"),
  }
}

function parsearPid(salida: string): number | undefined {
  const coincidencia = salida.match(/\bpid\s+(\d+)/)
  if (!coincidencia) return undefined
  const pid = Number(coincidencia[1])
  return Number.isInteger(pid) && pid > 0 ? pid : undefined
}

// Antigüedad del worker leída de /proc (Linux). En plataformas sin /proc se
// omite y la TUI usa su propio reloj local.
function antiguedadSegundos(pid: number): number | undefined {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, "utf8")
    const cierre = stat.lastIndexOf(")")
    if (cierre < 0) return undefined
    const campos = stat.slice(cierre + 2).trim().split(/\s+/)
    const start_ticks = Number(campos[19])
    if (!Number.isFinite(start_ticks)) return undefined
    const proc_stat = readFileSync("/proc/stat", "utf8")
    const btime_match = proc_stat.match(/^btime\s+(\d+)/m)
    if (!btime_match) return undefined
    const inicio_ms = (Number(btime_match[1]) + start_ticks / 100) * 1000
    return Math.max(0, Math.floor((Date.now() - inicio_ms) / 1000))
  } catch {
    return undefined
  }
}

type ValidacionPlay = { ok: true; idioma: Idioma; voz?: string } | { ok: false; error: string }

function validarPlay(entrada: EntradaPlay): ValidacionPlay {
  if (typeof entrada.texto !== "string" || entrada.texto.trim().length === 0) {
    return { ok: false, error: "El texto no puede estar vacío." }
  }
  if (Buffer.byteLength(entrada.texto, "utf8") > MAX_TEXTO_BYTES) {
    return { ok: false, error: `El texto excede el límite de ${MAX_TEXTO_BYTES} bytes UTF-8.` }
  }
  if (entrada.lang !== "es" && entrada.lang !== "en") {
    return { ok: false, error: 'El idioma debe ser "es" o "en".' }
  }
  const voces: readonly string[] = VOCES_POR_IDIOMA[entrada.lang]
  if (entrada.voz !== undefined) {
    if (typeof entrada.voz !== "string" || !voces.includes(entrada.voz)) {
      return { ok: false, error: `La voz "${String(entrada.voz)}" no está disponible para ${entrada.lang}.` }
    }
  }
  return { ok: true, idioma: entrada.lang, voz: entrada.voz }
}

async function obtenerStatus(signal?: AbortSignal): Promise<SpeakStatus> {
  const { binario, error } = resolverBinario()
  if (!binario) return { ok: false, salida: error ?? "No se encontró speak.", activo: false, pausado: false }

  const resultado = await ejecutarSpeak(binario, ["status"], undefined, signal)
  if (!resultado.ok) {
    return { ok: false, salida: resultado.salida, activo: false, pausado: false }
  }
  const { activo, pausado } = parsearStatus(resultado.salida)
  if (!activo) return { ok: true, salida: resultado.salida, activo, pausado }
  const pid = parsearPid(resultado.salida)
  const transcurrido = pid !== undefined ? antiguedadSegundos(pid) : undefined
  return {
    ok: true,
    salida: resultado.salida,
    activo,
    pausado,
    ...(pid !== undefined ? { pid } : {}),
    ...(transcurrido !== undefined ? { transcurrido } : {}),
  }
}

async function obtenerVoces(signal?: AbortSignal): Promise<SpeakSalida> {
  const { binario, error } = resolverBinario()
  if (!binario) return { ok: false, salida: error ?? "No se encontró speak." }
  return ejecutarSpeak(binario, ["voices"], undefined, signal)
}

async function reproducir(entrada: EntradaPlay, signal?: AbortSignal): Promise<SpeakSalida> {
  const validacion = validarPlay(entrada)
  if (!validacion.ok) return { ok: false, salida: validacion.error }

  const { binario, error } = resolverBinario()
  if (!binario) return { ok: false, salida: error ?? "No se encontró speak." }

  const argumentos = ["play", "--lang", validacion.idioma]
  if (validacion.voz) argumentos.push("--voice", validacion.voz)
  argumentos.push("--file", "-")

  return ejecutarSpeak(binario, argumentos, entrada.texto, signal)
}

async function controlar(comando: "pause" | "resume" | "stop", signal?: AbortSignal): Promise<SpeakSalida> {
  const { binario, error } = resolverBinario()
  if (!binario) return { ok: false, salida: error ?? "No se encontró speak." }
  return ejecutarSpeak(binario, [comando], undefined, signal)
}

async function reproducirSeguro(input: unknown, signal?: AbortSignal): Promise<SpeakSalida> {
  if (typeof input !== "object" || input === null) {
    return { ok: false, salida: "Entrada inválida para play." }
  }
  const entrada = input as Partial<EntradaPlay>
  if (typeof entrada.texto !== "string" || typeof entrada.lang !== "string") {
    return { ok: false, salida: "Entrada inválida para play." }
  }
  if (entrada.voz !== undefined && typeof entrada.voz !== "string") {
    return { ok: false, salida: "Entrada inválida para play." }
  }
  return reproducir({ texto: entrada.texto, lang: entrada.lang, voz: entrada.voz }, signal)
}

export default Plugin.define({
  id: "speak",
  async setup(ctx) {
    const registro = await ctx.rpc.register(SpeakRpc, {
      status: async (_input, context) => obtenerStatus(context.signal),
      voices: async (_input, context) => obtenerVoces(context.signal),
      play: async (input, context) => reproducirSeguro(input, context.signal),
      pause: async (_input, context) => controlar("pause", context.signal),
      resume: async (_input, context) => controlar("resume", context.signal),
      stop: async (_input, context) => controlar("stop", context.signal),
    })

    return async () => {
      await registro.dispose()
    }
  },
})
