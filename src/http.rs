//! The local HTTP service of `fastedge-run`: one app, served on localhost.
//!
//! A deliberately small counterpart of the edge's HTTP service. It has no app routing, no
//! statistics and no access log: every request goes to the one app given on the command line.
//! What it keeps is what an app developer can observe — the request headers the edge adds, the
//! response headers of the app config, and the edge's error statuses.

use crate::context::{Context, StatsStub};
use crate::executor::Executor;
use anyhow::{Error, Result};
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Request, Response, StatusCode};
use http_backend::Backend;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Body;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_tls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use runtime::service::Service;
use runtime::store::HasStats;
use runtime::util::stats::StatsVisitor;
use runtime::{BackendRequest, DEFAULT_EPOCH_TICK_INTERVAL, WasmEngine, WasmEngineBuilder};
use smol_str::ToSmolStr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::error::Elapsed;
use tracing::Instrument;
use wasmtime::component::HasSelf;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;
use wasmtime_wasi_nn::wit::WasiNnView;

pub type Connector = HttpsConnector<HttpConnector>;

pub(crate) const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");
const X_CDN_INTERNAL_STATUS: HeaderName = HeaderName::from_static("x-cdn-internal-status");

/// Per-request store state: the app's outbound HTTP client.
pub struct State {
    pub(crate) http_backend: Backend<Connector>,
}

impl BackendRequest for State {
    /// Outbound requests of the app leave as the app made them.
    fn backend_request(&mut self, head: http::request::Parts) -> Result<http::request::Parts> {
        Ok(head)
    }
}

impl HasStats for State {
    fn get_stats(&self) -> Arc<dyn StatsVisitor> {
        Arc::new(StatsStub)
    }
}

pub struct HttpService {
    context: Context,
    executor: Executor,
}

impl Service for HttpService {
    type State = State;
    /// The port to listen on, on localhost.
    type Config = u16;
    type Context = Context;

    /// Compiles the app, so an unusable binary fails the start and not the first request.
    fn new(engine: WasmEngine<State>, context: Context) -> Result<Self> {
        let executor = context.make_executor(&engine)?;
        spawn_epoch_ticker(context.engine.weak());
        Ok(Self { context, executor })
    }

    /// Serves until the returned future is dropped.
    async fn run(self, port: u16) -> Result<()> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
        tracing::info!("Listening on http://{}", listener.local_addr()?);
        let service = Arc::new(self);
        loop {
            let (stream, remote) = listener.accept().await?;
            tracing::debug!(?remote, "new http connection");
            let service = service.clone();
            tokio::spawn(async move {
                let handler = service_fn(move |request| {
                    let service = service.clone();
                    async move { service.handle(request).await }
                });
                let connection = http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(TokioIo::new(stream), handler);
                if let Err(error) = connection.await {
                    tracing::warn!(cause=?error, "Error serving connection");
                }
            });
        }
    }

    fn configure_engine(builder: &mut WasmEngineBuilder<State>) -> Result<()> {
        use reactor::gcore::fastedge as fe;

        let linker = builder.component_linker_ref();
        wasmtime_wasi::p2::add_to_linker_async(linker)?;
        // Allow re-importing of `wasi:clocks/wall-clock@0.2.0`
        linker.allow_shadowing(true);
        wasmtime_wasi_http::p2::add_to_linker_async(linker)?;
        wasmtime_wasi_nn::wit::add_to_linker(linker, |data: &mut runtime::Data<State>| {
            let wasi_nn = data
                .wasi_nn
                .get_or_insert_with(|| runtime::CachedGraphRegistry::ctx_for(&[]));
            WasiNnView::new(&mut data.table, wasi_nn)
        })?;

        fe::http_client::add_to_linker::<_, HasSelf<_>>(linker, |data| {
            &mut data.as_mut().http_backend
        })?;
        fe::dictionary::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.dictionary)?;
        fe::secret::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.secret_store)?;
        fe::key_value::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.key_value_store)?;
        fe::utils::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.utils)?;
        fe::cache_sync::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.cache)?;

        use reactor::gcore::db as gdb;
        gdb::sql_types::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.db)?;
        gdb::sql_sync::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.db)?;
        gdb::kv_types::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.db)?;
        gdb::kv_sync::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.db)?;
        gdb::sql::add_to_linker::<_, db::DbAsyncData>(linker, |data| db::DbAsync {
            db: &mut data.db,
            table: &mut data.table,
        })?;
        gdb::kv::add_to_linker::<_, db::DbAsyncData>(linker, |data| db::DbAsync {
            db: &mut data.db,
            table: &mut data.table,
        })?;
        Ok(())
    }
}

impl HttpService {
    pub(crate) async fn handle<B>(
        &self,
        mut request: Request<B>,
    ) -> Result<Response<HyperOutgoingBody>>
    where
        B: BodyExt + Send,
        <B as Body>::Data: Send,
    {
        // The headers the edge would add: `server_name`, geo, and the ones given with `--headers`.
        for (name, value) in &self.context.headers {
            match (name.parse::<HeaderName>(), value.parse::<HeaderValue>()) {
                (Ok(name), Ok(value)) => {
                    request.headers_mut().insert(name, value);
                }
                _ => tracing::warn!("could not parse request header {name}={value}"),
            }
        }

        // The client's traceparent, or a generated one, pinned onto the request so the app and
        // its outbound requests see the id of the `http` span.
        let traceparent = request
            .headers()
            .get(TRACEPARENT)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_smolstr())
            .unwrap_or_else(runtime::new_traceparent);
        if let Ok(value) = HeaderValue::from_str(&traceparent) {
            request.headers_mut().insert(TRACEPARENT, value);
        }

        // `request_trace` reads the traceparent back from this span, by its name.
        let span = tracing::error_span!("http", traceparent = %traceparent);
        async {
            tracing::debug!("Processing request URL: {}", request.uri());
            let mut response = match self.executor.clone().execute(request).await {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!(cause=?error, "execute");
                    error_response(&error)?
                }
            };
            for (name, value) in self.response_headers() {
                response.headers_mut().insert(name, value);
            }
            Ok(response)
        }
        .instrument(span)
        .await
    }

    /// The non-empty response headers of the app config (`--rsp-headers`).
    fn response_headers(&self) -> impl Iterator<Item = (HeaderName, HeaderValue)> + '_ {
        self.context
            .app
            .rsp_headers
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .filter_map(|(name, value)| match (name.parse(), value.parse()) {
                (Ok(name), Ok(value)) => Some((name, value)),
                _ => {
                    tracing::debug!("Unable to parse response header {name}={value}");
                    None
                }
            })
    }
}

/// Advances the engine's epoch every tick, for as long as the engine lives. The execution budget
/// of the app (`--max-duration`) is counted in these ticks: without them an app that never
/// yields to the host would run forever.
fn spawn_epoch_ticker(engine: wasmtime::EngineWeak) {
    let tick = Duration::from_millis(DEFAULT_EPOCH_TICK_INTERVAL);
    // A thread, not a task: it must keep ticking while the app holds the runtime's threads.
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(tick);
            let Some(engine) = engine.upgrade() else {
                break;
            };
            engine.increment_epoch();
        }
    });
}

/// HTTP status, `X-CDN-Internal-Status` and message the edge answers a failed execution with.
fn classify(error: &Error) -> (u16, u16, &'static str) {
    const OUT_OF_MEMORY: (u16, u16, &str) = (531, 3020, "fastedge: Out of memory");
    const TIMEOUT: &str = "fastedge: Execution timeout";
    const APP_FAILED: &str = "fastedge: App failed";

    let root_cause = error.root_cause();
    // `OutOfMemory` wraps the wasmtime error as its source, so it sits above the root cause.
    if error.chain().any(|e| e.is::<runtime::store::OutOfMemory>()) {
        OUT_OF_MEMORY
    } else if let Some(exit) = root_cause.downcast_ref::<wasmtime_wasi::I32Exit>() {
        if exit.0 == 0 {
            (200, 0, "")
        } else {
            (533, 3002, APP_FAILED)
        }
    } else if let Some(trap) = root_cause.downcast_ref::<wasmtime::Trap>() {
        match trap {
            wasmtime::Trap::Interrupt => (532, 3010, TIMEOUT),
            wasmtime::Trap::UnreachableCodeReached => OUT_OF_MEMORY,
            _ => (533, 3003, APP_FAILED),
        }
    } else if root_cause.is::<Elapsed>() {
        (532, 3011, TIMEOUT)
    } else if root_cause.to_string().ends_with("deadline has elapsed") {
        (532, 3012, TIMEOUT)
    } else {
        (530, 3001, "fastedge: Execute error")
    }
}

fn error_response(error: &Error) -> Result<Response<HyperOutgoingBody>> {
    let (status, internal_status, message) = classify(error);
    let builder = Response::builder().status(StatusCode::from_u16(status)?);
    if internal_status == 0 {
        // The app exited with code 0 without a response: an empty 200.
        let body = Empty::new().map_err(|never| match never {}).boxed_unsync();
        return Ok(builder.body(body)?);
    }
    let body = Full::new(Bytes::from(message))
        .map_err(|never| match never {})
        .boxed_unsync();
    Ok(builder
        .header(X_CDN_INTERNAL_STATUS, internal_status)
        .body(body)?)
}

/// Header value as a string, when the header is present and valid UTF-8.
pub(crate) fn header_str<'a>(headers: &'a http::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn classify_maps_traps_to_edge_statuses() {
        let timeout = Error::from(wasmtime::Trap::Interrupt).context("call");
        assert_eq!(
            classify(&timeout),
            (532, 3010, "fastedge: Execution timeout")
        );

        let oom = Error::from(wasmtime::Trap::UnreachableCodeReached);
        assert_eq!(classify(&oom), (531, 3020, "fastedge: Out of memory"));

        let other = Error::from(wasmtime::Trap::StackOverflow);
        assert_eq!(classify(&other), (533, 3003, "fastedge: App failed"));
    }

    #[test]
    fn classify_finds_out_of_memory_above_the_root_cause() {
        let error = Error::from(runtime::store::OutOfMemory(anyhow!("memory limit")));
        assert_eq!(classify(&error).0, 531);
    }

    #[test]
    fn classify_maps_exit_codes() {
        assert_eq!(classify(&Error::from(wasmtime_wasi::I32Exit(0))).0, 200);
        assert_eq!(
            classify(&Error::from(wasmtime_wasi::I32Exit(1))),
            (533, 3002, "fastedge: App failed")
        );
    }

    #[test]
    fn classify_defaults_to_execute_error() {
        assert_eq!(
            classify(&anyhow!("anything else")),
            (530, 3001, "fastedge: Execute error")
        );
        assert_eq!(classify(&anyhow!("deadline has elapsed")).1, 3012);
    }

    #[test]
    fn error_response_carries_the_internal_status() {
        let response = error_response(&anyhow!("boom")).unwrap();
        assert_eq!(response.status().as_u16(), 530);
        assert_eq!(response.headers()[X_CDN_INTERNAL_STATUS], "3001");

        let clean_exit = error_response(&Error::from(wasmtime_wasi::I32Exit(0))).unwrap();
        assert_eq!(clean_exit.status(), StatusCode::OK);
        assert!(!clean_exit.headers().contains_key(X_CDN_INTERNAL_STATUS));
    }
}
