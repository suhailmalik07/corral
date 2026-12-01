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
    ├── main.rs           # CLI parsing + eframe::run_native + module decls
    ├── ui.rs             # CorralApp: top bar, rail, tabs, overview/requests/logs
    ├── theme.rs          # Theme token struct + card/pill/kpi/sparkline helpers
    ├── gpu.rs            # tolerant sysfs VRAM/temp/power reader + parser tests
    ├── requests_view.rs  # pure filter/sort for the requests table
    ├── control/          # engine/config control over `corral`
    │   ├── mod.rs        # module decls + re-exports
    │   ├── state.rs      # pure panel state machine (no egui/thread) + tests
    │   ├── thread.rs     # control thread, command/event channels, log tail + tests
    │   └── panel.rs      # egui rendering of the left rail
    └── model/            # PURE DATA LAYER — no UI, no globals, fully unit-tested
        ├── mod.rs        prometheus.rs   requests.rs   history.rs
        ├── rate.rs       snapshot.rs     demo.rs       http.rs   collector.rs
```

`src/model/` is unchanged from the original data layer and independent of the UI.

## Layout

The window is a light "Unsloth Desktop"-style surface: a mint→near-white
backdrop (`#EAF6F1` → `#F7FBF9`), a floating white app card (24px radius, soft
shadow, 20px outer margin), pill controls and one emerald accent (`#10B981`).

1. **Top bar** (48px) — 18px mint mark + `corral` wordmark, a model pill
   (`inkling2-mini` etc., from `/v1/models`), then right-aligned status pill
   (`online|degraded|metrics offline|connecting`, dot + 12% light / 18% dark tint),
   `up 2h 14m`, `polled 0.4s ago`, a sun/moon/monitor theme-cycle button, a
   circular refresh button, and a `demo metrics` pill under `--demo`.
2. **Left rail** (260px, fixed) — `Stack`: engine/config dropdowns, full-width
   mint `Load` pill, outlined `Unload` pill (red when a run is ready), refresh
   options; service rows (engine/sidecar/proxy) with dot, pid and
   `up|external|down`; phase/progress/error line. `GPU`: VRAM bar with
   used/total, temperature and board power from sysfs. `Model`: engine, ctx,
   port, loaded config. `Recent runs`: last 4 (`HH:MM kind status`).
3. **Main area** — segmented pill tabs (`Overview`, `Requests`, `Logs`) on an
   inset track, a 22px page heading, then:
   - **Overview** — four KPI tiles (requests, avg tok/s, TTFT, reasoning
     share; 30px value, muted sub, 28px sparkline). `avg tok/s` is the rolling
     mean of the visible throughput window (with the window peak as its sub), so
     a short or finished burst still shows a value instead of a momentary 0. A
     throughput card whose plot grows from 190px to 266px with the viewport
     (≈300px card at 1040p, ≈340px at 812p content height), a compact stat strip
     (prompt/completion tokens,
     stripped tags, retries, request mean), an info banner when control tokens
     were stripped, and a **Recent requests** card (time, status, client, ms,
     tok/s, prompt, tokens) with `View all →`. The `prompt` cell packs prompt
     tokens, prefill rate and prefill time (`512 tok·2.4k/s·210ms`), using TTFT
     as the prefill-time proxy. It shows 3–5 whole rows fitting the card
     (never a half row); when truncated it adds `+N more in Requests →`. The
     chart caption and x ticks derive from the actual history span
     (`-30s, -20s, -10s, now`).
   - **Requests** — pill search (id/client/status), status filter chips with
     counts, clickable `time|ms|ttft|tok/s|tokens` headers, a `prompt` column
     (`tokens·t/s·ms`), fixed-width numeric columns right-aligned against a
     20px gutter, capped id/client columns
     (id ≤280, client ≤150; 55/45 flex below the caps) with the surplus as a
     middle spacer, 44px rows with hover/selection, and a 320px detail drawer.
     `client` drops first, then `prompt`, then `ret`, when narrow; long ids
     ellipsise with the full id in the hover tooltip.
   - **Logs** — kind chips (engine/sidecar/proxy), `Follow` toggle, refresh, and
     an 11px mono tail of the active run's log on an inset surface. The control
     thread reads at most 256 KB per request and the UI keeps only one request
     in flight (so a long model load never queues a backlog).
4. **Offline / connecting** — the main area shows a centred card with the URL,
   the connection error and a `Retry` pill; it is never blank.

Keys: `q` quit, `Esc` close the request drawer (or quit when closed), `r` force
refresh, `l` load, `u` unload, `F5` refresh status — all handled centrally in
`App::logic`; `l`/`u`/`F5` only fire when no text field has focus.


## Themes

The UI ships **light**, **dark** and **system** choices, all driven by the
`Theme` token struct in `src/theme.rs` (no colour literals outside it).

| token | light | dark |
|---|---|---|
| backdrop | `#EAF6F1` → `#F7FBF9` | `#0A0F0D` → `#0E1512` |
| surface / inset | `#FFFFFF` / `#F1F4F2` | `#121A16` / `#0D1411` |
| hover / selected / row-alt | `#F6F8F7` / `#EAF6F1` / `#FAFCFB` | `#18211C` / `#16302A` / `#101713` |
| border / strong | `#E5EAE7` / `#D8DFDB` | `#22302A` / `#2E4038` |
| text / muted / faint | `#101828` / `#667085` / `#98A2B3` | `#E9F1ED` / `#93A49D` / `#67786F` |
| accent / hover / on-accent | `#10B981` / `#0EA371` / `#FFFFFF` | `#34D399` / `#4ADE9F` / `#06241A` |
| ok / warn / err / info | `#10B981` / `#F59E0B` / `#EF4444` / `#3B82F6` | `#34D399` / `#FBBF24` / `#F87171` / `#60A5FA` |

Status pills tint at 12% (light) / 18% (dark). Card and app shadows are theme
fields (`rgba(16,24,40,…)` in light, `rgba(0,0,0,…)` in dark). Selection, text
cursor, hyperlinks and scrollbars are themed through `Visuals` too.

`--theme light|dark|system` / `IE_DASHBOARD_THEME` set the initial choice
(default **system**). The top-bar sun/moon/monitor button and `t` cycle
light → dark → system → light. The choice (not the resolved theme) is stored in
`$XDG_CONFIG_HOME/corral-dashboard/theme` (fallback
`~/.config/corral-dashboard/theme`); read/write failures are silent. `system`
re-resolves every ~5 s on a background thread: XDG portal → GNOME
`color-scheme` → GTK theme name → light, keeping the last result on transient
failure.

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

Flags: `--demo|-d`, `--url|-u URL`, `--interval|-i MS`, `--theme
light|dark|system`, `--tab overview|requests|logs`, `--maximized`. Env:
`IE_DASHBOARD_URL`, `IE_DASHBOARD_THEME`, `IE_DASHBOARD_TAB`,
`IE_DASHBOARD_GPU_CARD` (`card1` or `1`) to pin the GPU when several are
present. A window is required: launch from the desktop
(`DISPLAY`/`WAYLAND_DISPLAY` are set on this box). Verified here with `cargo
build` / `cargo test` / `cargo clippy --all-targets -- -D warnings` / `cargo fmt
--check` — all green (125 tests).

## Loading/unloading from the UI

1. Run `corral seed` once (from `../corral`) to discover engines and create the
   configs, then start the dashboard. If the store is empty the pickers are empty;
   use the **refresh options** link after seeding.
2. Pick a config (it preselects its engine), press **Load** (or `l`). The panel
   shows `loading — starting <config>…` with elapsed time while `corral` starts
   engine → sidecar → proxy and waits for the health check.
3. On success it shows `ready` and the live line flips to `up`; on failure the
   `ControlError` is shown verbatim in red with the log tail monospace/scrollable.
4. Press **Unload** (or `u`). A ready run asks "Unload `<config>`? This frees
   VRAM" once; confirm to tear the stack down (proxy → sidecar → engine).
5. Open **Logs** and choose engine/sidecar/proxy to tail the active run's log;
   `Follow` keeps it pinned to the bottom.

Note: `--demo` only affects the *metrics* (synthetic, for viewing without a
running engine); the rail is the real stack. In demo mode the Stack/GPU/Model
section labels carry a small `live` tag and the top bar says `demo metrics`. The
demo seeds a full 60s history, five recent requests and a healthy ~104 tok/s
stream. The control panel is always real and will genuinely start/stop engines
via `corral`.

## Phase 2

Phase 2 (this panel) is implemented on top of the `corral` library:

```toml
corral = { path = "../corral" }
```

The panel lives in `src/control/`: a pure, unit-tested state machine
(`state.rs`), the control thread + channels (`thread.rs`, with its `Actions`
trait so tests stub process actions against a temp DB), and the egui rendering
(`panel.rs`). No SQLite/`rusqlite` or process-spawning code lives in this crate.
