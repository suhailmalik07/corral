# corral

Local LLM stack for an RX 9070 XT (16 GB, `gfx1201`) on Fedora: one model at a
time behind a guard-rail proxy, with a registry, a lifecycle supervisor and a
native dashboard.

## Components

| path | what |
|---|---|
| `corral/` | `corral` CLI + library: SQLite registry (engines, configs, runs, settings) and the supervisor for the engine, the sidecar and the Claude proxy |
| `sidecar/` | `ie-sidecar`, the guard-rail proxy on `:8090`: strips leaked control tokens, validates tool calls, caps thinking, exposes `/metrics` and `/requests` |
| `dashboard/` | `corral-dashboard`, an egui/eframe window: engine status, token/rate metrics, sparkline, request table |
| `serve-*.sh` | engine launchers with the tuned per-model flags (KV settings, ctx, effort) |
| `legacy/` | retired `model.sh` / `code.sh`, reference only |

## Quick start

```bash
just install                                   # build + install the corral CLI (~/.local/bin)

corral seed                                    # discover engines, create the four configs
corral up inkling-200k                         # engine :18090 + sidecar :8090 + proxy :8091
corral status
corral code opencode                           # or claude, pi
corral down                                    # frees VRAM
```

`just` on its own lists every recipe (`build`, `test`, `lint`, `status`,
`dashboard`, `demo`, `uninstall`). `BIN_DIR=/usr/local/bin just install`
installs somewhere else.

`corral logs` tails the current run logs; `corral settings` prints ports and
flags (`--set KEY=VALUE` to change one, e.g. `use_sidecar=0` to run the engine
directly on the client port).

## Configs

`corral seed` creates four, each pointing at an existing launcher script so the
tuned flags stay in one place:

| name | launcher | ctx | proxy effort |
|---|---|---|---|
| `inkling-200k` | `rdna4-amd-infer/serve-inkling2.sh` | 204800 | high |
| `qwen38-200k` | `serve-qwen38-llama.sh` | 204800 | medium |
| `bonsai-128k` | `serve-bonsai.sh` | 131072 | medium |
| `qwen38ie-legacy` | `rdna4-amd-infer/serve-qwen38.sh` | 204800 | medium |

`corral config-save` adds more; `arg_template` (`{model}`, `{ctx}`, `{port}`,
`{workdir}`) covers engines whose flags do not fit the default
`--model/--ctx/--port` shape.

## Safety rules

- One engine at a time; `up` refuses a port that is already answering.
- Only processes started by `corral` are ever signalled (pid + `/proc` start
  ticks must match), so a hand-started engine or sidecar is reported as
  `external` and left alone.
- Children run in their own session with `RLIMIT_CORE=0` (an engine crash would
  otherwise write a ~15 GB core file).
- Failed `up` rolls back what it started and names the failing step.

## Dashboard

```bash
cd dashboard && cargo run          # live, polls :8090 every 500 ms
cd dashboard && cargo run -- --demo
```

![Overview, light](docs/screenshots/overview-light.png)
![Overview, dark](docs/screenshots/overview-dark.png)

Native `egui` window with a light/dark/system theme (`t` cycles, or
`--theme light|dark|system`):

- **Overview** — requests, rolling-average tok/s, TTFT and reasoning share with
  trend sparklines; throughput chart (decode tok/s + req/min) with hover
  crosshair; a guard banner whenever control tokens were stripped; the five
  newest requests with prompt tokens, prefill rate and prefill time.
- **Requests** — search, status filters, sortable columns, and a detail drawer
  with `Copy id`.
- **Logs** — live tail of the engine / sidecar / proxy log, with follow.
- **Left rail** — engine and config pickers, `Load`/`Unload` (with a
  confirmation before freeing VRAM), service state, VRAM/temp/power, model and
  recent runs.

![Requests](docs/screenshots/requests-light.png)

## Database

`~/.local/share/corral/corral.db` (override with `CORRAL_DB`), WAL, versioned
schema; run logs under `~/.local/share/corral/logs/`.
