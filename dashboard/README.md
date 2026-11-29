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
| `ureq` | 3.5.2 (`default-features = false`) | Small blocking HTTP client for the data layer; no TLS/gzip (plain loopback HTTP). |
| `serde_json` | 1 | Parsing the sidecar's JSON endpoints. |

No plotting crate, no SQLite/rusqlite, no process spawning. Everything else is
`std` + the data layer.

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
    ├── ui.rs             # the egui app (CorralApp), poll thread, PollControl seam
    └── model/            # PURE DATA LAYER — no UI, no globals, fully unit-tested
        ├── mod.rs        prometheus.rs   requests.rs   history.rs
        ├── rate.rs       snapshot.rs     demo.rs       http.rs   collector.rs
```

`src/model/` is unchanged from the original data layer and independent of the UI;
a phase-2 `corral` control panel consumes the same `Snapshot`.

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
5. **Footer** (`egui::Panel::bottom`, visibly separated by its separator line) —
   reserved for the phase-2 engine/config panel; currently shows a muted
   "engine controls — coming from `corral`" placeholder plus the poll count.

Keys: `q`/`Esc` quit, `r` force refresh — handled centrally in `App::logic`.

## How polling works (never blocks the UI)

`Collector::poll()` stays synchronous and one-shot. A dedicated `corral-poll`
`std::thread` calls it, computes the degraded flag, and publishes each `Snapshot`
over an `mpsc` channel, then calls `egui::Context::request_repaint()`. The UI
thread drains the channel with non-blocking `try_recv` in `logic`/`ui` — it never
waits on the network.

A cloneable [`PollControl`](src/ui.rs) handle (`pause`/`resume`/`refresh`) is the
seam the phase-2 panel uses to halt polling while a model loads and resume after.
It is exercised by a headless unit test (windowless `egui::Context::default()`).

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
--all-targets -- -D warnings` / `cargo fmt --check` — all green (43 tests).

## Phase 2

A second phase adds an engine/config control panel (pick an engine, pick a saved
model config, **Load**/**Unload**, engines + configs stored in SQLite) built as a
separate `corral` crate. This dashboard will then depend on it:

```toml
corral = { path = "../corral" }
```

…and render the panel in the reserved footer, handing it a `PollControl` so it can
pause polling during a load. That dependency is **not** added yet; no SQLite,
`rusqlite`, or process-spawning code lives here. The seams are already in place:
the footer area is separated, the data layer exposes `Snapshot` with no globals,
and polling is cancellable/restartable via `PollControl`.
