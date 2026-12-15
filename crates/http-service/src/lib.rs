use std::fmt::Display;
use std::marker::PhantomData;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use wasmtime::component::HasSelf;
use wasmtime_wasi_nn::wit::WasiNnView;

pub use crate::executor::ExecutorFactory;
use crate::executor::HttpExecutor;
use anyhow::{Context, Error, Result, bail};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use http_backend::SERVER_NAME_HEADER;
use http_body_util::{BodyExt, Empty, Full};
use hyper::{body::Body, server::conn::http1, service::service_fn};
use hyper_util::{client::legacy::connect::Connect, rt::TokioIo};
use runtime::util::metrics;
use runtime::util::stats::StatsVisitor;
use runtime::{
    App, AppResult, ContextT, Router, WasmEngine, WasmEngineBuilder,
    access_log::{AccessLog, RequestKind},
    app::Status,
    service::Service,
};
use smol_str::{SmolStr, ToSmolStr};
use state::HttpState;
use tokio::{net::TcpListener, time::error::Elapsed};
use tracing::Instrument;
pub use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

pub mod executor;
pub mod state;

pub(crate) static TRACEPARENT: &str = "traceparent";
pub(crate) static X_CDN_INTERNAL_STATUS: &str = "x-cdn-internal-status";

#[cfg(target_family = "unix")]
type OwnedFd = std::os::fd::OwnedFd;
#[cfg(not(target_family = "unix"))]
type OwnedFd = std::os::raw::c_int;

const HTTP_LABEL: &[&str; 1] = &["http"];

const FASTEDGE_INTERNAL_ERROR: u16 = 530;
const FASTEDGE_OUT_OF_MEMORY: u16 = 531;
const FASTEDGE_EXECUTION_TIMEOUT: u16 = 532;
const FASTEDGE_EXECUTION_PANIC: u16 = 533;

/// Internal status codes returned in `X-CDN-Internal-Status` response header (range 3000–3999).
pub(crate) const INTERNAL_STATUS_CONTEXT_ERROR: u16 = 3000;
pub(crate) const INTERNAL_STATUS_EXECUTE_ERROR: u16 = 3001;
pub(crate) const INTERNAL_STATUS_APP_EXIT_ERROR: u16 = 3002;
pub(crate) const INTERNAL_STATUS_WASM_TRAP_OTHER: u16 = 3003;
pub(crate) const INTERNAL_STATUS_TIMEOUT_INTERRUPT: u16 = 3010;
pub(crate) const INTERNAL_STATUS_TIMEOUT_ELAPSED: u16 = 3011;
pub(crate) const INTERNAL_STATUS_TIMEOUT_DEADLINE: u16 = 3012;
pub(crate) const INTERNAL_STATUS_OUT_OF_MEMORY: u16 = 3020;

#[derive(Default)]
pub struct HttpConfig {
    pub all_interfaces: bool,
    pub port: u16,
    #[cfg(target_family = "unix")]
    pub cancel: std::sync::Weak<shellflip::ShutdownHandle>,
    pub listen_fd: Option<OwnedFd>,
    pub backoff: u64,
    /// Runtime to execute requests (app lookup and guest execution) on. The
    /// connection itself (accept, hyper parsing, socket I/O) stays on the
    /// runtime `run` is polled on. `None` executes requests in place.
    pub cpu_handle: Option<tokio::runtime::Handle>,
}

/// Aborts the spawned request task when the hyper service future is dropped
/// (client disconnect, shutdown), so moving execution to `cpu_handle` keeps the
/// in-place behaviour of cancelling the request with its connection.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct HttpService<T: ContextT, S: StatsVisitor> {
    engine: WasmEngine<HttpState<T::BackendConnector>>,
    context: T,
    _stats: PhantomData<S>,
}

pub trait ContextHeaders {
    fn append_headers(&self) -> impl Iterator<Item = (SmolStr, SmolStr)>;
}

impl<T, S> Service for HttpService<T, S>
where
    T: ContextT
        + Router
        + ContextHeaders
        + ExecutorFactory<HttpState<T::BackendConnector>>
        + Clone
        + Sync
        + Send
        + 'static,
    T::BackendConnector: Connect + Clone + Send + Sync + 'static,
    T::Executor: HttpExecutor + Send + Sync,
    S: StatsVisitor + Send + Sync + 'static,
{
    type State = HttpState<T::BackendConnector>;
    type Config = HttpConfig;
    type Context = T;

    fn new(engine: WasmEngine<Self::State>, context: Self::Context) -> Result<Self> {
        Ok(Self {
            engine,
            context,
            _stats: Default::default(),
        })
    }

    /// Run hyper http service
    async fn run(self, config: Self::Config) -> Result<()> {
        #[allow(unused_variables)]
        let listener = if let Some(fd) = config.listen_fd {
            #[cfg(target_family = "unix")]
            {
                let listener = std::net::TcpListener::from(fd);
                listener.set_nonblocking(true)?;
                TcpListener::from_std(listener)?
            }

            #[cfg(not(target_family = "unix"))]
            panic!("listen_fd is not supported on this platform")
        } else {
            let interface: [u8; 4] = if config.all_interfaces {
                [0, 0, 0, 0]
            } else {
                [127, 0, 0, 1]
            };
            let listen_addr = SocketAddr::from((interface, config.port));
            TcpListener::bind(listen_addr).await?
        };

        let listen_addr = listener.local_addr()?;
        tracing::info!("Listening on http://{}", listen_addr);
        let mut backoff = 1;
        let self_ = Arc::new(self);
        let cpu_handle = config.cpu_handle;
        let graceful = hyper_util::server::graceful::GracefulShutdown::new();
        #[cfg(target_family = "unix")]
        let mut signal = config
            .cancel
            .upgrade()
            .map(|s| shellflip::ShutdownSignal::from(s.as_ref()))
            .unwrap_or_default();

        #[cfg(not(target_family = "unix"))]
        let signal = signal::Signal {};

        loop {
            tokio::select! {
                conn = listener.accept() => {
                    match conn {
                        Ok((stream, _)) => {
                            tracing::debug!(remote=?stream.peer_addr(), "new http connection");
                            let connection = self_.clone();
                            let cpu_handle = cpu_handle.clone();
                            let io = TokioIo::new(stream);

                            let service = service_fn(move |req| {
                                let self_ = connection.clone();
                                let cpu_handle = cpu_handle.clone();
                                async move {
                                    let Some(cpu_handle) = cpu_handle else {
                                        return self_.handle_request(req).await;
                                    };
                                    let mut task = AbortOnDrop(cpu_handle.spawn(async move {
                                        self_.handle_request(req).await
                                    }));
                                    match (&mut task.0).await {
                                        Ok(result) => result,
                                        Err(error) if error.is_panic() => {
                                            std::panic::resume_unwind(error.into_panic())
                                        }
                                        Err(error) => Err(Error::new(error).context("request task")),
                                    }
                                }
                            });

                            let connection = http1::Builder::new().keep_alive(true).serve_connection(io, service);
                            let connection = graceful.watch(connection);
                            tokio::spawn(async move {
                                if let Err(error) = connection.await {
                                    tracing::warn!(cause=?error, "Error serving connection");
                                }
                            });
                        }
                        Err(error) => {
                            tracing::warn!(cause=?error, "http accept error");
                            tokio::time::sleep(Duration::from_millis(backoff * 100)).await;
                            if backoff > config.backoff {
                                backoff = 1;
                            } else {
                                backoff *= 2;
                            }
                        }
                    }
                },
                _ = signal.on_shutdown() => {
                    tracing::info!("Shutting down http service");
                    break;
                }
            }
        }

        graceful.shutdown().await;
        Ok(())
    }

    fn configure_engine(builder: &mut WasmEngineBuilder<Self::State>) -> Result<()> {
        let linker = builder.component_linker_ref();
        Self::add_wasi_imports(linker)?;
        Self::add_fastedge_imports(linker)?;
        Ok(())
    }
}

impl<T, S> HttpService<T, S>
where
    T: ContextT
        + Router
        + ContextHeaders
        + ExecutorFactory<HttpState<T::BackendConnector>>
        + Clone
        + Sync
        + Send
        + 'static,
    T::BackendConnector: Connect + Clone + Send + Sync + 'static,
    T::Executor: HttpExecutor + Send + Sync,
    S: StatsVisitor + Send + Sync + 'static,
{
    /// Wires up the standard WASI / WASI-HTTP / WASI-NN host imports.
    ///
    /// These come from upstream wasmtime crates and should normally not be
    /// changed without bumping wasmtime versions in lockstep.
    fn add_wasi_imports(
        linker: &mut wasmtime::component::Linker<runtime::Data<HttpState<T::BackendConnector>>>,
    ) -> Result<()> {
        // Allow re-importing of `wasi:clocks/wall-clock@0.2.0`
        wasmtime_wasi::p2::add_to_linker_async(linker)?;
        linker.allow_shadowing(true);
        wasmtime_wasi_http::p2::add_to_linker_async(linker)?;
        wasmtime_wasi_nn::wit::add_to_linker(linker, |data: &mut runtime::Data<_>| {
            // Executors preload (`StoreBuilder::preload_wasi_nn`), so this is set;
            // a store built without it (tests) gets an empty context on first use.
            let wasi_nn = data
                .wasi_nn
                .get_or_insert_with(|| runtime::CachedGraphRegistry::ctx_for(&[]));
            WasiNnView::new(&mut data.table, wasi_nn)
        })?;
        Ok(())
    }

    /// Wires up FastEdge-specific host imports defined in the `reactor` WIT world.
    fn add_fastedge_imports(
        linker: &mut wasmtime::component::Linker<runtime::Data<HttpState<T::BackendConnector>>>,
    ) -> Result<()> {
        use reactor::gcore::fastedge as fe;

        fe::http_client::add_to_linker::<_, HasSelf<_>>(linker, |data| {
            &mut data.as_mut().http_backend
        })?;
        fe::dictionary::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.dictionary)?;
        fe::secret::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.secret_store)?;
        fe::key_value::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.key_value_store)?;
        fe::utils::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.utils)?;
        fe::cache_sync::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.cache)?;
        reactor::gcore::db::sql_types::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.db)?;
        reactor::gcore::db::sql_sync::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.db)?;
        reactor::gcore::db::kv_types::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.db)?;
        reactor::gcore::db::kv_sync::add_to_linker::<_, HasSelf<_>>(linker, |data| &mut data.db)?;
        reactor::gcore::db::sql::add_to_linker::<_, db::DbAsyncData>(linker, |data| db::DbAsync {
            db: &mut data.db,
            table: &mut data.table,
        })?;
        reactor::gcore::db::kv::add_to_linker::<_, db::DbAsyncData>(linker, |data| db::DbAsync {
            db: &mut data.db,
            table: &mut data.table,
        })?;

        Ok(())
    }
}

impl<T, S> HttpService<T, S>
where
    T: ContextT
        + Router
        + ContextHeaders
        + ExecutorFactory<HttpState<T::BackendConnector>>
        + Sync
        + Send
        + 'static
        + Clone,
    T::BackendConnector: Clone + Send + Sync + 'static,
    T::Executor: HttpExecutor + Send + Sync,
    S: StatsVisitor + Send + 'static,
{
    /// handle HTTP request, emitting exactly one system request-log record for
    /// every processing outcome (success, failure, or early rejection).
    async fn handle_request<B>(
        &self,
        request: hyper::Request<B>,
    ) -> Result<hyper::Response<HyperOutgoingBody>>
    where
        B: BodyExt + Send,
        <B as Body>::Data: Send,
    {
        let traceparent = remote_traceparent(&request);
        let mut log = AccessLog::new(traceparent.to_string(), RequestKind::Http);
        log.method = Some(request.method().as_str().to_string());
        log.uri = Some(request.uri().to_string());

        let result = self
            .handle_request_inner(request, &traceparent, &mut log)
            .await;

        match &result {
            Ok(response) => {
                log.status_code = response.status().as_u16();
                log.internal_status_code = response
                    .headers()
                    .get(X_CDN_INTERNAL_STATUS)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
            }
            Err(_) => {
                log.status_code = FASTEDGE_INTERNAL_ERROR;
                log.internal_status_code = INTERNAL_STATUS_EXECUTE_ERROR;
            }
        }
        self.context.access_log_sender().log(log);
        result
    }

    async fn handle_request_inner<B>(
        &self,
        mut request: hyper::Request<B>,
        traceparent: &SmolStr,
        log: &mut AccessLog,
    ) -> Result<hyper::Response<HyperOutgoingBody>>
    where
        B: BodyExt + Send,
        <B as Body>::Data: Send,
    {
        request
            .headers_mut()
            .extend(app_req_headers(self.context.append_headers()));

        // Pin the resolved traceparent onto the request (it may have been
        // generated when the client sent none) so the executor/backend logs
        // outbound requests under the same id the access log uses.
        if let Ok(value) = HeaderValue::from_str(traceparent) {
            request
                .headers_mut()
                .insert(HeaderName::from_static(TRACEPARENT), value);
        }

        // get application name from request URL
        let app_name = match app_name_from_request(&request) {
            Err(error) => {
                metrics::metrics(AppResult::UNKNOWN, HTTP_LABEL, None, None);
                tracing::info!(cause=?error, traceparent = %traceparent, "App name not provided");
                return not_found();
            }
            Ok(app_name) => app_name,
        };

        let span = tracing::error_span!("http", app = %app_name, traceparent = %traceparent);

        // Instrument the whole request body with the span. Using `span.enter()`
        // here would be unsound: the returned guard is thread-local and does not
        // re-enter the span after `.await` points, so synchronous log events in
        // this body (e.g. the `execute` warning) could lose the span context when
        // the task resumes on a different worker thread. Wrapping the body in an
        // instrumented future re-enters the span on every poll.
        async move {
            // lookup for application config and binary_id
            tracing::debug!("Processing request URL: {}", request.uri());
            let lookup = match app_name {
                AppName::Id(id) => self.context.lookup_by_id(id).await,
                AppName::Name(name) => self
                    .context
                    .lookup_by_name(&name)
                    .await
                    .map(|cfg| (name, cfg)),
            };

            let (app_name, cfg) = match lookup {
                None => {
                    metrics::metrics(AppResult::UNKNOWN, HTTP_LABEL, None, None);
                    tracing::info!("Request for unknown application on URL: {}", request.uri());
                    return not_found();
                }
                Some((app_name, cfg))
                    if cfg.status == Status::Draft || cfg.status == Status::Disabled =>
                {
                    metrics::metrics(AppResult::DISABLED, HTTP_LABEL, None, None);
                    tracing::info!(
                        "Request for disabled application '{}' on URL: {}",
                        app_name,
                        request.uri()
                    );
                    return not_found();
                }
                Some((app_name, cfg)) if cfg.status == Status::RateLimited => {
                    metrics::metrics(AppResult::RATE_LIMITED, HTTP_LABEL, None, None);
                    tracing::info!(
                        "Request for rate limited application '{}' on URL: {}",
                        app_name,
                        request.uri()
                    );
                    return too_many_requests();
                }
                Some((app_name, cfg)) if cfg.status == Status::Suspended => {
                    metrics::metrics(AppResult::SUSPENDED, HTTP_LABEL, None, None);
                    tracing::info!(
                        "Request for suspended application '{}' on URL: {}",
                        app_name,
                        request.uri()
                    );
                    return not_acceptable();
                }

                Some((app_name, cfg)) => (app_name, cfg),
            };

            log.app_id = Some(cfg.app_id);
            log.client_id = Some(cfg.client_id);
            log.app_name = Some(app_name.to_string());

            // get cached execute context for this application
            let executor = match self
                .context
                .get_executor(app_name.clone(), &cfg, &self.engine)
                .await
            {
                Ok(executor) => executor,
                Err(error) => {
                    metrics::metrics(AppResult::UNKNOWN, HTTP_LABEL, None, None);
                    tracing::warn!(cause=?error, app=%app_name,
                        "failure on getting context"
                    );
                    return internal_fastedge_error("context error", INTERNAL_STATUS_CONTEXT_ERROR);
                }
            };

            let caller_ip = request
                .headers()
                .get(executor::X_REAL_IP)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<std::net::Ipv4Addr>().ok())
                .unwrap_or(std::net::Ipv4Addr::UNSPECIFIED);
            let stats = self
                .context
                .new_stats_row(traceparent, &app_name, caller_ip, &cfg);
            if is_stats_excluded_user_agent(
                self.context.stats_excluded_user_agent(),
                request.headers(),
            ) {
                tracing::debug!("stats excluded by user agent");
                stats.discard();
            }

            let response = match executor.execute(request, stats.clone()).await {
                Ok(mut response) => {
                    metrics::metrics(
                        AppResult::SUCCESS,
                        &["http"],
                        Some(stats.get_time_elapsed()),
                        Some(stats.get_memory_used()),
                    );

                    response.headers_mut().extend(app_res_headers(cfg));
                    response
                }
                Err(error) => {
                    tracing::warn!(cause=?error, "execute");
                    let (status_code, fail_reason, msg, internal_code) = map_err(error);
                    stats.status_code(status_code);
                    stats.fail_reason(fail_reason as i32);
                    tracing::debug!(?fail_reason, ?traceparent, "stats");

                    metrics::metrics(
                        fail_reason,
                        HTTP_LABEL,
                        Some(stats.get_time_elapsed()),
                        None,
                    );

                    let builder = hyper::Response::builder()
                        .status(status_code)
                        .header(X_CDN_INTERNAL_STATUS, internal_code);
                    let res_headers = app_res_headers(cfg);
                    let builder = res_headers
                        .iter()
                        .fold(builder, |builder, (k, v)| builder.header(k, v));

                    builder.body(msg)?
                }
            };
            log.duration = Some(Duration::from_micros(stats.get_time_elapsed()));
            Ok(response)
        }
        .instrument(span)
        .await
    }
}

/// `true` when `excluded` is set and the request's first `User-Agent` header
/// equals it byte for byte. Used to keep synthetic probes out of the stats store.
fn is_stats_excluded_user_agent(excluded: Option<&str>, headers: &HeaderMap) -> bool {
    match excluded {
        Some(ua) => headers
            .get(http::header::USER_AGENT)
            .is_some_and(|v| v.as_bytes() == ua.as_bytes()),
        None => false,
    }
}

/// Classify an execution error into an [`AppResult`] fail reason.
///
/// Kept consistent with the fail-reason mapping in [`map_err`]. Used to record
/// failures that surface *after* the response headers were already sent (e.g. an
/// epoch-interrupt timeout during body streaming). Without this, such a request
/// is accounted in stats as a successful `200`, because `execute` returns `Ok`
/// as soon as the guest sets the response, before the trap occurs.
pub(crate) fn fail_reason_of(error: &Error) -> AppResult {
    let root_cause = error.root_cause();
    if error.chain().any(|e| e.is::<runtime::store::OutOfMemory>()) {
        AppResult::OOM
    } else if let Some(exit) = root_cause.downcast_ref::<wasmtime_wasi::I32Exit>() {
        if exit.0 == 0 {
            AppResult::SUCCESS
        } else {
            AppResult::OTHER
        }
    } else if let Some(trap) = root_cause.downcast_ref::<wasmtime::Trap>() {
        match trap {
            wasmtime::Trap::Interrupt => AppResult::TIMEOUT,
            wasmtime::Trap::UnreachableCodeReached => AppResult::OOM,
            _ => AppResult::OTHER,
        }
    } else if root_cause.downcast_ref::<Elapsed>().is_some()
        || root_cause.to_string().ends_with("deadline has elapsed")
    {
        AppResult::TIMEOUT
    } else {
        AppResult::OTHER
    }
}

fn map_err(error: Error) -> (u16, AppResult, HyperOutgoingBody, u16) {
    let root_cause = error.root_cause();
    // `OutOfMemory` wraps the underlying wasmtime error as its source, so it
    // sits above `root_cause`; scan the whole chain for it.
    let is_oom = error.chain().any(|e| e.is::<runtime::store::OutOfMemory>());
    let (status_code, fail_reason, msg, internal_code) = if is_oom {
        (
            FASTEDGE_OUT_OF_MEMORY,
            AppResult::OOM,
            Full::new(Bytes::from("fastedge: Out of memory"))
                .map_err(|never| match never {})
                .boxed_unsync(),
            INTERNAL_STATUS_OUT_OF_MEMORY,
        )
    } else if let Some(exit) = root_cause.downcast_ref::<wasmtime_wasi::I32Exit>() {
        if exit.0 == 0 {
            (
                StatusCode::OK.as_u16(),
                AppResult::SUCCESS,
                Empty::new().map_err(|never| match never {}).boxed_unsync(),
                0,
            )
        } else {
            (
                FASTEDGE_EXECUTION_PANIC,
                AppResult::OTHER,
                Full::new(Bytes::from("fastedge: App failed"))
                    .map_err(|never| match never {})
                    .boxed_unsync(),
                INTERNAL_STATUS_APP_EXIT_ERROR,
            )
        }
    } else if let Some(trap) = root_cause.downcast_ref::<wasmtime::Trap>() {
        match trap {
            wasmtime::Trap::Interrupt => (
                FASTEDGE_EXECUTION_TIMEOUT,
                AppResult::TIMEOUT,
                Full::new(Bytes::from("fastedge: Execution timeout"))
                    .map_err(|never| match never {})
                    .boxed_unsync(),
                INTERNAL_STATUS_TIMEOUT_INTERRUPT,
            ),
            wasmtime::Trap::UnreachableCodeReached => (
                FASTEDGE_OUT_OF_MEMORY,
                AppResult::OOM,
                Full::new(Bytes::from("fastedge: Out of memory"))
                    .map_err(|never| match never {})
                    .boxed_unsync(),
                INTERNAL_STATUS_OUT_OF_MEMORY,
            ),
            _ => (
                FASTEDGE_EXECUTION_PANIC,
                AppResult::OTHER,
                Full::new(Bytes::from("fastedge: App failed"))
                    .map_err(|never| match never {})
                    .boxed_unsync(),
                INTERNAL_STATUS_WASM_TRAP_OTHER,
            ),
        }
    } else if let Some(_elapsed) = root_cause.downcast_ref::<Elapsed>() {
        (
            FASTEDGE_EXECUTION_TIMEOUT,
            AppResult::TIMEOUT,
            Full::new(Bytes::from("fastedge: Execution timeout"))
                .map_err(|never| match never {})
                .boxed_unsync(),
            INTERNAL_STATUS_TIMEOUT_ELAPSED,
        )
    } else if root_cause.to_string().ends_with("deadline has elapsed") {
        (
            FASTEDGE_EXECUTION_TIMEOUT,
            AppResult::TIMEOUT,
            Full::new(Bytes::from("fastedge: Execution timeout"))
                .map_err(|never| match never {})
                .boxed_unsync(),
            INTERNAL_STATUS_TIMEOUT_DEADLINE,
        )
    } else {
        (
            FASTEDGE_INTERNAL_ERROR,
            AppResult::OTHER,
            Full::new(Bytes::from("fastedge: Execute error"))
                .map_err(|never| match never {})
                .boxed_unsync(),
            INTERNAL_STATUS_EXECUTE_ERROR,
        )
    };
    (status_code, fail_reason, msg, internal_code)
}

fn remote_traceparent<B>(req: &hyper::Request<B>) -> SmolStr {
    req.headers()
        .get(TRACEPARENT)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_smolstr())
        .unwrap_or_else(runtime::new_traceparent)
}

/// Creates an HTTP 530 response with an `X-CDN-Internal-Status` header.
fn internal_fastedge_error(
    msg: &'static str,
    internal_code: u16,
) -> Result<hyper::Response<HyperOutgoingBody>> {
    Ok(hyper::Response::builder()
        .status(FASTEDGE_INTERNAL_ERROR)
        .header(X_CDN_INTERNAL_STATUS, internal_code)
        .body(
            Full::new(Bytes::from(format!("fastedge: {}", msg)))
                .map_err(|never| match never {})
                .boxed_unsync(),
        )?)
}

/// Creates an HTTP 404 response.
fn not_found() -> Result<hyper::Response<HyperOutgoingBody>> {
    Ok(hyper::Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(
            Full::new(Bytes::from("fastedge: Unknown app"))
                .map_err(|never| match never {})
                .boxed_unsync(),
        )?)
}

/// Creates an HTTP 429 response.
fn too_many_requests() -> Result<hyper::Response<HyperOutgoingBody>> {
    Ok(hyper::Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .body(Empty::new().map_err(|never| match never {}).boxed_unsync())?)
}

/// Creates an HTTP 406 response.
fn not_acceptable() -> Result<hyper::Response<HyperOutgoingBody>> {
    Ok(hyper::Response::builder()
        .status(StatusCode::NOT_ACCEPTABLE)
        .body(Empty::new().map_err(|never| match never {}).boxed_unsync())?)
}

#[derive(Debug, Clone)]
pub(crate) enum AppName {
    Name(SmolStr),
    Id(u64),
}

impl<T> From<T> for AppName
where
    SmolStr: From<T>,
{
    fn from(s: T) -> Self {
        AppName::Name(SmolStr::from(s))
    }
}

impl Display for AppName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppName::Name(name) => write!(f, "{}", name),
            AppName::Id(id) => write!(f, "{}", id),
        }
    }
}

const FASTEDGE_APP_ID_HEADER: &str = "fastedge_app_id";

/// Extracts the application identifier from an incoming HTTP request.
///
/// Resolution order (first match wins):
/// 1. `fastedge_app_id` header — parsed as a `u64` → [`AppName::Id`]
/// 2. `server_name` header — the leftmost label of the hostname is used as the app name
///    (e.g. `app.example.com` → `"app"`), unless it is `"www"`.
/// 3. URL path — the first path segment is used as the app name
///    (e.g. `/my-app/route` → `"my_app"`; hyphens are normalised to underscores).
///
/// Returns an error if none of the above yields a non-empty identifier.
fn app_name_from_request(req: &hyper::Request<impl Body>) -> Result<AppName> {
    if let Some(app_id) = req.headers().get(FASTEDGE_APP_ID_HEADER) {
        let id = app_id.to_str().context("app_id header is not a string")?;
        return Ok(AppName::Id(
            id.parse::<u64>().context("app_id header is not a number")?,
        ));
    }

    match req.headers().get(SERVER_NAME_HEADER) {
        None => {}
        Some(h) => {
            let full_hostname = h.to_str().unwrap();
            match full_hostname.find('.') {
                None => {}
                Some(i) => {
                    let (prefix, _) = full_hostname.split_at(i);
                    if prefix != "www" {
                        return Ok(AppName::from(prefix));
                    }
                }
            }
        }
    }

    let path = req.uri().path().strip_prefix('/').unwrap();
    if path.is_empty() {
        bail!("app name not found in URL".to_string());
    }

    match path.find('/') {
        None => Ok(AppName::from(path)),
        Some(i) => {
            let (prefix, _) = path.split_at(i);
            if prefix.contains('-') {
                Ok(AppName::from(prefix.replace('-', "_")))
            } else {
                Ok(AppName::from(prefix))
            }
        }
    }
}

fn app_res_headers(app_cfg: App) -> HeaderMap {
    let mut headers = HeaderMap::new();
    /* if specified, add/remove/overwrite response headers */
    for (name, val) in app_cfg.rsp_headers {
        if !val.is_empty() {
            let Ok(key) = name.parse::<HeaderName>() else {
                tracing::debug!("Unable to parse header name: {}", name);
                continue;
            };
            let Ok(value) = val.parse::<HeaderValue>() else {
                tracing::debug!("Unable to parse header value: {}", val);
                continue;
            };
            headers.insert(key, value);
        }
    }
    headers
}

fn app_req_headers(geo: impl Iterator<Item = (SmolStr, SmolStr)>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (key, value) in geo {
        tracing::trace!("append new request header {}={}", key, value);
        match key.parse::<HeaderName>() {
            Ok(name) => match value.parse::<HeaderValue>() {
                Ok(value) => {
                    headers.insert(name, value);
                }
                Err(error) => tracing::warn!(cause=?error, "could not parse http value: {}", value),
            },
            Err(error) => tracing::warn!(cause=?error, "could not parse http header: {}", key),
        }
    }
    headers
}

#[cfg(not(target_family = "unix"))]
pub(crate) mod signal {
    pub(crate) struct Signal;

    impl Signal {
        pub(crate) async fn on_shutdown(&self) {
            tokio::signal::ctrl_c().await.expect("ctrl-c");
        }
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use crate::AppName;
    use crate::app_name_from_request;
    use bytes::Bytes;
    use claims::{assert_err, assert_ok};
    use http_backend::SERVER_NAME_HEADER;
    use http_body_util::{BodyExt, Empty};

    fn empty_body_request() -> http::request::Builder {
        http::Request::builder().method("GET")
    }

    // ── Stats exclusion by User-Agent ─────────────────────────────────────

    #[test_case(Some("scanner/1.0"), Some("scanner/1.0"), true;  "exact match is excluded")]
    #[test_case(Some("scanner/1.0"), Some("Scanner/1.0"), false; "case differs: not excluded")]
    #[test_case(Some("scanner/1.0"), Some("scanner/1.0 "), false; "trailing space: not excluded")]
    #[test_case(Some("scanner/1.0"), Some("x scanner/1.0"), false; "substring: not excluded")]
    #[test_case(Some("scanner/1.0"), None, false; "no user agent: not excluded")]
    #[test_case(None, Some("scanner/1.0"), false; "filter disabled: not excluded")]
    fn stats_excluded_user_agent(excluded: Option<&str>, ua: Option<&str>, expected: bool) {
        let mut headers = http::HeaderMap::new();
        if let Some(ua) = ua {
            headers.insert(http::header::USER_AGENT, ua.parse().unwrap());
        }
        assert_eq!(
            crate::is_stats_excluded_user_agent(excluded, &headers),
            expected
        );
    }

    // ── Name variant: server_name header ──────────────────────────────────

    #[test_case("app.server.com",  "/",        "app";      "server_name: normal subdomain")]
    #[test_case("foo.example.org", "/ignored", "foo";      "server_name: path is ignored")]
    fn test_app_name_from_server_name(server_name: &str, uri: &str, expected: &str) {
        let req = assert_ok!(
            empty_body_request()
                .uri(uri)
                .header(SERVER_NAME_HEADER, server_name)
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );
        let app_name = assert_ok!(app_name_from_request(&req));
        assert!(matches!(&app_name, AppName::Name(n) if n.as_str() == expected));
    }

    #[test]
    fn test_app_name_server_name_www_falls_through_to_path() {
        // "www" subdomain must be ignored and resolution must fall through to URL path
        let req = assert_ok!(
            empty_body_request()
                .uri("/myapp/route")
                .header(SERVER_NAME_HEADER, "www.example.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );
        let app_name = assert_ok!(app_name_from_request(&req));
        assert!(matches!(&app_name, AppName::Name(n) if n.as_str() == "myapp"));
    }

    #[test]
    fn test_app_name_server_name_no_dot_falls_through_to_path() {
        // hostname without a dot must fall through to URL path
        let req = assert_ok!(
            empty_body_request()
                .uri("/myapp")
                .header(SERVER_NAME_HEADER, "localhost")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );
        let app_name = assert_ok!(app_name_from_request(&req));
        assert!(matches!(&app_name, AppName::Name(n) if n.as_str() == "myapp"));
    }

    // ── Name variant: URL path ────────────────────────────────────────────

    #[test_case("/myapp",         "myapp";   "path only, no subpath")]
    #[test_case("/myapp/route",   "myapp";   "path with subpath")]
    #[test_case("/my-app/route",  "my_app";  "hyphens normalised to underscores")]
    fn test_app_name_from_path(uri: &str, expected: &str) {
        let req = assert_ok!(
            empty_body_request().uri(uri).body(
                Empty::<Bytes>::new()
                    .map_err(|never| match never {})
                    .boxed_unsync()
            )
        );
        let app_name = assert_ok!(app_name_from_request(&req));
        assert!(matches!(&app_name, AppName::Name(n) if n.as_str() == expected));
    }

    // ── Id variant: fastedge_app_id header ───────────────────────────────

    #[test]
    fn test_app_name_from_app_id_header() {
        let req = assert_ok!(
            empty_body_request()
                .uri("/")
                .header("fastedge_app_id", "42")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );
        let app_name = assert_ok!(app_name_from_request(&req));
        assert!(matches!(app_name, AppName::Id(42)));
    }

    #[test]
    fn test_app_name_app_id_takes_priority_over_server_name() {
        // fastedge_app_id must win over server_name
        let req = assert_ok!(
            empty_body_request()
                .uri("/")
                .header("fastedge_app_id", "99")
                .header(SERVER_NAME_HEADER, "other.example.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );
        let app_name = assert_ok!(app_name_from_request(&req));
        assert!(matches!(app_name, AppName::Id(99)));
    }

    #[test]
    fn test_app_name_app_id_not_a_number_returns_error() {
        let req = assert_ok!(
            empty_body_request()
                .uri("/")
                .header("fastedge_app_id", "not-a-number")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );
        assert_err!(app_name_from_request(&req));
    }

    // ── Error cases ───────────────────────────────────────────────────────

    #[test]
    fn test_app_name_empty_path_returns_error() {
        let req = assert_ok!(
            empty_body_request().uri("/").body(
                Empty::<Bytes>::new()
                    .map_err(|never| match never {})
                    .boxed_unsync()
            )
        );
        assert_err!(app_name_from_request(&req));
    }

    // ── Display impl ─────────────────────────────────────────────────────

    #[test]
    fn test_app_name_display_name() {
        let name = AppName::Name("myapp".into());
        assert_eq!("myapp", name.to_string());
    }

    #[test]
    fn test_app_name_display_id() {
        let id = AppName::Id(1234);
        assert_eq!("1234", id.to_string());
    }

    // ── Error classification ─────────────────────────────────────────────

    /// A timeout trap must stay classified as a timeout even when the
    /// `wasi_http` executor wraps it with `guest never invoked
    /// `response-outparam::set``. Formatting the cause into the message instead
    /// of chaining it loses the `Trap` downcast and yields 530 instead of 532.
    #[test]
    fn test_map_err_keeps_timeout_through_context() {
        use anyhow::Context;

        let inner = anyhow::Error::from(wasmtime::Trap::Interrupt).context("error while executing");
        let wrapped = Err::<(), _>(inner)
            .context("guest never invoked `response-outparam::set` method")
            .unwrap_err();

        let (status_code, fail_reason, _msg, internal_code) = crate::map_err(wrapped);
        assert_eq!(crate::FASTEDGE_EXECUTION_TIMEOUT, status_code);
        assert_eq!(runtime::AppResult::TIMEOUT as i32, fail_reason as i32);
        assert_eq!(crate::INTERNAL_STATUS_TIMEOUT_INTERRUPT, internal_code);
    }
}
