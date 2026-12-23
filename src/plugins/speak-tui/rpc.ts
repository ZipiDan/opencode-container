// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

import { Rpc } from "@opencode/plugin/rpc"

const salida_schema = {
  type: "object",
  properties: {
    ok: { type: "boolean" },
    salida: { type: "string" },
  },
  required: ["ok", "salida"],
  additionalProperties: false,
}

const sin_entrada_schema = {
  type: "object",
  properties: {},
  additionalProperties: false,
}

export type SpeakSalida = { ok: boolean; salida: string }
export type SpeakStatus = SpeakSalida & {
  activo: boolean
  pausado: boolean
  pid?: number
  transcurrido?: number
}
export type SpeakPlayInput = { texto: string; lang: "es" | "en"; voz?: string }

export const SpeakRpc = Rpc.define({
  id: "speak",
  methods: {
    status: {
      input: sin_entrada_schema,
      output: {
        type: "object",
        properties: {
          ok: { type: "boolean" },
          salida: { type: "string" },
          activo: { type: "boolean" },
          pausado: { type: "boolean" },
          pid: { type: "number" },
          transcurrido: { type: "number" },
        },
        required: ["ok", "salida", "activo", "pausado"],
        additionalProperties: false,
      },
    },
    voices: {
      input: sin_entrada_schema,
      output: salida_schema,
    },
    play: {
      input: {
        type: "object",
        properties: {
          texto: { type: "string" },
          lang: { type: "string", enum: ["es", "en"] },
          voz: { type: "string", enum: ["carmen", "diego", "iris", "edith", "max", "otis"] },
        },
        required: ["texto", "lang"],
        additionalProperties: false,
      },
      output: salida_schema,
    },
    pause: {
      input: sin_entrada_schema,
      output: salida_schema,
    },
    resume: {
      input: sin_entrada_schema,
      output: salida_schema,
    },
    stop: {
      input: sin_entrada_schema,
      output: salida_schema,
    },
  },
  events: {},
})
