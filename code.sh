#!/usr/bin/env bash
# Start a coding agent against the local model on :8090 (load it first: ./model.sh [bonsai|inkling]).
#   ./code.sh claude   [claude args...]     Claude Code, via the proxy on :8091
#   ./code.sh opencode [opencode args...]   OpenCode, straight to :8090, the loaded model preselected
#   ./code.sh pi       [pi args...]         pi coding agent, straight to :8090 (provider in ~/.pi/agent/models.json)
# Claude Code runs with --dangerously-skip-permissions: the model can edit files and run commands without asking.
# Your normal `claude` / `opencode` setup is not touched; quitting the agent leaves the model loaded.
set -euo pipefail
HERE="$(dirname "$(readlink -f "$0")")"

need() { curl -sf -m 3 "$1" >/dev/null 2>&1 || { echo "$2 is not running. Load the model first:  $HERE/model.sh" >&2; exit 1; }; }

# Which model ./model.sh loaded on :8090 decides the model entry each tool uses:
#   qwen38 : Qwen3.8-27B (models "inkling/qwen38-27b"), thinking medium
#   bonsai : Bonsai 2.5 27B (models "inkling/bonsai"), thinking medium
#   inkling: Inkling 2 Mini (models "inkling/inkling2-mini"), thinking low
# Context is read from the running server (/props), so any --ctx works; the _CTX values below
# are only fallbacks for engines that don't report one (ie-serve).
tool=${1:-}; shift || true
[[ $tool == claude || $tool == opencode || $tool == pi ]] && need http://127.0.0.1:8090/v1/models "the model server (:8090)"
if curl -sf -m 3 http://127.0.0.1:8090/v1/models 2>/dev/null | grep -q '"qwen38-27b"'; then
  M=qwen38-27b CLAUDE_CTX=122880 THINK=medium
elif curl -sf -m 3 http://127.0.0.1:8090/v1/models 2>/dev/null | grep -q '"bonsai"'; then
  M=bonsai CLAUDE_CTX=120000 THINK=medium
else
  M=inkling2-mini CLAUDE_CTX=190000 THINK=low
fi
# llama-server reports its real context window; ask it instead of trusting the fallbacks above.
if NCTX=$(curl -sf -m 3 http://127.0.0.1:8090/props 2>/dev/null \
          | grep -o '"n_ctx":[[:space:]]*[0-9]*' | head -1 | tr -dc '0-9') && [[ -n $NCTX && $NCTX -gt 16384 ]]; then
  CLAUDE_CTX=$(( NCTX - 8192 ))   # keep room for the 8K reply
fi
case $tool in
  claude)
    need http://127.0.0.1:8091/v1/models "the Claude proxy (:8091)"
    export ANTHROPIC_BASE_URL=http://127.0.0.1:8091 ANTHROPIC_AUTH_TOKEN=local-dummy
    export ANTHROPIC_MODEL=$M ANTHROPIC_DEFAULT_OPUS_MODEL=$M ANTHROPIC_DEFAULT_SONNET_MODEL=$M \
           ANTHROPIC_DEFAULT_HAIKU_MODEL=$M ANTHROPIC_DEFAULT_FABLE_MODEL=$M \
           CLAUDE_CODE_SUBAGENT_MODEL=$M CLAUDE_CODE_SUBAGENT_MODEL_FORCE=1
    # leave room in the server's context for the 8K reply (and a margin)
    export CLAUDE_CODE_MAX_CONTEXT_TOKENS=${CLAUDE_CODE_MAX_CONTEXT_TOKENS:-$CLAUDE_CTX} CLAUDE_CODE_MAX_OUTPUT_TOKENS=8192
    export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 DISABLE_ERROR_REPORTING=1 \
           CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS=1 CLAUDE_CODE_ATTRIBUTION_HEADER=0 API_TIMEOUT_MS=1800000
    exec claude --dangerously-skip-permissions "$@";;
  opencode)
    # Select the local model for this run only (your opencode.json is not changed). --standalone gives it a
    # private server: the shared background service wouldn't see this environment variable.
    export OPENCODE_CONFIG_CONTENT="{\"model\":\"inkling/$M\"}"
    case ${1:-} in
      ''|-*|run) exec opencode ${1:+"$1"} --standalone "${@:2}";;
      *) exec opencode "$@";;   # other subcommands (models, session, ...) pass straight through
    esac;;
  pi)
    # the "inkling" provider is defined in ~/.pi/agent/models.json. The npm install's `pi` link is missing from
    # PATH, so run the CLI from the package if needed. Thinking matches the Claude proxy's per-model level.
    if command -v pi >/dev/null; then PI=(pi)
    else PI=(node "$(npm prefix -g)/lib/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"); fi
    args=(--model "inkling/$M")
    [[ " $* " == *" --thinking "* ]] || args+=(--thinking "${PI_THINKING:-$THINK}")
    exec "${PI[@]}" "${args[@]}" "$@";;
  *)
    sed -n '2,7p' "$0"; exit 1;;
esac
