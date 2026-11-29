#!/usr/bin/env bash
# Load / unload a local model (one at a time) on the RX 9070 XT behind the Rust sidecar on :8090, plus the Claude proxy (:8091).
#   ./model.sh [start] [bonsai|inkling|qwen38|qwen38ie]   load it in the background (default: the last one used, else qwen38)
#   ./model.sh stop                       unload it (frees VRAM)
#   ./model.sh restart [bonsai|inkling|qwen38|qwen38ie]
#   ./model.sh status                     show engine, sidecar, proxy and VRAM
#   ./model.sh logs                       follow the engine + sidecar + proxy logs
# Extra args after the model name go to its launcher, e.g.  ./model.sh start bonsai --ctx 65536
#   bonsai  : Ternary-Bonsai-2.5-27B PQ2_0, PrismML llama.cpp fork (serve-bonsai.sh), 128K. Stronger on agent/coding tasks.
#   inkling : Inkling-2-Mini, ie-serve (rdna4-amd-infer/serve-inkling2.sh), 200K (4-bit global KV). ~4x faster prompt reading.
#   qwen38  : Qwen3.8-27B UD-IQ3_XXS + MTP, adaptive-KV llama.cpp fork (serve-qwen38-llama.sh), 200K, KV streamed from host RAM.
#   qwen38ie: same model file on ie-serve (serve-qwen38.sh) - legacy, mis-decodes Unsloth IQ3_XXS/Q3_K; kept for reference.
# The sidecar (sidecar/) fronts the engine on :8090; IE_USE_SIDECAR=0 runs the engine on :8090 directly (kill switch).
# Keeps running after you close the terminal. Use ./code.sh to start Claude Code, OpenCode or pi against it.
set -euo pipefail
HERE="$(dirname "$(readlink -f "$0")")"
PROXY="$HERE/claude-local/anthropic_proxy.py"
RUN="$HERE/run"; mkdir -p "$RUN"
USE_SIDECAR=${IE_USE_SIDECAR:-1}
FRONT_PORT=${IE_FRONT_PORT:-8090}
ENGINE_PORT=${IE_ENGINE_PORT:-18090}
[[ $USE_SIDECAR == 0 ]] && ENGINE_PORT=$FRONT_PORT   # kill switch: no sidecar, engine takes the client port
SIDECAR_BIN="$HERE/sidecar/target/release/ie-sidecar"
ENGINE_URL=http://127.0.0.1:$ENGINE_PORT/v1/models
FRONT_URL=http://127.0.0.1:$FRONT_PORT/v1/models
PROXY_URL=http://127.0.0.1:8091/v1/models
ulimit -c 0   # an engine crash would otherwise write a ~15 GB gpucore.<pid> file

up()      { curl -sf -m 3 "$1" >/dev/null 2>&1; }
pid_of()  { [[ -f $RUN/$1.pid ]] && kill -0 "$(cat "$RUN/$1.pid")" 2>/dev/null && cat "$RUN/$1.pid"; }
# which model answers on the engine port: ie-serve reports "qwen38-27b"/"inkling2-mini", llama-server the alias "bonsai"
running() {
  local j; j=$(curl -sf -m 3 $ENGINE_URL 2>/dev/null || true)
  if grep -q '"qwen38-27b"' <<<"$j"; then echo qwen38
  elif grep -q '"bonsai"' <<<"$j"; then echo bonsai
  elif [[ -n $j ]]; then echo inkling
  fi
}

wait_for() { # url name
  for _ in $(seq 240); do
    up "$1" && return 0
    pid_of "$2" >/dev/null || { echo "$2 failed to start, last log lines:" >&2; tail -8 "$RUN/$2.log" >&2; exit 1; }
    sleep 1
  done
  echo "$2 did not become ready in 4 minutes, see $RUN/$2.log" >&2; exit 1
}

start_sidecar() {
  [[ $USE_SIDECAR == 1 ]] || return 0
  if up "$FRONT_URL"; then echo "sidecar already running (:$FRONT_PORT)"; return 0; fi
  if [[ ! -x $SIDECAR_BIN ]]; then
    command -v cargo >/dev/null || { echo "missing $SIDECAR_BIN and cargo is not installed to build it" >&2; exit 1; }
    echo "building sidecar (first run)..."
    ( cd "$HERE/sidecar" && cargo build --release --quiet ) > "$RUN/sidecar-build.log" 2>&1 \
      || { echo "sidecar build failed, see $RUN/sidecar-build.log" >&2; exit 1; }
  fi
  IE_SIDECAR_LISTEN=127.0.0.1:$FRONT_PORT IE_SIDECAR_UPSTREAM=http://127.0.0.1:$ENGINE_PORT \
    RUST_LOG="${RUST_LOG:-info}" setsid "$SIDECAR_BIN" > "$RUN/sidecar.log" 2>&1 < /dev/null &
  echo $! > "$RUN/sidecar.pid"
  wait_for $FRONT_URL sidecar
  echo "sidecar running (:$FRONT_PORT -> :$ENGINE_PORT)"
}

start() {
  local m=${1:-}
  if [[ $m == bonsai || $m == inkling || $m == qwen38 || $m == qwen38ie ]]; then shift; else m=$(cat "$RUN/model" 2>/dev/null || echo qwen38); fi
  local cur; cur=$(running)
  if [[ -n $cur && $cur != "$m" ]]; then echo "$cur is loaded; use ./model.sh restart $m to switch" >&2; exit 1; fi
  # an engine from before the sidecar (or started by hand) would collide with the new ports
  if [[ -z $cur ]] && { pgrep -x ie-serve >/dev/null || pgrep -x llama-server >/dev/null; }; then
    echo "an engine is already running on another port; ./model.sh stop, then start again" >&2; exit 1
  fi
  echo "$m" > "$RUN/model"
  if [[ -n $cur ]]; then echo "$m already loaded (:$ENGINE_PORT)"
  elif [[ $m == bonsai ]]; then
    echo "loading Bonsai 2.5 27B PQ2_0 (llama-server :$ENGINE_PORT)..."
    setsid "$HERE/serve-bonsai.sh" --port "$ENGINE_PORT" "$@" > "$RUN/engine.log" 2>&1 < /dev/null &
    echo $! > "$RUN/engine.pid"; wait_for $ENGINE_URL engine; echo "model loaded"
  elif [[ $m == qwen38 ]]; then
    echo "loading Qwen3.8-27B UD-IQ3_XXS (adaptive-KV llama.cpp :$ENGINE_PORT, 200K, kv-stream)..."
    setsid "$HERE/serve-qwen38-llama.sh" --port "$ENGINE_PORT" "$@" > "$RUN/engine.log" 2>&1 < /dev/null &
    echo $! > "$RUN/engine.pid"; wait_for $ENGINE_URL engine; echo "model loaded"
  elif [[ $m == qwen38ie ]]; then
    echo "loading Qwen3.8-27B IQ3_XXS (ie-serve :$ENGINE_PORT, 200K q4rot KV)..."
    setsid "$HERE/rdna4-amd-infer/serve-qwen38.sh" --port "$ENGINE_PORT" "$@" > "$RUN/engine.log" 2>&1 < /dev/null &
    echo $! > "$RUN/engine.pid"; wait_for $ENGINE_URL engine; echo "model loaded"
  else
    echo "loading Inkling-2-Mini (ie-serve :$ENGINE_PORT)..."
    setsid "$HERE/rdna4-amd-infer/serve-inkling2.sh" --port "$ENGINE_PORT" --no-dspark "$@" > "$RUN/engine.log" 2>&1 < /dev/null &
    echo $! > "$RUN/engine.pid"; wait_for $ENGINE_URL engine; echo "model loaded"
  fi
  start_sidecar
  if up $PROXY_URL; then echo "proxy already running (:8091)"
  else
    # Inkling runs at its upstream default (high, 0.9); Bonsai doesn't support "low" thinking;
    # Qwen3.8 runs at medium (xhigh is its default and is slow for agent loops)
    local eff=high; [[ $m == bonsai || $m == qwen38 ]] && eff=medium
    PROXY_DEBUG=1 REASONING_EFFORT="${REASONING_EFFORT:-$eff}" PROXY_DUMP="${PROXY_DUMP:-}" \
      setsid python3 -I "$PROXY" > "$RUN/proxy.log" 2>&1 < /dev/null &
    echo $! > "$RUN/proxy.pid"
    wait_for $PROXY_URL proxy
    echo "proxy running (:8091, thinking ${REASONING_EFFORT:-$eff})"
  fi
}

stop() {
  local p
  p=$(pid_of proxy || true); [[ -n $p ]] && kill "$p"; rm -f "$RUN/proxy.pid"
  # also a proxy started by hand (relative or absolute path); anchored so it can never match a shell
  pkill -f '^python3 -I (.*/)?claude-local/anthropic_proxy\.py$' 2>/dev/null || true
  p=$(pid_of sidecar || true); [[ -n $p ]] && kill "$p"; rm -f "$RUN/sidecar.pid"
  pkill -x ie-sidecar 2>/dev/null || true
  p=$(pid_of engine || true); [[ -n $p ]] && kill "$p"; rm -f "$RUN/engine.pid"
  pkill -x ie-serve 2>/dev/null || true; pkill -x llama-server 2>/dev/null || true   # started some other way
  for _ in $(seq 30); do pgrep -x ie-serve >/dev/null || pgrep -x llama-server >/dev/null || break; sleep 0.5; done
  for e in ie-serve llama-server; do pgrep -x $e >/dev/null && { echo "$e still running, forcing"; pkill -9 -x $e || true; }; done
  echo "model unloaded"
}

status() {
  local cur; cur=$(running)
  [[ -n $cur ]] && echo "engine : up   ($cur on :$ENGINE_PORT, pid $(pgrep -x ie-serve; pgrep -x llama-server | tr '\n' ' '))" || echo "engine : down"
  if [[ $USE_SIDECAR == 1 ]]; then
    if up $FRONT_URL; then echo "sidecar: up   (:$FRONT_PORT -> :$ENGINE_PORT)"
    elif [[ -n $cur ]]; then echo "sidecar: DOWN (engine is up but :$FRONT_PORT does not answer, clients will fail)"
    else echo "sidecar: down"; fi
  fi
  up $PROXY_URL && echo "proxy  : up   (:8091)" || echo "proxy  : down"
  echo "VRAM   : $(( $(cat /sys/class/drm/card1/device/mem_info_vram_used) / 1048576 )) of 16304 MiB used"
  ls "$HERE"/rdna4-amd-infer/gpucore.* "$HERE"/gpucore.* 2>/dev/null | sed 's/^/WARNING crash dump: /' || true
}

cmd=${1:-start}; shift || true
case $cmd in
  start) start "$@";;
  stop) stop;;
  restart) stop; start "$@";;
  status) status;;
  logs) touch "$RUN/sidecar.log"; tail -F "$RUN/engine.log" "$RUN/sidecar.log" "$RUN/proxy.log";;
  bonsai|inkling|qwen38|qwen38ie) start "$cmd" "$@";;
  *) sed -n '2,13p' "$0"; exit 1;;
esac
