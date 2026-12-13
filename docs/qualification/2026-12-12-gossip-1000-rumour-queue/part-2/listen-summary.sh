#!/usr/bin/env bash
# Summarise listen.log for the busiest council reporting port.
f=$1
port=$(awk 'NR>2 {tw[$3]+=$6} END {for (p in tw) print tw[p], p}' "$f" | sort -rn | head -1 | awk '{print $2}')
awk -v p="$port" 'NR>2 && $3==p {
  split($4,a,"/"); q=a[1]+0; n++; s+=q; if (q>m) m=q; if (q>=a[3]+0 && a[3]+0>0) full++;
  if ($5>em) em=$5; tws+=$6; if ($6>twm) twm=$6; es+=$5
} END {
  printf "port %s samples %d queue mean %.1f max %d full(=max) %d (%.0f%%) established mean %.0f max %d time_wait mean %.0f max %d => ~%.0f closed connections/s (TIME_WAIT/30s)\n",
    p, n, s/n, m, full, 100*full/n, es/n, em, tws/n, twm, tws/n/30
}' "$f"
