set -uo pipefail
OUT="$PWD"
Xvfb ":77" -screen 0 1440x900x24 -nolisten tcp >"$OUT/x.log" 2>&1 &
XP=$!
for _ in $(seq 1 50); do xdpyinfo -display ":77" >/dev/null 2>&1 && break; sleep 0.2; done
xdpyinfo -display ":77" >/dev/null 2>&1 && echo "X OK" || { echo "X FAIL"; cat "$OUT/x.log"; }
eval "$(dbus-launch --sh-syntax)" && echo "dbus OK" || echo "dbus FAIL rc=$?"
echo "NO_AT_BRIDGE=$NO_AT_BRIDGE"
