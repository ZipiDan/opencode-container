#!/bin/bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
#
# Sonda de `ss -tin` para mirar cwnd/ssthresh/retrans/delivery de una conexión
# en vivo (diagnóstico de la compresión por trama de los túneles).
FILTRO='( dport = :4599 or sport = :4599 )'
prev=0
printf '%-9s %5s %6s %5s %10s %6s %9s %9s\n' hora cwnd ssthresh rto Δretrans lost notsent delivery
while :; do
  info=$(ss -tin "$FILTRO" 2>/dev/null | grep -m1 'cwnd:')
  [ -z "$info" ] && { echo "$(date +%T)  sin conexión"; sleep 2; continue; }
  f() { grep -oE "$1" <<<"$info" | head -1 | sed -E 's/^[a-z_]+[: ]//; s/bps$//'; }
  retr=$(f 'bytes_retrans:[0-9]+')
  d=$(( ${retr:-0} - prev )); prev=${retr:-0}
  printf '%-9s %5s %6s %5s %10s %6s %9s %9s\n' \
    "$(date +%T)" "$(f 'cwnd:[0-9]+')" "$(f 'ssthresh:[0-9]+')" \
    "$(f 'rto:[0-9.]+')" "$d" "$(f 'lost:[0-9]+')" \
    "$(f 'notsent:[0-9]+')" "$(f 'delivery_rate [0-9]+')"
  sleep 2
done
