//! `corral-dashboard` — a native monitoring dashboard for the local-LLM stack.
//!
//! Ships a pure, GPUI/egui-free **data layer** (`model`) that polls the
//! `ie-sidecar` observability endpoints, parses Prometheus text and the request
//! ring, computes rates/deltas, and produces a [`model::Snapshot`].
//!
//! The UI is an [`eframe`]/[`egui`] app in the `corral-dashboard` binary
//! (`src/main.rs` + `src/ui.rs`). The data layer is independent of it: a
//! phase-2 `corral` control panel (engine/config, SQLite-backed) consumes the
//! same `Snapshot` — see `README.md`.

#![forbid(unsafe_code)]

pub mod model;
