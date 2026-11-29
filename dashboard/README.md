# corral-dashboard

A native monitoring dashboard for the local-LLM stack: polls the `ie-sidecar`
guard-layer proxy and renders engine status, token/rate metrics, a `tok/s`
sparkline, and the recent-request ring.

**UI framework: `egui`/`eframe`** (the GPUI plan was dropped — see
[Why GPUI was dropped](#why-gpui-was-dropped) below, kept as rationale).

---

## Dependency decision

| Crate | Version | Why |
|---|---|---|
| `eframe` / `egui` | **0.37.0** (latest stable; `rust-version` 1.95) | Immediate-mode UI. Verified to build here: its `wgpu` renderer and `winit` (wayland/x11/xkbcommon) backend **dlopen** the system libraries at runtime, so the missing `-devel` headers on this box do not affect the build. Verified with `cargo info eframe` + docs.rs + a clean probe build. |
| `corral` | path `../corral` | The control plane (SQLite registry + lifecycle supervisor). Used only on the dedicated control thread. |
| `ureq` | 3.5.2 (`default-features = false`) | Small blocking HTTP client for the data layer; no TLS/gzip (plain loopback HTTP). |
| `serde_json` | 1 | Parsing the sidecar's JSON endpoints. |

No plotting crate, no direct `rusqlite`/SQLite, and no process spawning in this
crate — all of that lives inside `corral`, driven from the control thread only.

## Why GPUI was dropped (rationale, kept for the record)

GPUI cannot be built on this machine, for two independent reasons, both verified
by actually running the build:

1. **The only fetchable GPUI (`gpui = "0.2.2"` on crates.io) fails to compile.**
   A clean probe build dies in a transitive dependency:
   ```
   error[E0425]: cannot find value `ENOATTR` in crate `::libc`
      --> .../xattr-0.2.3/src/sys/mod.rs:12:56
   12 |    pub const ENOATTR: ::libc::c_int = ::libc::ENOATTR;
   ```
   `libc 0.2.191` removed `ENOATTR` (alias of `ENODATA`); pinned `xattr 0.2.3`
   still references it.

2. **Missing `-devel` system packages** (no passwordless sudo): `pkg-config
   --exists vulkan xkbcommon fontconfig` → all MISSING, headers absent. GPUI
   links `libxkbcommon`/`fontconfig` at build time; the runtime `.so` files *are*
   present, so a dlopen-based toolkit (egui/eframe) is fine.

The **current** upstream GPUI is also unusable here: Zed `main` requires an
unpublished `gpui_platform` crate and `*.workspace = true` dependency inheritance,
so `gpui = { git = … }` does not build outside the Zed workspace.

Evidence URLs:
- https://crates.io/crates/gpui/0.2.2 · https://docs.rs/gpui/0.2.2
- https://github.com/zed-industries/zed/blob/main/crates/gpui/README.md
- https://github.com/zed-industries/zed/blob/main/crates/gpui/Cargo.toml
- https://github.com/zed-industries/zed/blob/main/crates/gpui/examples/hello_world.rs
- https://github.com/longbridge/gpui-kit (component lib — skipped, targets a newer gpui)
- eframe 0.37: https://docs.rs/eframe/0.37.0 · https://github.com/emilk/egui

## Crate layout

```
dashboard/
├── Cargo.toml            # package "corral-dashboard"; lib corral_dashboard + bin corral-dashboard
├── README.md
└── src/
    ├── lib.rs            # pub mod model (data layer only) + #![forbid(unsafe_code)]
    ├── main.rs           # CLI parsing + eframe::run_native
    ├── ui.rs             # the egui app (CorralApp), metrics poll thread, PollControl
    ├── control/          # PHASE 2 — engine/config panel over `corral`
    │   ├── mod.rs        # module decls + re-exports
    │   ├── state.rs      # pure panel state machine (no egui/thread) + tests
    │   ├── thread.rs     # control thread, command/event channels, Actions trait + tests
    │   └── panel.rs      # egui rendering of the footer panel
    └── model/            # PURE DATA LAYER — no UI, no globals, fully unit-tested
        ├── mod.rs        prometheus.rs   requests.rs   history.rs
        ├── rate.rs       snapshot.rs     demo.rs       http.rs   collector.rs
```

`src/model/` is unchanged from the original data layer and independent of the UI.

## Layout (top to bottom)

1. **Header** (`egui::Panel::top`) — status dot (green **up** / amber **degraded**
   / red **down** / grey **connecting**), base URL, loaded model id from
   `/v1/models` (first `data[].id`), uptime (time since first successful poll),
   last poll time, and the connection error inline. Under `--demo` it shows a
   "synthetic demo" tag.
2. **Metric cards** — requests (total + req/min), prompt/completion/reasoning
   tokens, reasoning share %, stripped tags, retries, TTFT last/mean, decode
   tok/s. Laid out as a responsive grid (columns by available width), not a fixed
   row.
3. **Throughput sparkline** — last 60 samples of decode tok/s, drawn with
   `egui::Painter` (filled baseline + line), with min/mean/max labels.
4. **Recent requests table** — `egui::Grid` inside a `ScrollArea`; short id,
   client, status, ms, ttft, tok/s, tokens, retries, stripped; status coloured
   2xx green / 4xx amber / 5xx+err red; capped at the 50 newest.
5. **Footer / engine-control panel** (`egui::Panel::bottom`, visibly separated
   by its separator line):
   - **Pickers** — engine dropdown (`name`, `(MISSING)` when the program doesn't
     exist) and config dropdown (`name — engine #id, ctx`); selecting a config
     preselects its engine.
   - **Buttons** — `Load` (enabled when idle + a config is selected + nothing
     running), `Unload` (enabled when something is running or loading), `Refresh`.
   - **Live state** — `engine` / `sidecar` / `proxy`, each with pid, port, and
     `up`/`external`/`down`, refreshed every 1 s by the control thread.
   - **Load progress** — `loading — starting <config>…` with elapsed seconds,
     then `ready`, or the `ControlError` message verbatim in red with the log tail
     monospace and scrollable.
   - **Recent runs** — last 5 rows (`config_id`, kind, status, `HH:MM:SS`).
   - **Safety** — unloading a ready run asks once ("Unload `<config>`? This frees
     VRAM") with Yes/Cancel.

Keys: `q`/`Esc` quit, `r` force refresh, `l` load, `u` unload, `F5` refresh
status — all handled centrally in `App::logic`; `l`/`u`/`F5` only fire when no
text field has focus.

## How polling works (never blocks the UI)

`Collector::poll()` stays synchronous and one-shot. A dedicated `corral-poll`
`std::thread` calls it, computes the degraded flag, and publishes each `Snapshot`
over an `mpsc` channel, then calls `egui::Context::request_repaint()`. The UI
thread drains the channel with non-blocking `try_recv` in `logic`/`ui` — it never
waits on the network.

A cloneable [`PollControl`](src/ui.rs) handle (`pause`/`resume`/`refresh`) is the
seam the panel uses to halt metrics polling while a model loads and resume after.
It is exercised by a headless unit test (windowless `egui::Context::default()`).

## How the control panel is threaded

`Store`/`rusqlite::Connection` is `Send` but not `Sync`, and `Stack` borrows the
store, so nothing is shared: one dedicated `corral-control` thread owns the
`Store` and, per command, builds `Supervisor`/`ServiceManager`/`Stack` by borrowing
its own store. Commands go in over `mpsc`, events come out; the render thread only
drains events with `try_iter` in `logic`/`ui`. The load itself is blocking (a 200K
model can take minutes) but runs on that thread, so the UI stays responsive and
the metrics poll is paused via `PollControl` during the load.

## How to run

```sh
cd dashboard && cargo run                          # live: poll http://127.0.0.1:8090 @ 500 ms
cd dashboard && cargo run -- --demo                # synthetic data, no engine needed
cargo run -- --url http://127.0.0.1:18090 --interval 1000
IE_DASHBOARD_URL=http://127.0.0.1:8090 cargo run   # env override (--url wins)
```

Flags: `--demo|-d`, `--url|-u URL`, `--interval|-i MS`. Env: `IE_DASHBOARD_URL`.
A window is required: launch from the desktop (`DISPLAY`/`WAYLAND_DISPLAY` are set
on this box). Verified here with `cargo build` / `cargo test` / `cargo clippy
--all-targets -- -D warnings` / `cargo fmt --check` — all green (59 tests).

## Loading/unloading from the UI

1. Run `corral seed` once (from `../corral`) to discover engines and create the
   configs, then start the dashboard. If the store is empty the pickers are empty;
   use the **Refresh** button after seeding.
2. Pick a config (it preselects its engine), press **Load** (or `l`). The panel
   shows `loading — starting <config>…` with elapsed time while `corral` starts
   engine → sidecar → proxy and waits for the health check.
3. On success it shows `ready` and the live line flips to `up`; on failure the
   `ControlError` is shown verbatim in red with the log tail monospace/scrollable.
4. Press **Unload** (or `u`). A ready run asks "Unload `<config>`? This frees
   VRAM" once; confirm to tear the stack down (proxy → sidecar → engine).

Note: `--demo` only affects the *metrics* (synthetic, for viewing without a
running engine); the control panel is always real and will genuinely start/stop
engines via `corral`.

## Phase 2

Phase 2 (this panel) is implemented on top of the `corral` library:

```toml
corral = { path = "../corral" }
```

The panel lives in `src/control/`: a pure, unit-tested state machine
(`state.rs`), the control thread + channels (`thread.rs`, with its `Actions`
trait so tests stub process actions against a temp DB), and the egui rendering
(`panel.rs`). No SQLite/`rusqlite` or process-spawning code lives in this crate.
