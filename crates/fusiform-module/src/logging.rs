//! Fleet log format and retention for the supervised module's own log lines.
//!
//! A supervised module's stderr is captured separately by the daemon, so its own
//! lines are written as `cortexkit-log/v1` segments under `logs/` in the module
//! data directory and are not also copied to stderr. When the log directory
//! cannot be opened, `cortexkit-log` falls back to stderr by itself. The texts
//! that may leave the computer in a problem report are listed in
//! `doctor-manifest.json` and served by `ck-fusiform doctor manifest`.

use std::path::PathBuf;

use cortexkit_log::{Config, Crates, Handle, LogLayer};

use crate::MODULE_ID;

/// Logger configuration for a supervised process. Reads `SUBC_MODULE_ID` and the
/// retention knobs when the daemon supplies them, and falls back to this
/// module's own id so running the binary by hand still logs beside its store.
pub fn config() -> Config {
    Config::from_env().unwrap_or_else(|_| Config::for_module(MODULE_ID))
}

/// Logger configuration writing segments to `logs_dir` at the default `info`
/// level, for callers composing their own subscriber.
pub fn config_in(logs_dir: PathBuf) -> Config {
    let mut config = Config::for_module(MODULE_ID);
    config.logs_dir = logs_dir;
    config.spec = Some("info".to_owned());
    config
}

/// Crate policy that keeps this module's own crates on logger `fusiform` (or a
/// dotted component) and labels other crates `fusiform.dep.<crate>` capped at
/// WARN unless `CK_LOG` names them, so transport retries do not drown module
/// events.
pub fn crates() -> Crates {
    Crates::new().own(["fusiform_module", "ck_fusiform", "fusiform_store"])
}

/// The fleet layer writing to `logs_dir` without setting a process-global
/// subscriber or panic hook, for callers that compose their own subscriber.
pub fn layer_in(logs_dir: PathBuf) -> Result<(LogLayer, Handle), cortexkit_log::InitError> {
    cortexkit_log::layer(config_in(logs_dir))
        .map(|(layer, handle)| (layer.with_crates(crates()), handle))
}

/// Install the fleet logger as the process-global `tracing` subscriber.
///
/// Logging must never decide whether the module starts: if another subscriber
/// is already installed, `init` declines and the module continues without it.
/// An unopenable log folder does not make `init` fail; the crate falls back to
/// stderr and swallows later write errors.
pub fn init() {
    let _ = cortexkit_log::init_with_crates(config(), crates());
}
