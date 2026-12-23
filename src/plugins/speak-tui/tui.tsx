// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

import { For, Show, createSignal, onCleanup, onMount } from "solid-js"
import { Plugin, usePlugin } from "@opencode/plugin/tui"
import type { Context, PanelInput } from "@opencode/plugin/tui/context"
import { SpeakRpc, type SpeakSalida, type SpeakStatus } from "./rpc.js"

const NOMBRE_PANEL = "speak.player"
const INTERVALO_MS = 1000

const ESTADO_INICIAL: SpeakStatus = { ok: false, activo: false, pausado: false, salida: "" }
const MAX_MENSAJES = 5
const LARGO_VISTA_PREVIA = 72

type MensajeAsistente = { id: string; texto: string; vista_previa: string }

function textoError(error: unknown): string {
  if (error instanceof Error) return error.message
  if (typeof error === "object" && error !== null && "message" in error) {
    const mensaje = (error as { message?: unknown }).message
    if (typeof mensaje === "string") return mensaje
  }
  if (typeof error === "string") return error
  return "Error inesperado al llamar a Speak."
}

function formatearTiempo(segundos: number): string {
  const total = Math.max(0, Math.floor(segundos))
  const horas = Math.floor(total / 3600)
  const minutos = Math.floor((total % 3600) / 60)
  const restantes = total % 60
  const dos_digitos = (valor: number) => String(valor).padStart(2, "0")
  if (horas > 0) return `${horas}:${dos_digitos(minutos)}:${dos_digitos(restantes)}`
  return `${dos_digitos(minutos)}:${dos_digitos(restantes)}`
}

function etiquetaEstado(estado: SpeakStatus): string {
  if (!estado.activo) return "inactivo"
  return estado.pausado ? "pausado" : "reproduciendo"
}

function crearVistaPrevia(texto: string): string {
  const linea = texto.replace(/\s+/g, " ").trim()
  if (linea.length <= LARGO_VISTA_PREVIA) return linea
  return `${linea.slice(0, LARGO_VISTA_PREVIA - 1)}…`
}

async function obtenerMensajesAsistente(contexto: Context, session_id: string): Promise<MensajeAsistente[]> {
  await contexto.data.session.message.sync(session_id)
  const mensajes = contexto.data.session.message.list(session_id)
  const resultado: MensajeAsistente[] = []

  for (let indice = mensajes.length - 1; indice >= 0 && resultado.length < MAX_MENSAJES; indice--) {
    const mensaje = mensajes[indice]
    if (mensaje.type !== "assistant") continue

    const bloques = Array.isArray(mensaje.content) ? mensaje.content : []
    const partes: string[] = []
    for (const bloque of bloques) {
      if (bloque && bloque.type === "text" && typeof bloque.text === "string") partes.push(bloque.text)
    }
    const texto = partes.join("\n").trim()
    resultado.push({
      id: mensaje.id,
      texto,
      vista_previa: crearVistaPrevia(texto) || "(sin texto)",
    })
  }
  return resultado
}

function SpeakPanel(props: { panel: PanelInput }) {
  const contexto = usePlugin()
  const rpc = contexto.client.rpc(SpeakRpc)

  const [estado, setEstado] = createSignal<SpeakStatus>(ESTADO_INICIAL)
  const [transcurrido, setTranscurrido] = createSignal(0)
  const [error, setError] = createSignal<string | undefined>()
  const [mensajes, setMensajes] = createSignal<MensajeAsistente[]>([])
  const [seleccion, setSeleccion] = createSignal(0)

  let inicio: number | undefined
  let pausado_en: number | undefined
  let pid_actual: number | undefined
  let desmontado = false
  let consultando = false

  const actualizarTranscurrido = () => {
    if (inicio === undefined) {
      setTranscurrido(0)
      return
    }
    const referencia = pausado_en ?? Date.now()
    setTranscurrido(Math.max(0, Math.floor((referencia - inicio) / 1000)))
  }

  const refrescarEstado = async () => {
    if (consultando || desmontado) return
    consultando = true
    try {
      const resultado = (await rpc.status({})) as SpeakStatus
      if (desmontado) return
      setEstado({
        ok: resultado.ok,
        activo: resultado.activo,
        pausado: resultado.pausado,
        salida: resultado.salida,
      })
      setError(undefined)
      if (resultado.ok && resultado.activo) {
        const pid = resultado.pid
        const cambio_pid = pid !== undefined && pid !== pid_actual
        if (pid !== undefined) pid_actual = pid
        if (inicio === undefined || cambio_pid) {
          const antiguedad = resultado.transcurrido
          inicio = Date.now() - (antiguedad !== undefined ? antiguedad * 1000 : 0)
          pausado_en = resultado.pausado ? Date.now() : undefined
        } else if (resultado.pausado) {
          if (pausado_en === undefined) pausado_en = Date.now()
        } else if (pausado_en !== undefined) {
          inicio += Date.now() - pausado_en
          pausado_en = undefined
        }
      } else {
        inicio = undefined
        pausado_en = undefined
        pid_actual = undefined
      }
      actualizarTranscurrido()
    } catch (fallo) {
      if (desmontado) return
      setEstado(ESTADO_INICIAL)
      setError(textoError(fallo))
      inicio = undefined
      pausado_en = undefined
      pid_actual = undefined
      setTranscurrido(0)
    } finally {
      consultando = false
    }
  }

  const mostrarError = (mensaje: string) => {
    setError(mensaje)
    contexto.ui.toast.show({ variant: "error", title: "Speak", message: mensaje })
  }

  const cargarMensajes = async (): Promise<MensajeAsistente[] | undefined> => {
    try {
      const lista = await obtenerMensajesAsistente(contexto, props.panel.sessionID)
      if (desmontado) return undefined
      setMensajes(lista)
      setSeleccion((actual) => (lista.length === 0 ? 0 : Math.min(Math.max(actual, 0), lista.length - 1)))
      return lista
    } catch (fallo) {
      if (!desmontado) mostrarError(textoError(fallo))
      return undefined
    }
  }

  const reproducirTexto = async (texto: string) => {
    try {
      const resultado = (await rpc.play({ texto, lang: "es" })) as SpeakSalida
      if (desmontado) return
      if (!resultado.ok) {
        mostrarError(resultado.salida || "No se pudo reproducir el texto.")
        return
      }
      setError(undefined)
      await refrescarEstado()
    } catch (fallo) {
      if (!desmontado) mostrarError(textoError(fallo))
    }
  }

  const reproducirUltimo = async () => {
    const lista = await cargarMensajes()
    if (!lista) return
    const ultimo = lista[0]
    if (!ultimo || ultimo.texto.length === 0) {
      contexto.ui.toast.show({
        variant: "warning",
        title: "Speak",
        message: "No hay texto en el último mensaje del asistente.",
      })
      return
    }
    setSeleccion(0)
    await reproducirTexto(ultimo.texto)
  }

  const moverSeleccion = (delta: number) => {
    const total = mensajes().length
    if (total === 0) return
    setSeleccion((actual) => Math.min(Math.max(actual + delta, 0), total - 1))
  }

  const reproducirSeleccionado = async () => {
    const mensaje = mensajes()[seleccion()]
    if (!mensaje) {
      contexto.ui.toast.show({
        variant: "warning",
        title: "Speak",
        message: "No hay mensajes del asistente para reproducir.",
      })
      return
    }
    if (mensaje.texto.length === 0) {
      contexto.ui.toast.show({
        variant: "warning",
        title: "Speak",
        message: "No hay texto en el mensaje seleccionado.",
      })
      return
    }
    await reproducirTexto(mensaje.texto)
  }

  const refrescarTodo = async () => {
    await Promise.all([refrescarEstado(), cargarMensajes()])
  }

  const ejecutarControl = async (accion: "pause" | "resume" | "stop") => {
    try {
      const resultado = (await rpc[accion]({})) as SpeakSalida
      if (desmontado) return
      if (!resultado.ok) {
        mostrarError(resultado.salida || `No se pudo ejecutar ${accion}.`)
        return
      }
      setError(undefined)
      await refrescarEstado()
    } catch (fallo) {
      if (!desmontado) mostrarError(textoError(fallo))
    }
  }

  const accionSpace = async () => {
    const actual = estado()
    if (!actual.activo) return reproducirUltimo()
    if (actual.pausado) return ejecutarControl("resume")
    return ejecutarControl("pause")
  }

  const colorEstado = () => {
    const actual = estado()
    if (!actual.activo) return contexto.theme.text.muted
    if (actual.pausado) return contexto.theme.text.feedback.warning.base
    return contexto.theme.text.feedback.success.base
  }

  contexto.keymap.layer(() => ({
    priority: 20,
    commands: [
      {
        id: "speak.player.select-up",
        title: "Speak: mensaje anterior",
        bind: "up",
        run: () => moverSeleccion(-1),
      },
      {
        id: "speak.player.select-down",
        title: "Speak: mensaje siguiente",
        bind: "down",
        run: () => moverSeleccion(1),
      },
      {
        id: "speak.player.play-selected",
        title: "Speak: reproducir mensaje seleccionado",
        bind: "return",
        run: () => void reproducirSeleccionado(),
      },
      {
        id: "speak.player.toggle",
        title: "Speak: reproducir o pausar",
        bind: "space",
        run: () => void accionSpace(),
      },
      {
        id: "speak.player.last",
        title: "Speak: reproducir último mensaje",
        bind: "l",
        run: () => void reproducirUltimo(),
      },
      {
        id: "speak.player.refresh",
        title: "Speak: refrescar lista y estado",
        bind: "r",
        run: () => void refrescarTodo(),
      },
      {
        id: "speak.player.stop",
        title: "Speak: detener",
        bind: "s",
        run: () => void ejecutarControl("stop"),
      },
      {
        id: "speak.player.close",
        title: "Speak: cerrar reproductor",
        bind: "q",
        run: () => props.panel.close(),
      },
      {
        id: "speak.player.escape",
        title: "Speak: cerrar reproductor",
        bind: "escape",
        run: () => props.panel.close(),
      },
    ],
    bindings: [
      "speak.player.select-up",
      "speak.player.select-down",
      "speak.player.play-selected",
      "speak.player.toggle",
      "speak.player.last",
      "speak.player.refresh",
      "speak.player.stop",
      "speak.player.close",
      "speak.player.escape",
    ],
  }))

  let intervalo_estado: ReturnType<typeof setInterval> | undefined
  let intervalo_reloj: ReturnType<typeof setInterval> | undefined

  onMount(() => {
    void refrescarEstado()
    void cargarMensajes()
    intervalo_estado = setInterval(() => {
      void refrescarEstado()
    }, INTERVALO_MS)
    intervalo_reloj = setInterval(() => {
      actualizarTranscurrido()
    }, INTERVALO_MS)
  })

  onCleanup(() => {
    desmontado = true
    if (intervalo_estado !== undefined) clearInterval(intervalo_estado)
    if (intervalo_reloj !== undefined) clearInterval(intervalo_reloj)
  })

  return (
    <box flexDirection="column" padding={1} gap={1} width="100%" flexGrow={1}>
      <text fg={contexto.theme.text.base}>Speak — reproductor</text>

      <box flexDirection="column">
        <text fg={colorEstado()}>Estado: {etiquetaEstado(estado())}</text>
        <text fg={contexto.theme.text.base}>Tiempo transcurrido: {formatearTiempo(transcurrido())}</text>
      </box>

      <box flexDirection="column">
        <text fg={contexto.theme.text.muted}>speak status:</text>
        <text
          fg={estado().ok ? contexto.theme.text.base : contexto.theme.text.feedback.error.base}
          wrapMode="word"
        >
          {estado().salida || "(sin salida)"}
        </text>
      </box>

      {error() ? (
        <text fg={contexto.theme.text.feedback.error.base} wrapMode="word">
          Error: {error()}
        </text>
      ) : null}

      <box flexDirection="column">
        <text fg={contexto.theme.text.muted}>Últimos mensajes del asistente:</text>
        <Show
          when={mensajes().length > 0}
          fallback={<text fg={contexto.theme.text.faint}>(sin mensajes del asistente)</text>}
        >
          <For each={mensajes()}>
            {(mensaje, indice) => (
              <text
                fg={
                  indice() === seleccion()
                    ? contexto.theme.text.feedback.success.base
                    : contexto.theme.text.base
                }
              >
                {indice() === seleccion() ? "▸ " : "  "}
                {indice() + 1}. {mensaje.vista_previa}
              </text>
            )}
          </For>
        </Show>
      </box>

      <text fg={contexto.theme.text.muted}>
        space: reproducir/pausar · l: último · ↑/↓: elegir · enter: reproducir
      </text>
      <text fg={contexto.theme.text.muted}>s: detener · r: refrescar · q/esc: cerrar</text>
      <text fg={contexto.theme.text.faint}>Progreso real y seek/saltos: V2.</text>
    </box>
  )
}

export default Plugin.define({
  id: "speak.tui",
  setup(contexto) {
    const rpc = contexto.client.rpc(SpeakRpc)

    const desregistrar_slot = contexto.ui.slot({
      append: "session.panel",
      render: (panel) => (
        <Show when={panel.name === NOMBRE_PANEL}>
          <SpeakPanel panel={panel} />
        </Show>
      ),
    })

    contexto.keymap.layer(() => ({
      mode: "global",
      priority: 10,
      commands: [
        {
          id: "speak.player.open",
          title: "Speak: abrir reproductor",
          group: "Speak",
          bind: "ctrl+alt+s",
          palette: true,
          slash: { name: "speak-player", arguments: true },
          run: async (input) => {
            if (!contexto.ui.panel.open(NOMBRE_PANEL)) {
              contexto.ui.toast.show({
                variant: "warning",
                title: "Speak",
                message: "No hay una sesión activa para abrir el reproductor.",
              })
              return
            }

            const texto = (input ?? "").trim()
            if (texto.length === 0) return

            try {
              const resultado = (await rpc.play({ texto, lang: "es" })) as SpeakSalida
              if (!resultado.ok) {
                contexto.ui.toast.show({
                  variant: "error",
                  title: "Speak",
                  message: resultado.salida || "No se pudo reproducir el texto.",
                })
              }
            } catch (fallo) {
              contexto.ui.toast.show({
                variant: "error",
                title: "Speak",
                message: textoError(fallo),
              })
            }
          },
        },
      ],
      bindings: ["speak.player.open"],
    }))

    return () => {
      desregistrar_slot()
    }
  },
})
