# legacy

Retired launchers, kept for reference only. Nothing here is used, tested or
maintained.

| file | was | replaced by |
|---|---|---|
| `model.sh` | load/unload one model, start the sidecar and the Claude proxy, `status`/`logs` | `corral up`, `corral down`, `corral status`, `corral logs`, `corral settings` |
| `code.sh` | start Claude Code / OpenCode / pi against the local model | `corral code claude\|opencode\|pi` |

Both snapshots are the exact files removed on 2026-11-29, before the switch.
The engine launchers they called (`serve-bonsai.sh`, `serve-qwen38-llama.sh`,
`rdna4-amd-infer/serve-*.sh`) are still live and are what the seeded `corral`
configs execute — the tuned flags live there, not in these scripts.
