//! `console.debug/log/warn/error` with the `LOG_LEVEL` filter (design 9.7). Workers Logs and
//! `wrangler tail` take the level from the console method, so lines carry no level prefix.

use la_commu_core::io::{Level, Logger};
use wasm_bindgen::JsValue;

/// The Worker's logger: lines below `min` are dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerLog {
    min: Level,
}

impl WorkerLog {
    pub fn new(min: Level) -> Self {
        WorkerLog { min }
    }
}

impl Logger for WorkerLog {
    fn enabled(&self, level: Level) -> bool {
        level >= self.min
    }

    fn log(&self, level: Level, message: &str) {
        // Some flows call `log` directly with a computed level, so the filter applies here too.
        if level < self.min {
            return;
        }
        let line = JsValue::from_str(message);
        match level {
            Level::Debug => web_sys::console::debug_1(&line),
            Level::Info => web_sys::console::log_1(&line),
            Level::Warning => web_sys::console::warn_1(&line),
            Level::Error => web_sys::console::error_1(&line),
        }
    }
}
