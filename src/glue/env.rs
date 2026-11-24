//! Configuration and per-isolate state (design 1.6, F1 step 7): every name of
//! `core::config::ALL_NAMES` is read from the `Env` (vars and secrets alike) into a `RawConfig`,
//! parsed once per isolate, and its warnings or its error are logged once. The runtime type and
//! the per-invocation `Ctx` live here too.

use std::cell::RefCell;
use std::rc::Rc;

use la_commu_core::config::{parse_public_key, Config, RawConfig, ALL_NAMES};
use la_commu_core::flow::{Ctx, IsolateState, Runtime};
use la_commu_core::io::{Level, Logger};
use wasm_bindgen::JsValue;
use worker::Env;

use super::discord_http::WorkerDiscord;
use super::log::WorkerLog;
use super::openai_http::WorkerOpenAi;
use super::page_client::WorkerPages;
use super::queues::WorkerQueues;
use super::store_client::StoreStub;
use super::timer::WorkerTimer;

/// The Worker's port implementations.
pub struct WorkerRuntime;

impl Runtime for WorkerRuntime {
    type Page = WorkerPages;
    type OpenAi = WorkerOpenAi;
    type Discord = WorkerDiscord;
    type Store = StoreStub;
    type Queues = WorkerQueues;
    type Timer = WorkerTimer;
    type Log = WorkerLog;
}

/// What an isolate knows about its configuration.
pub struct Isolate {
    /// The parsed configuration, or its error (`🛑 Invalid configuration: …` was logged).
    pub config: Result<Rc<Config>, String>,
    /// `DISCORD_PUBLIC_KEY` (F1 step 2: missing or invalid → 401 for every POST).
    pub public_key: Option<[u8; 32]>,
    /// `LOG_LEVEL` (INFO when the configuration does not parse).
    pub log: WorkerLog,
    /// The blocked-user memo (m4).
    pub state: Rc<IsolateState>,
}

impl Isolate {
    /// `/health` answers 200 only when the configuration and the public key parse (F11).
    pub fn healthy(&self) -> bool {
        self.config.is_ok() && self.public_key.is_some()
    }

    /// The ports of one invocation.
    pub fn ctx(&self, env: &Env, config: &Rc<Config>) -> Ctx<WorkerRuntime> {
        Ctx {
            config: config.clone(),
            page: WorkerPages::new(),
            openai: WorkerOpenAi::new(config.clone()),
            discord: WorkerDiscord::new(config.clone(), self.log),
            store: StoreStub::new(env),
            queues: WorkerQueues::new(env.clone()),
            timer: WorkerTimer,
            log: self.log,
            isolate: self.state.clone(),
        }
    }
}

thread_local! {
    static ISOLATE: RefCell<Option<Rc<Isolate>>> = const { RefCell::new(None) };
}

/// A string binding (var or secret); `None` when unset.
fn string_binding(env: &Env, name: &str) -> Option<String> {
    js_sys::Reflect::get(env.as_ref(), &JsValue::from_str(name))
        .ok()
        .and_then(|v| v.as_string())
}

fn read_raw(env: &Env) -> RawConfig {
    let mut raw = RawConfig::new();
    for name in ALL_NAMES {
        if let Some(value) = string_binding(env, name) {
            raw.set(name, &value);
        }
    }
    raw
}

fn build(raw: &RawConfig) -> Isolate {
    let (config, log) = match Config::parse(raw) {
        Ok((config, warnings)) => {
            let log = WorkerLog::new(config.log_level);
            for warning in &warnings {
                log.warn(warning);
            }
            (Ok(Rc::new(config)), log)
        }
        Err(e) => {
            let log = WorkerLog::new(Level::Info);
            log.error(&format!("🛑 Invalid configuration: {e}"));
            (Err(e.0), log)
        }
    };
    let public_key = parse_public_key(raw.get("DISCORD_PUBLIC_KEY"));
    if public_key.is_none() {
        let problem = match raw.get("DISCORD_PUBLIC_KEY") {
            None | Some("") => "DISCORD_PUBLIC_KEY is required",
            Some(_) => "DISCORD_PUBLIC_KEY must be 64 hex characters.",
        };
        log.error(&format!("🛑 Invalid configuration: {problem}"));
    }
    Isolate {
        config,
        public_key,
        log,
        state: Rc::new(IsolateState::default()),
    }
}

/// The isolate's state, built on first use.
pub fn isolate(env: &Env) -> Rc<Isolate> {
    if let Some(isolate) = ISOLATE.with(|slot| slot.borrow().clone()) {
        return isolate;
    }
    let isolate = Rc::new(build(&read_raw(env)));
    ISOLATE.with(|slot| *slot.borrow_mut() = Some(isolate.clone()));
    isolate
}
