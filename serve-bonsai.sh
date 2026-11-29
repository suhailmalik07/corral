#!/usr/bin/env bash
# Serve Ternary-Bonsai-2.5-27B (PQ2_0 + MTP head) on the RX 9070 XT with PrismML's llama.cpp fork.
# Usage: ./serve-bonsai.sh [--ctx N] [--kv f16|q8_0|q4_0] [--port N] [--dry-run] [-- extra llama-server args]
# Tested 2026-11-26: PQ2_0 96 tok/s out (3-token MTP), ~1100 tok/s prompt reading; 128K + q8_0 cache = 14.4 GB VRAM.
# Loaded fine (stock build, Q2_0): 108K f16, 160K q8_0, 262K q4_0 - keep >= ~1 GB of the 16 GB free.
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"
CTX=131072 KV=q8_0 PORT=8090 DRY=0 BUDGET=${BUDGET:-4096}
while [[ $# -gt 0 ]]; do
  case $1 in
    --ctx) CTX=$2; shift 2;;
    --kv) KV=$2; shift 2;;
    --port) PORT=$2; shift 2;;
    --dry-run) DRY=1; shift;;
    --) shift; break;;
    *) break;;
  esac
done
EXE=llama.cpp-prism/build/bin/llama-server
MODEL=${MODEL:-models/bonsai/Ternary-Bonsai-2.5-27B-PQ2_0-mtp.gguf}
for f in "$EXE" "$MODEL"; do [[ -f $f ]] || { echo "missing $f" >&2; exit 1; }; done
ulimit -c 0   # a GPU crash would otherwise dump a huge core file

ARGS=(-m "$MODEL" --alias bonsai --host 127.0.0.1 --port "$PORT"
      --device ROCm0            # the Radeon 610M iGPU shows up as ROCm1: never split onto it
      --load-mode dio           # mmap thrashes the 14 GB of RAM
      -ngl 99 -fa on -c "$CTX" -ctk "$KV" -ctv "$KV" -ctkd "$KV" -ctvd "$KV"
      -np 2 --kv-unified        # 2 slots, one shared cache: Claude Code's side requests don't evict the main conversation
      --cache-ram 1024 -ctxcp 8 # cap host-RAM prompt cache and recurrent-state checkpoints
      --no-mmproj --jinja
      --temp 1.0 --top-p 0.95 --top-k 20 --min-p 0   # model card sampling
      --reasoning-effort medium                       # the model does not support "low"
      --reasoning-budget "$BUDGET"                    # cap thinking (BUDGET=-1: no cap): one request thought for 7K tokens / 3.5 min
      --reasoning-budget-message "Time to stop thinking and act."
      --spec-type draft-mtp --spec-draft-n-max 3)     # 3 drafted tokens was fastest (1: 69, 2: 86, 3: 88, 4: 83 tok/s)
ARGS+=("$@")
echo "$EXE ${ARGS[*]}"
[[ $DRY == 1 ]] && exit 0
exec "$EXE" "${ARGS[@]}"
