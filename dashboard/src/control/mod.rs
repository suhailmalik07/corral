//! The engine/config control panel (phase 2): a Load/Unload UI over the `corral`
//! library, running on a dedicated thread.
//!
//! * [`state`] — the pure panel state machine (no egui, no thread).
//! * [`thread`] — the control thread and its command/event channels.
//! * [`panel`] — the egui rendering of the panel.

pub mod panel;
pub mod state;
pub mod thread;

pub use state::{PanelState, UnloadAction};
pub use thread::{ControlHandle, Event};
