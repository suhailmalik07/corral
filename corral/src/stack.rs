//! Stack orchestration: the engine plus the sidecar and Claude proxy as one
//! unit, mirroring what `model.sh` does in one shot.
//!
//! * [`Stack::up`] starts engine → sidecar (if `use_sidecar`) → proxy, rolling
//!   back anything it started on failure (never external processes).
//! * [`Stack::down`] stops in reverse order: proxy → sidecar → engine.
//! * [`Stack::status`] reports the engine plus each service.

use crate::error::{ControlError, UpStep};
use crate::services::{ServiceManager, ServiceStatus};
use crate::store::{RUN_KIND_PROXY, RUN_KIND_SIDECAR};
use crate::supervisor::{Status, Supervisor};

/// The full stack state for `status --json`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StackStatus {
    /// The engine state.
    pub engine: Status,
    /// The sidecar state (`None` when `use_sidecar` is off).
    pub sidecar: Option<ServiceStatus>,
    /// The Claude proxy state.
    pub proxy: ServiceStatus,
}

/// Owns the engine supervisor and the service manager and sequences them.
pub struct Stack<'a> {
    supervisor: Supervisor<'a>,
    services: ServiceManager<'a>,
}

impl<'a> Stack<'a> {
    /// Build a stack from an engine supervisor and a service manager that share
    /// the same store.
    pub fn new(supervisor: Supervisor<'a>, services: ServiceManager<'a>) -> Self {
        Stack {
            supervisor,
            services,
        }
    }

    /// Bring the whole stack up for `config_id`, in order: engine, sidecar (if
    /// `use_sidecar`), proxy. On failure, rolls back the engine and any services
    /// this call started (external processes are left alone) and returns a typed
    /// [`ControlError::StackUp`] naming the failing step.
    pub fn up(&self, config_id: i64) -> Result<(), ControlError> {
        // 1. Engine.
        self.supervisor
            .load(config_id)
            .map_err(|e| ControlError::StackUp {
                step: UpStep::Engine,
                message: e.to_string(),
            })?;

        let config = self.store().get_config(config_id)?;
        let use_sidecar = self.use_sidecar()?;

        // 2. Sidecar (skipped when use_sidecar is off).
        let mut sidecar_started = false;
        if use_sidecar {
            match self.services.start_sidecar(config_id, config.port) {
                Ok(Some(_)) => sidecar_started = true,
                Ok(None) => {} // already running externally
                Err(e) => {
                    let _ = self.supervisor.unload();
                    return Err(ControlError::StackUp {
                        step: UpStep::Sidecar,
                        message: e.to_string(),
                    });
                }
            }
        }

        // 3. Proxy.
        let effort = match &config.proxy_effort {
            Some(e) => e.clone(),
            None => self.store().setting("proxy_effort")?,
        };
        match self.services.start_proxy(config_id, &effort) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Ok(()), // already running externally
            Err(e) => {
                if sidecar_started {
                    let _ = self.services.stop(RUN_KIND_SIDECAR);
                }
                let _ = self.supervisor.unload();
                Err(ControlError::StackUp {
                    step: UpStep::Proxy,
                    message: e.to_string(),
                })
            }
        }
    }

    /// Tear the stack down in reverse order: proxy, sidecar, engine. External
    /// processes are never touched; only pid + start-ticks matches are signalled.
    pub fn down(&self) -> Result<(), ControlError> {
        self.services.stop(RUN_KIND_PROXY)?;
        self.services.stop(RUN_KIND_SIDECAR)?;
        self.supervisor.unload()?;
        Ok(())
    }

    /// The engine status plus each service (`None` sidecar when disabled).
    pub fn status(&self, health_probe: bool) -> StackStatus {
        let engine = self.supervisor.status(health_probe);
        let sidecar = if self.use_sidecar().unwrap_or(true) {
            Some(
                self.services
                    .status(RUN_KIND_SIDECAR, self.setting_port("front_port")),
            )
        } else {
            None
        };
        let proxy = self
            .services
            .status(RUN_KIND_PROXY, self.setting_port("proxy_port"));
        StackStatus {
            engine,
            sidecar,
            proxy,
        }
    }

    fn store(&self) -> &crate::store::Store {
        self.supervisor.store()
    }

    fn use_sidecar(&self) -> Result<bool, ControlError> {
        let v = self.store().setting("use_sidecar")?;
        Ok(v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
    }

    fn setting_port(&self, key: &str) -> u16 {
        self.store()
            .setting(key)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }
}
