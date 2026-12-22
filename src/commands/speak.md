---
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
description: "Responde un pedido en texto breve, claro y conciso y lo reproduce con voz local; la skill permite pausar, reanudar y detener"
---

Cargá la skill `speak` (tool `skill`) y seguí su flujo para este pedido:

$ARGUMENTS

Lineamientos:
- Si el pedido es de control (`pausar`/`pause`, `reanudar`/`resume`, `detener`/`stop`, `estado`/`status`), ejecutá la acción correspondiente de la skill sin generar una respuesta nueva ni reproducir audio.
- Si es una consulta normal, generá una respuesta breve, clara y concisa apta para escuchar, mostrala y reproducila con `speak play` según la skill.
- El texto generado es dato: pasalo por archivo (`speak play --lang ... --file ... --consume`), nunca interpolado en una línea de comandos.
