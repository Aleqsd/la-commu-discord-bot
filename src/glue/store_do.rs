//! The `Store` Durable Object (design 2): a thin adapter from the stub `fetch` to
//! `core::store::Store` over the DO's synchronous SQL API. Every route runs inside one
//! `transactionSync`, rolled back when the route fails part-way (`StoreReply::rollback`), so a
//! route keeps all of its writes or none. The object uses no fetch, timers, alarms or sockets,
//! and is hibernation-eligible after each call.

use std::rc::Rc;

use la_commu_core::config::parse_log_level;
use la_commu_core::io::{HttpMethod, Logger, Sql, SqlError, SqlOutput, SqlValue, StoreHttpRequest};
use la_commu_core::store::Store as CoreStore;
use wasm_bindgen::JsValue;
use worker::{
    durable_object, Date, DurableObject, Env, Request, Response, ResponseBuilder, SqlStorage,
    SqlStorageValue, Storage,
};

use super::log::WorkerLog;
use super::txn::{transaction_sync, TxnError};

/// `core::io::Sql` over `state.storage().sql()`. Integers stay below 2^53 (snowflakes are TEXT);
/// a boolean read back becomes an integer.
pub struct DoSql(SqlStorage);

fn to_storage(value: &SqlValue) -> SqlStorageValue {
    match value {
        SqlValue::Null => SqlStorageValue::Null,
        SqlValue::Integer(v) => SqlStorageValue::Integer(*v),
        SqlValue::Real(v) => SqlStorageValue::Float(*v),
        SqlValue::Text(v) => SqlStorageValue::String(v.clone()),
        SqlValue::Blob(v) => SqlStorageValue::Blob(v.clone()),
    }
}

fn from_storage(value: SqlStorageValue) -> SqlValue {
    match value {
        SqlStorageValue::Null => SqlValue::Null,
        SqlStorageValue::Boolean(v) => SqlValue::Integer(i64::from(v)),
        SqlStorageValue::Integer(v) => SqlValue::Integer(v),
        SqlStorageValue::Float(v) => SqlValue::Real(v),
        SqlStorageValue::String(v) => SqlValue::Text(v),
        SqlStorageValue::Blob(v) => SqlValue::Blob(v),
    }
}

impl Sql for DoSql {
    fn exec(&self, sql: &str, params: &[SqlValue]) -> Result<SqlOutput, SqlError> {
        let bindings: Vec<SqlStorageValue> = params.iter().map(to_storage).collect();
        let cursor = self
            .0
            .exec(sql, bindings)
            .map_err(|e| SqlError(e.to_string()))?;
        // The cursor is consumed before `rows_written` is read: statements run as it advances.
        let mut rows = Vec::new();
        for row in cursor.raw() {
            let row = row.map_err(|e| SqlError(e.to_string()))?;
            rows.push(row.into_iter().map(from_storage).collect());
        }
        Ok(SqlOutput {
            rows,
            rows_written: u64::try_from(cursor.rows_written()).unwrap_or(u64::MAX),
        })
    }
}

/// The Store class (binding `STORE`, instance `"main"`).
#[durable_object(fetch)]
pub struct Store {
    /// Shared with each route's transaction callback, which must own what it uses.
    store: Result<Rc<CoreStore<DoSql>>, String>,
    storage: Storage,
    log: WorkerLog,
}

fn log_level(env: &Env) -> WorkerLog {
    let raw = js_sys::Reflect::get(env.as_ref(), &JsValue::from_str("LOG_LEVEL"))
        .ok()
        .and_then(|v| v.as_string());
    WorkerLog::new(parse_log_level(raw.as_deref()).0)
}

fn reply(status: u16, content_type: &str, body: Vec<u8>) -> worker::Result<Response> {
    Ok(ResponseBuilder::new()
        .with_status(status)
        .with_header("Content-Type", content_type)?
        .fixed(body))
}

impl DurableObject for Store {
    fn new(state: worker::durable::State, env: Env) -> Self {
        let log = log_level(&env);
        let storage = state.storage();
        let store = match CoreStore::open(DoSql(storage.sql())) {
            Ok((store, warnings)) => {
                for warning in &warnings {
                    log.warn(warning);
                }
                Ok(Rc::new(store))
            }
            Err(e) => {
                log.error(&format!("🛑 Store schema setup failed: {e}"));
                Err(e.0)
            }
        };
        Store {
            store,
            storage,
            log,
        }
    }

    async fn fetch(&self, mut req: Request) -> worker::Result<Response> {
        let store = match &self.store {
            Ok(store) => store,
            Err(e) => {
                return reply(
                    500,
                    "text/plain; charset=utf-8",
                    format!("store unavailable: {e}").into_bytes(),
                )
            }
        };
        let url = req.url()?;
        let (Some(route), Some(method)) = (
            url.path().strip_prefix("/v1/"),
            HttpMethod::parse(req.method().as_ref()),
        ) else {
            return reply(404, "text/plain; charset=utf-8", b"no such route".to_vec());
        };
        let route = route.to_string();
        let query: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let body = if matches!(method, HttpMethod::Get | HttpMethod::Head) {
            Vec::new()
        } else {
            req.bytes().await?
        };
        let now = i64::try_from(Date::now().as_millis()).unwrap_or(i64::MAX);
        let request = StoreHttpRequest {
            method,
            route,
            query,
            body,
        };
        let core = Rc::clone(store);
        let outcome = transaction_sync(&self.storage, move || {
            let answer = core.handle(&request, now);
            if answer.rollback {
                Err(answer)
            } else {
                Ok(answer)
            }
        });
        let route = url.path().strip_prefix("/v1/").unwrap_or_default();
        let answer = match outcome {
            Ok(answer) | Err(TxnError::Work(answer)) => answer,
            Err(TxnError::Js(e)) => {
                self.log
                    .error(&format!("🛑 Store transaction failed on {route}: {e}"));
                return reply(
                    500,
                    "text/plain; charset=utf-8",
                    format!("store transaction failed: {e}").into_bytes(),
                );
            }
        };
        if self.log.enabled(la_commu_core::io::Level::Debug) {
            self.log.debug(&format!(
                "🗃️ DO {route}: rows_written={}{}",
                answer.rows_written,
                if answer.rollback {
                    " (rolled back)"
                } else {
                    ""
                }
            ));
        }
        reply(answer.status, answer.content_type, answer.body)
    }
}
