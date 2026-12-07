#!/bin/bash
# Load test of a real board through the customer proxy, with the board's serial log read meanwhile.
#
#   ESP_PORT=<serial port> RH_FW_LOG_DIR=<dir for the logs> \
#   PX='http://<login>-type-own-node-<node id without dashes>:<password>@proxy.runharvester.com:10000' \
#   WORKERS=16 DUR=300 TAG=n16 bash scripts/board_load.sh
#
# WORKERS long downloads (60 s each, then the next) spread over several big-file hosts; a failed request backs off 3 s
# so the proxy's API is not hammered. Prints one line from the curl results and one from the serial log:
# reboots, tunnel drops, low-memory refusals, peak connections, lowest free internal RAM and PSRAM, peak temperature.
# Needs Git Bash, curl, Python with pyserial (PYLIB=<dir> if it is not installed). Never commit the proxy password.
set -u
here=$(cd "$(dirname "$0")" && pwd)
: "${PX:?set PX to the proxy URL with credentials}"
: "${ESP_PORT:?set ESP_PORT to the serial port of the board (COM<n> on Windows, /dev/ttyACM0 on Linux)}"
: "${RH_FW_LOG_DIR:?set RH_FW_LOG_DIR to the directory for the load and serial logs}"
DUR=${DUR:-300}; WORKERS=${WORKERS:-16}; TAG=${TAG:-run}; PORT=$ESP_PORT; LOGS=$RH_FW_LOG_DIR
mkdir -p "$LOGS"
out=$LOGS/load-$TAG.txt; serial=$LOGS/load-$TAG.serial; : > "$out"
# Hosts that served long downloads through the node in 2026-12. speed.cloudflare.com and short Hetzner ranges answer
# 403/429 to a node IP after a few requests: a 429 with curl exit 0 comes from the target, not from the tunnel.
targets=(
  https://nbg1-speed.hetzner.com/1GB.bin
  https://fsn1-speed.hetzner.com/1GB.bin
  https://hel1-speed.hetzner.com/1GB.bin
  https://ash-speed.hetzner.com/1GB.bin
  https://proof.ovh.net/files/1Gb.dat
  http://ipv4.download.thinkbroadband.com/1GB.zip
  https://speedtest.serverius.net/files/1000mb.bin
  https://download.fedoraproject.org/pub/fedora/linux/releases/41/Workstation/x86_64/iso/Fedora-Workstation-Live-x86_64-41-1.4.iso
)
python -I "$here/serial_log.py" "$PORT" $(( DUR + 50 )) "$serial" ${PYLIB:+--pylib "$PYLIB"} &
sleep 25   # opening the port resets the board; wait for Online
end=$(( $(date +%s) + DUR ))
for w in $(seq 1 "$WORKERS"); do
  ( i=$w
    while [ "$(date +%s)" -lt $end ]; do
      u=${targets[$(( i % ${#targets[@]} ))]}; i=$(( i + 1 ))
      r=$(curl -s -L -m 60 -x "$PX" -r 0-999999999 -o /dev/null -w "%{http_code} %{size_download} %{time_total} %{exitcode}" "$u")
      # One file per worker: on Windows, appends from parallel processes to one file overwrite each other.
      echo "w$w $r" >> "$out.$w"
      case "$r" in 20[06]\ [1-9]*) ;; *) sleep 3 ;; esac
    done ) &
done
wait
cat "$out".* > "$out"; rm -f "$out".*
sleep 5
awk -v d="$DUR" -v n="$WORKERS" '{c++; b+=$3; if (($2=="200"||$2=="206") && $3>0) ok++; else bad[$2" e"$5]++}
  END {printf "N=%d conns=%d ok=%d (%.0f%%) Mbit/s=%.2f fails:", n, c, ok, 100*ok/(c?c:1), b*8/d/1e6; for (k in bad) printf " [%s]x%d", k, bad[k]; print ""}' "$out"
pick() { grep -a -o "$1=[0-9]*" "$serial" | cut -d= -f2 | sort -n | "$2" -1; }
echo "board: reboots=$(grep -a -c ESP-ROM "$serial") tunnel_drops=$(grep -a -c -E 'tunnel closed|went silent' "$serial")" \
  "refused_low_mem=$(grep -a -c 'low memory' "$serial") max_conns=$(pick connections tail)" \
  "internal_min=$(pick internal_min head) psram_min=$(pick psram_min head)" \
  "temp_max=$(grep -a -o 'chip temperature: [0-9]*' "$serial" | grep -o '[0-9]*$' | sort -n | tail -1)" \
  "errors=$(grep -a -c -E 'task_wdt|CORRUPT|assert' "$serial")"
