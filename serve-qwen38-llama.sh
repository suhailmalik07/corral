#!/usr/bin/env bash
# Serve Qwen3.8-27B (Unsloth UD-IQ3_XXS + in-file MTP head) on the RX 9070 XT.
# Defaults to the adaptive-KV llama.cpp fork (achyudh, feature/adaptive-kv-stream-rocm):
# MTP + n-gram speculative decoding with the KV cache in host RAM.
# Context defaults to 131072: the host KV pool is preallocated (~3.1 GB here), and 204800
# (~4.9 GB, 6.1 GB RSS) only works with browsers/IDEs closed on this 16 GB box -- use --ctx 204800.
# Falls back to stock llama.cpp (no KV streaming, MTP capped by VRAM) if the fork is missing.
# Usage: ./serve-qwen38-llama.sh [--ctx N] [--port N] [--kv K,V] [--np N] [--draft N] [--no-spec] [--dry-run] [-- extra]
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"

CTX=131072 PORT=8090 KVT=q8_0 KVV=q4_0 NP=1 DRAFT=4 NOSPEC=0 DRY_RUN=0
MODEL=${MODEL:-rdna4-amd-infer/models/Qwen3.8-27B-UD-IQ3_XXS.gguf}
if [[ -z ${EXE:-} ]]; then
  if [[ -x llama.cpp-kvstream/build-rocm/bin/llama-server ]]; then
    EXE=llama.cpp-kvstream/build-rocm/bin/llama-server; STREAM=1
  else
    EXE=llama.cpp/build/bin/llama-server; STREAM=0
  fi
else
  STREAM=${STREAM:-0}
fi

while [[ $# -gt 0 ]]; do
  case $1 in
    --ctx) CTX=$2; shift 2;;
    --port) PORT=$2; shift 2;;
    --kv) KVT=${2%%,*}; KVV=${2##*,}; shift 2;;
    --np) NP=$2; shift 2;;
    --draft) DRAFT=$2; shift 2;;
    --no-spec) NOSPEC=1; shift;;
    --dry-run) DRY_RUN=1; shift;;
    --) shift; break;;
    *) break;;
  esac
done

for f in "$MODEL" "$EXE"; do [[ -f $f ]] || { echo "missing $f" >&2; exit 1; }; done
ulimit -c 0

ARGS=(-m "$MODEL" --alias qwen38-27b --host 127.0.0.1 --port "$PORT"
      --device ROCm0 --load-mode dio
      -ngl 99 -fa on -fit off
      -c "$CTX" -np "$NP"
      -ctk "$KVT" -ctv "$KVV" -ctkd "$KVT" -ctvd "$KVV"
      -b 2048 -ub 512
      --jinja --temp 1.0 --top-p 0.95 --top-k 20 --min-p 0
      --reasoning-budget 4096)

if [[ $STREAM == 1 ]]; then
  ARGS+=(--kv-stream --kv-resident-mib 450 --kv-resident-mib-decode 2420)
  # --no-spec: same KV streaming, plain autoregressive decode (benchmark A/B arm)
  [[ $NOSPEC == 0 ]] && ARGS+=(--spec-type draft-mtp,ngram-mod --spec-rs-replay
         --spec-draft-n-max "$DRAFT"
         --spec-ngram-mod-n-max 32 --spec-ngram-mod-n-min 12 --spec-ngram-mod-n-match 24
         --spec-draft-sampling probabilistic)
else
  [[ $NOSPEC == 0 ]] && ARGS+=(--spec-type draft-mtp --spec-draft-n-max 2)
fi
[[ $NP -gt 1 ]] && ARGS+=(--kv-unified)
ARGS+=("$@")

export ROCR_VISIBLE_DEVICES=${ROCR_VISIBLE_DEVICES:-0}
export GPU_MAX_HW_QUEUES=${GPU_MAX_HW_QUEUES:-2}
export DEBUG_HIP_FORCE_ASYNC_QUEUE=${DEBUG_HIP_FORCE_ASYNC_QUEUE:-1}
export DEBUG_HIP_FORCE_GRAPH_QUEUES=${DEBUG_HIP_FORCE_GRAPH_QUEUES:-1}

echo "$EXE ${ARGS[*]}"
[[ $DRY_RUN == 1 ]] && exit 0
exec "$EXE" "${ARGS[@]}"
