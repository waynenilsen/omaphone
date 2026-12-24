#!/usr/bin/env bash
# Screenshots of the landscape car window at 800x480 and 1280x720, in a
# headless Weston (Docker when UI_IMAGE is available, otherwise local
# weston --backend=headless). Fictional demo data, no agent. Writes
# target/ui-shots/omaphone/car-*.png. Never opens a window on a desktop.
set -euo pipefail
cd "$(dirname "$0")/.."
out=target/ui-shots/omaphone
mkdir -p "$out"
chmod 777 "$out" 2>/dev/null || true
cargo build --release --locked --bin omaphone --example demo-data

car_script() {
  local prefix=$1
  cat <<EOF
wait 1.5; car-tab favorites; shot /out/${prefix}favorites.png;
car-tab recents; wait 0.5; shot /out/${prefix}recents.png;
car-tab dialpad; wait 0.5; shot /out/${prefix}dialpad.png;
type 55501; wait 0.4; shot /out/${prefix}dialpad-typed.png;
fake-incoming +12025550101; wait 0.6; shot /out/${prefix}incoming.png;
fake-call +12025550100 active; wait 1.2; shot /out/${prefix}in-call.png;
fake-call +12025550100 ended; wait 2;
emergency; wait 0.5; shot /out/${prefix}emergency.png;
quit
EOF
}

run_local() {
  local w=$1 h=$2 prefix=$3
  local rundir
  rundir=$(mktemp -d)
  export XDG_RUNTIME_DIR=$rundir HOME=$rundir/home
  export XDG_DATA_HOME=$rundir/data XDG_CONFIG_HOME=$rundir/config
  export LANG=en_US.UTF-8 TZ=UTC OMATEL_REGION=US
  mkdir -m 700 -p "$XDG_RUNTIME_DIR" "$HOME"
  mkdir -p "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$out"
  ./target/release/examples/demo-data "$XDG_DATA_HOME" >/dev/null
  local sock="wayland-car-$w$h"
  weston --backend=headless --shell=kiosk --width="$w" --height="$h" \
    --socket="$sock" --idle-time=0 >/tmp/weston-car.log 2>&1 &
  local weston_pid=$!
  sleep 2
  local script
  script=$(car_script "$prefix" | sed "s|/out/|$PWD/$out/|g")
  WAYLAND_DISPLAY=$sock GSK_RENDERER=cairo \
    timeout 90 dbus-run-session -- ./target/release/omaphone --car --script "$script" \
    2>&1 | grep -E "WARN|ERROR|window saved|panicked" || true
  kill "$weston_pid" 2>/dev/null || true
  sleep 0.3
  kill -9 "$weston_pid" 2>/dev/null || true
  wait "$weston_pid" 2>/dev/null || true
  rm -rf "$rundir"
}

run_docker() {
  local size=$1 prefix=$2
  local IMAGE=${UI_IMAGE:-omacam-uitest:2}
  local script
  script=$(car_script "$prefix")
  docker run --rm --user "$(id -u):$(id -g)" -e W="${size%x*}" -e H="${size#*x}" \
    -e SCRIPT="$script" \
    -v "$PWD/target/release/omaphone:/omaphone:ro" \
    -v "$PWD/target/release/examples/demo-data:/omatel-demo-data:ro" \
    -v "$PWD/$out:/out" "$IMAGE" bash -c '
    export XDG_RUNTIME_DIR=/tmp/rt HOME=/tmp/home XDG_DATA_HOME=/tmp/data XDG_CONFIG_HOME=/tmp/config
    export LANG=en_US.UTF-8 TZ=UTC OMATEL_REGION=US
    mkdir -m 700 -p $XDG_RUNTIME_DIR $HOME
    /omatel-demo-data $XDG_DATA_HOME >/dev/null
    weston --backend=headless --shell=kiosk --width=$W --height=$H \
      --socket=wayland-9 --idle-time=0 >/tmp/weston.log 2>&1 &
    sleep 2
    WAYLAND_DISPLAY=wayland-9 GSK_RENDERER=cairo timeout 90 /omaphone --car --script "$SCRIPT" \
      2>&1 | grep -E "WARN|ERROR|window saved|panicked" || true
  '
}

if command -v docker >/dev/null 2>&1 && docker image inspect "${UI_IMAGE:-omacam-uitest:2}" >/dev/null 2>&1; then
  run_docker 800x480 car-800x480-
  run_docker 1280x720 car-1280x720-
else
  echo "ui-shots-car: no ${UI_IMAGE:-omacam-uitest:2} image; using local headless Weston"
  run_local 800 480 car-800x480-
  run_local 1280 720 car-1280x720-
fi
ls "$out"/car-* 2>/dev/null || ls "$out"
