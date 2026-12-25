//! Production browser WASM [`WebHost`] implementation (`WasmWebHost`) bridging
//! [`crate::web_engine::WebClientEngine`] onto `nsh_core` DOM/fetch/WebSocket/storage APIs.

#![cfg(target_arch = "wasm32")]

use crate::web_engine::{
    StorageWriteError, WebFuture, WebHost, WebHttpRequest, WebHttpResponse, WebRpcError,
};
use nsh_core::{
    platform::{HttpBody, HttpCache, HttpRequest},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    time::Duration,
};
use tokio::sync::mpsc::unbounded_channel;

const DEFAULT_ORIGIN: &str = "http://127.0.0.1:7421";

thread_local! {
    static ORIGIN: RefCell<Option<String>> = const { RefCell::new(None) };
    static ROOT_OWNER: Cell<Option<Owner>> = const { Cell::new(None) };
    static FOREGROUND: Cell<bool> = const { Cell::new(true) };
    static ONLINE: Cell<bool> = const { Cell::new(true) };
}

pub struct CancelOnDrop(pub Option<Spawned<()>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.cancel();
        }
    }
}

pub fn now_ms() -> u64 {
    nsh_core::time::unix_ms().max(0.0) as u64
}

pub fn online() -> bool {
    ONLINE.with(Cell::get)
}

pub fn replace_online(next: bool) -> bool {
    ONLINE.with(|o| o.replace(next))
}

pub fn foreground() -> bool {
    FOREGROUND.with(Cell::get)
}

pub fn set_foreground(next: bool) {
    FOREGROUND.with(|f| f.set(next));
}

pub fn cached_origin() -> Option<String> {
    ORIGIN.with(|o| o.borrow().clone())
}

/// Captures the persistent root reactive `Owner` (called on `CanbanWeb` mount) so
/// background WS timers, outbox flushes, and persistence writes are never cancelled
/// when a child screen or sheet unmounts.
pub fn install_root_owner() {
    let owner = Owner::current();
    ROOT_OWNER.with(|slot| {
        if slot.get().is_none() {
            slot.set(Some(owner));
        }
    });
}

pub fn run_in_root_owner<R>(f: impl FnOnce() -> R) -> R {
    let owner = ROOT_OWNER.with(Cell::get);
    if let Some(owner) = owner {
        owner.run(f)
    } else {
        f()
    }
}

pub fn spawn_root(fut: impl std::future::Future<Output = ()> + 'static) -> Spawned<()> {
    run_in_root_owner(move || spawn(fut))
}

pub fn set_timeout_root(dur: Duration, f: impl FnOnce() + 'static) -> Spawned<()> {
    run_in_root_owner(move || set_timeout(dur, f))
}

pub async fn resolve_origin() -> String {
    if let Some(cached) = cached_origin() {
        return cached;
    }
    let resolved = match app_url().await {
        Some(href) => url::Url::parse(&href)
            .ok()
            .map(|u| u.origin().ascii_serialization())
            .filter(|o| !o.is_empty() && o != "null")
            .unwrap_or_else(|| DEFAULT_ORIGIN.to_owned()),
        None => DEFAULT_ORIGIN.to_owned(),
    };
    ORIGIN.with(|o| *o.borrow_mut() = Some(resolved.clone()));
    resolved
}

pub fn parse_storage_write_error(val: &Value) -> std::result::Result<(), StorageWriteError> {
    if val.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    if val.get("quota_exceeded").and_then(Value::as_bool) == Some(true)
        || val
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| e.to_ascii_lowercase().contains("quota"))
    {
        return Err(StorageWriteError::QuotaExceeded);
    }
    let msg = val
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("storage write failed")
        .to_owned();
    Err(StorageWriteError::Unavailable(msg))
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WasmWebHost;

impl WebHost for WasmWebHost {
    fn http_fetch(
        &self,
        req: WebHttpRequest,
    ) -> WebFuture<std::result::Result<WebHttpResponse, WebRpcError>> {
        Box::pin(async move {
            if !online() {
                return Err(WebRpcError::Offline("Network offline".to_owned()));
            }
            let origin = resolve_origin().await;
            let url = format!("{origin}{}", req.path);
            let mut http_req = HttpRequest::new(&req.method, url);
            http_req.cache = HttpCache::NoStore;
            http_req
                .headers
                .push(("Accept".into(), "application/json".into()));
            if let Some(payload) = req.body {
                let bytes = serde_json::to_vec(&payload)
                    .map_err(|err| WebRpcError::RpcDomain(format!("encode request body: {err}")))?;
                http_req
                    .headers
                    .push(("Content-Type".into(), "application/json".into()));
                http_req.body = HttpBody::Bytes(bytes);
            }

            let timeout_ms = req.timeout_ms.max(1_000);
            let (tx, mut rx) =
                unbounded_channel::<std::result::Result<WebHttpResponse, WebRpcError>>();
            let tx_timeout = tx.clone();
            let timeout_handle = set_timeout_root(Duration::from_millis(timeout_ms), move || {
                let _ = tx_timeout.send(Err(WebRpcError::NetworkTimeout(format!(
                    "Request timed out after {timeout_ms}ms"
                ))));
            });

            let fetch_task = spawn_root(async move {
                let res = match fetch(http_req).await {
                    Ok(resp) => {
                        let status = resp.status();
                        let parsed: Value = if resp.body.is_empty() {
                            Value::Null
                        } else {
                            serde_json::from_slice(&resp.body).unwrap_or_else(|_| {
                                json!({
                                    "error": {
                                        "message": String::from_utf8_lossy(&resp.body).trim().to_owned()
                                    }
                                })
                            })
                        };
                        Ok(WebHttpResponse {
                            status,
                            body: parsed,
                        })
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if !online() {
                            Err(WebRpcError::Offline(msg))
                        } else {
                            Err(WebRpcError::NetworkTimeout(format!(
                                "Network request failed: {msg}"
                            )))
                        }
                    }
                };
                let _ = tx.send(res);
            });

            // RAII cancel guards ensure both timeout timer and in-flight fetch task are
            // genuinely cancelled via `Spawned::cancel()` whether we finish or get cancelled.
            let _cancel_timeout = CancelOnDrop(Some(timeout_handle));
            let _cancel_fetch = CancelOnDrop(Some(fetch_task));

            rx.recv().await.unwrap_or_else(|| {
                Err(WebRpcError::NetworkTimeout(
                    "Network request cancelled".to_owned(),
                ))
            })
        })
    }

    fn ws_connect(&self, socket_gen: u64, path: &str) {
        host_post(
            "canban:ws:connect",
            json!({ "path": path, "gen": socket_gen }),
        );
    }

    fn ws_send(&self, socket_gen: u64, payload: Value) -> bool {
        host_post(
            "canban:ws:send",
            json!({ "gen": socket_gen, "payload": payload }),
        );
        true
    }

    fn ws_close(&self, socket_gen: u64) {
        host_post("canban:ws:close", json!({ "gen": socket_gen }));
    }

    fn storage_get(&self, key: &str) -> WebFuture<Option<String>> {
        let key = key.to_owned();
        Box::pin(async move {
            host_call("canban:storage:get", json!({ "key": key }))
                .await
                .ok()
                .and_then(|v| v.get("value").and_then(Value::as_str).map(str::to_owned))
        })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Option<String>,
    ) -> WebFuture<std::result::Result<(), StorageWriteError>> {
        let key = key.to_owned();
        Box::pin(async move {
            let val_json = match value {
                Some(s) => Value::String(s),
                None => Value::Null,
            };
            match host_call(
                "canban:storage:set",
                json!({ "key": key, "value": val_json }),
            )
            .await
            {
                Ok(val) => parse_storage_write_error(&val),
                Err(err) => Err(StorageWriteError::Unavailable(err.to_string())),
            }
        })
    }

    fn now_ms(&self) -> u64 {
        now_ms()
    }

    fn is_online(&self) -> bool {
        online()
    }

    fn is_foreground(&self) -> bool {
        foreground()
    }

    fn on_theme_sync(&self, payload: Value) {
        host_post("canban:theme:sync", payload);
    }
}
