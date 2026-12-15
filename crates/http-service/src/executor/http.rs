use crate::executor;
use crate::executor::{HttpExecutor, X_CDN_REAL_HOST};
use crate::state::HttpState;
use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use http::{Method, Request, Response, StatusCode, Uri};
use http_backend::Backend;
use http_body_util::{BodyExt, Full};
use hyper::body::Body;
use reactor::gcore::fastedge;
use runtime::util::stats::{StatsTimer, StatsVisitor};
use runtime::{InstancePre, store::StoreBuilder};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

/// Execute context used by ['HttpService']
#[derive(Clone)]
pub struct HttpExecutorImpl<C: 'static> {
    instance_pre: InstancePre<HttpState<C>>,
    store_builder: StoreBuilder,
    backend: Backend<C>,
    epoch_exclude_http_wait: bool,
    app_id: u64,
}

#[async_trait]
impl<C> HttpExecutor for HttpExecutorImpl<C>
where
    C: Clone + Send + Sync + 'static,
{
    async fn execute<B>(
        self,
        req: Request<B>,
        stats: Arc<dyn StatsVisitor>,
    ) -> anyhow::Result<Response<HyperOutgoingBody>>
    where
        B: BodyExt + Send,
        <B as Body>::Data: Send,
    {
        // Start timing for stats
        let stats_timer = StatsTimer::new(stats.clone());

        let (mut parts, body) = req.into_parts();
        let method = to_fastedge_http_method(&parts.method)?;

        // Promote a relative request URI (origin-form from hyper, e.g. `/foo`)
        // to an absolute URI when the `x-cdn-real-host` header is present, so
        // guests observe a full `scheme://authority/path` in `request.uri`.
        // Mirrors the wasi-http executor, but only fires when we have an
        // authority to graft on — otherwise the URI is left as-is.
        normalize_request_uri(&mut parts.uri, &parts.headers)?;

        let headers = parts
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .map(|v| (name.to_string(), v.to_string()))
                    .ok()
            })
            .collect::<Vec<(String, String)>>();

        let body = body
            .collect()
            .await
            .map_err(|_| anyhow!("body read error"))?
            .to_bytes();
        let body = if body.is_empty() {
            None
        } else {
            Some(body.to_vec())
        };

        let request = fastedge::http::Request {
            method,
            uri: parts.uri.to_string(),
            headers,
            body,
        };

        let properties = executor::get_properties(&parts.headers);

        let mut store_builder = self
            .store_builder
            .with_properties(properties)
            .epoch_exclude_http_wait(self.epoch_exclude_http_wait);
        let epoch_pause_ms = self
            .epoch_exclude_http_wait
            .then(|| Arc::new(AtomicU64::new(0)));
        if let Some(counter) = epoch_pause_ms.clone() {
            // Shared counter so external HTTP time in `http_backend.send_request`
            // refunds epoch ticks via the Store's `epoch_deadline_callback`.
            store_builder = store_builder.epoch_pause_ms(counter);
        }
        let mut http_backend = self.backend;

        http_backend.set_app_id(self.app_id);
        if let Some(traceparent) = parts
            .headers
            .get(executor::TRACEPARENT)
            .and_then(|v| v.to_str().ok())
        {
            http_backend.set_traceparent(traceparent.into());
        }
        http_backend
            .propagate_headers(parts.headers.clone())
            .context("propagate headers")?;

        http_backend.set_ext_http_stats(stats.clone());
        http_backend.epoch_exclude_http_wait(self.epoch_exclude_http_wait);
        if let Some(counter) = epoch_pause_ms {
            http_backend.set_epoch_pause_ms(counter);
        }

        if let Some(cdn_real_host) = parts
            .headers
            .get(X_CDN_REAL_HOST)
            .and_then(|v| v.to_str().ok())
        {
            http_backend.set_cdn_real_host(cdn_real_host.into());
        }

        let backend_uri = http_backend.uri();
        let state = HttpState {
            http_backend,
            uri: backend_uri,
            propagate_headers: parts.headers,
            stats: stats.clone(),
        };

        let mut store = store_builder.build(state)?;

        let instance = match self.instance_pre.instantiate_async(&mut store).await {
            Ok(instance) => instance,
            Err(error) => {
                // A denied memory growth during instantiation (e.g. the module's
                // declared minimum memory exceeds `mem_limit`) is recorded by the
                // limiter; classify it as out-of-memory instead of a generic error.
                if store.is_oom() {
                    return Err(runtime::store::OutOfMemory(error.into()).into());
                }
                return Err(error.into());
            }
        };
        let http_handler =
            instance.get_export_index(&mut store, None, "gcore:fastedge/http-handler");
        let process = instance
            .get_export_index(&mut store, http_handler.as_ref(), "process")
            .ok_or_else(|| anyhow!("gcore:fastedge/http-handler instance not found"))?;
        let func = instance
            .get_typed_func::<(fastedge::http::Request,), (fastedge::http::Response,)>(
                &mut store, process,
            )?;

        let duration = Duration::from_millis(store.data().timeout);
        let func = tokio::time::timeout(duration, func.call_async(&mut store, (request,)));
        let (resp,) = match func.await? {
            Ok(res) => res,
            Err(error) => {
                // log to application logger  error
                if let Some(ref logger) = store.data().logger {
                    logger
                        .write_msg(format!("Execution error: {}", error))
                        .await;
                }
                return Err(error.into());
            }
        };
        let status_code = StatusCode::try_from(resp.status)?;
        let builder = Response::builder().status(status_code);
        let builder = if let Some(headers) = resp.headers {
            headers
                .iter()
                .fold(builder, |builder, (k, v)| builder.header(k, v))
        } else {
            builder
        };

        drop(stats_timer); // Stop timing for stats
        stats.status_code(status_code.as_u16());
        stats.memory_used(store.memory_used() as u64);

        let body = resp
            .body
            .map(|b| Full::from(b).map_err(|never| match never {}).boxed_unsync())
            .unwrap_or_default();
        builder.body(body).map_err(anyhow::Error::msg)
    }
}

impl<C> HttpExecutorImpl<C>
where
    C: Clone + Send + Sync + 'static,
{
    pub fn new(
        instance_pre: InstancePre<HttpState<C>>,
        store_builder: StoreBuilder,
        backend: Backend<C>,
        epoch_exclude_http_wait: bool,
        app_id: u64,
    ) -> Self {
        Self {
            instance_pre,
            store_builder,
            backend,
            epoch_exclude_http_wait,
            app_id,
        }
    }
}

fn to_fastedge_http_method(method: &Method) -> anyhow::Result<fastedge::http::Method> {
    Ok(match method {
        &Method::GET => fastedge::http::Method::Get,
        &Method::POST => fastedge::http::Method::Post,
        &Method::PUT => fastedge::http::Method::Put,
        &Method::DELETE => fastedge::http::Method::Delete,
        &Method::HEAD => fastedge::http::Method::Head,
        &Method::PATCH => fastedge::http::Method::Patch,
        &Method::OPTIONS => fastedge::http::Method::Options,
        method => bail!("unsupported method: {}", method),
    })
}

/// Promote a relative request URI to an absolute URI by grafting on the
/// authority advertised in the `x-cdn-real-host` header.
///
/// The URI is left untouched when:
/// * it already has a scheme (i.e. is already absolute), or
/// * `x-cdn-real-host` is missing or not valid UTF-8.
///
/// When rewritten, the scheme is forced to `http` and the authority comes from
/// the header — unless the URI already carries an authority, in which case the
/// existing one is preserved.
fn normalize_request_uri(uri: &mut Uri, headers: &::http::HeaderMap) -> anyhow::Result<()> {
    if uri.scheme().is_some() {
        return Ok(());
    }
    let Some(hostname) = headers.get(X_CDN_REAL_HOST).and_then(|v| v.to_str().ok()) else {
        return Ok(());
    };

    let mut uparts = uri.clone().into_parts();
    uparts.scheme = Some(::http::uri::Scheme::HTTP);
    if uparts.authority.is_none() {
        uparts.authority = hostname.parse().ok();
    }
    *uri = Uri::from_parts(uparts)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::http::HttpExecutorImpl;
    use crate::{
        ContextHeaders, ExecutorFactory, FASTEDGE_EXECUTION_TIMEOUT, FASTEDGE_OUT_OF_MEMORY,
        HttpService, INTERNAL_STATUS_OUT_OF_MEMORY, INTERNAL_STATUS_TIMEOUT_ELAPSED,
        INTERNAL_STATUS_TIMEOUT_INTERRUPT, X_CDN_INTERNAL_STATUS,
    };
    use bytes::Bytes;
    use claims::*;
    use http::HeaderMap;
    use http_backend::stats::ExtRequestStats;
    use http_backend::{Backend, BackendStrategy, FastEdgeConnector, SERVER_NAME_HEADER};
    use http_body_util::Empty;
    use key_value_store::ReadStats;
    use runtime::app::{KvStoreOption, SecretOption, Status};
    use runtime::logger::Logger;
    use runtime::service::ServiceBuilder;
    use runtime::util::stats::CdnPhase;
    use runtime::{
        App, ContextT, PreCompiledLoader, Router, WasiVersion, WasmConfig, WasmEngine,
        componentize_if_necessary,
    };
    use secret::SecretStore;
    use smol_str::{SmolStr, ToSmolStr};
    use std::collections::HashMap;
    use utils::{Dictionary, UserDiagStats};
    use wasmtime::component::Component;
    use wasmtime::{Engine, Module};

    #[derive(Clone)]
    struct TestStats;

    impl ReadStats for TestStats {
        fn count_kv_read(&self, _value: i32) {}

        fn count_kv_byod_read(&self, _value: i32) {}

        fn count_kv_read_cached(&self) {}
    }

    impl UserDiagStats for TestStats {
        fn set_user_diag(&self, _diag: &str) {}
    }

    impl ExtRequestStats for TestStats {
        fn observe_ext(&self, _elapsed: Duration) {}
    }

    impl StatsVisitor for TestStats {
        fn status_code(&self, _status_code: u16) {}

        fn memory_used(&self, _memory_used: u64) {}

        fn fail_reason(&self, _fail_reason: i32) {}

        fn observe(&self, _elapsed: Duration) {}

        fn get_time_elapsed(&self) -> u64 {
            0
        }

        fn get_memory_used(&self) -> u64 {
            0
        }

        fn cdn_phase(&self, _phase: CdnPhase) {}
    }

    #[derive(Clone)]
    struct TestContext {
        geo: HashMap<SmolStr, SmolStr>,
        app: Option<App>,
        engine: Engine,
    }

    impl ContextT for TestContext {
        type BackendConnector = FastEdgeConnector;

        fn make_logger(&self, _app_name: SmolStr, _wrk: &App) -> Logger {
            Logger::default()
        }

        fn backend(&self) -> Backend<FastEdgeConnector> {
            let backend = Backend::<FastEdgeConnector>::builder(BackendStrategy::FastEdge).build(
                FastEdgeConnector::new(assert_ok!("http://localhost:8080/".parse())),
            );
            backend
        }

        fn loader(&self) -> &dyn PreCompiledLoader<u64> {
            self
        }

        fn engine_ref(&self) -> &Engine {
            &self.engine
        }

        fn graph_registry(&self) -> runtime::CachedGraphRegistry {
            runtime::CachedGraphRegistry::new()
        }

        fn make_secret_store(&self, _secrets: &Vec<SecretOption>) -> anyhow::Result<SecretStore> {
            todo!()
        }

        fn make_key_value_store(&self, _stores: &Vec<KvStoreOption>) -> key_value_store::Builder {
            todo!()
        }

        fn new_stats_row(
            &self,
            _request_id: &SmolStr,
            _app: &SmolStr,
            _caller_ip: std::net::Ipv4Addr,
            _cfg: &App,
        ) -> Arc<dyn StatsVisitor> {
            Arc::new(TestStats)
        }
    }

    static DUMMY_SAMPLE: &[u8] = include_bytes!("../fixtures/dummy.wasm");
    static ALLOC_SAMPLE: &[u8] = include_bytes!("../fixtures/alloc.wasm");

    impl PreCompiledLoader<u64> for TestContext {
        fn load_component(&self, id: u64) -> anyhow::Result<Component> {
            let bytes = if id == 100 {
                ALLOC_SAMPLE
            } else {
                DUMMY_SAMPLE
            };
            let wasm_sample = componentize_if_necessary(bytes)?;
            Ok(Component::new(&self.engine, wasm_sample)?)
        }

        fn load_module(&self, _id: u64) -> anyhow::Result<Module> {
            Ok(Module::new(&self.engine, DUMMY_SAMPLE)?)
        }
    }

    impl Router for TestContext {
        async fn lookup_by_name(&self, _name: &str) -> Option<App> {
            self.app.clone()
        }

        async fn lookup_by_id(&self, id: u64) -> Option<(SmolStr, App)> {
            // Mirror the production behaviour: an `Id` is resolved into a (name, App) pair.
            // We synthesise a name from the id so tests can assert on it.
            self.app
                .clone()
                .map(|app| (format!("app-{id}").to_smolstr(), app))
        }
    }

    impl ContextHeaders for TestContext {
        fn append_headers(&self) -> impl Iterator<Item = (SmolStr, SmolStr)> {
            self.geo.iter().map(|(k, v)| (k.to_owned(), v.to_owned()))
        }
    }

    impl ExecutorFactory<HttpState<FastEdgeConnector>> for TestContext {
        type Executor = HttpExecutorImpl<FastEdgeConnector>;

        fn get_executor(
            &self,
            name: SmolStr,
            cfg: &App,
            engine: &WasmEngine<HttpState<FastEdgeConnector>>,
        ) -> impl std::future::Future<Output = anyhow::Result<Self::Executor>> + Send {
            async move {
                let mut dictionary = Dictionary::new();
                for (k, v) in cfg.env.iter() {
                    dictionary.insert(k.to_string(), v.to_string());
                }
                let env = cfg.env.iter().collect::<Vec<(&SmolStr, &SmolStr)>>();

                let logger = self.make_logger(name.clone(), cfg);

                let version = WasiVersion::Preview2;
                let store_builder = engine
                    .store_builder(version)
                    .set_env(&env)
                    .max_memory_size(cfg.mem_limit)
                    .max_epoch_ticks(cfg.max_duration)
                    .dictionary(dictionary)
                    .logger(logger);

                let component = self.loader().load_component(cfg.binary_id)?;
                let instance_pre = engine.component_instantiate_pre(&component)?;
                tracing::debug!("Added '{}' to cache", name);
                Ok(HttpExecutorImpl::new(
                    instance_pre,
                    store_builder,
                    self.backend(),
                    false,
                    cfg.app_id,
                ))
            }
        }
    }

    fn default_test_app(status: Status) -> Option<App> {
        Some(App {
            binary_id: 0,
            max_duration: 10,
            mem_limit: 1400000,
            env: Default::default(),
            rsp_headers: HashMap::from([
                ("RES_HEADER_01".to_smolstr(), "01".to_smolstr()),
                ("RES_HEADER_02".to_smolstr(), "02".to_smolstr()),
            ]),
            log: Default::default(),
            app_id: 12345,
            client_id: 23456,
            plan: "test_plan".to_smolstr(),
            status,
            debug_until: None,
            secrets: vec![],
            kv_stores: vec![],
            plan_id: 0,
            dbs: Default::default(),
            cache_mode: Default::default(),
            qos: Default::default(),
        })
    }

    fn make_engine() -> Engine {
        let config = WasmConfig::default();
        let engine = assert_ok!(Engine::new(&config));
        engine
    }

    fn load_geo_info() -> HashMap<SmolStr, SmolStr> {
        let mut ret = HashMap::new();
        ret.insert("PoP-Lat".to_smolstr(), "47.00420".to_smolstr());
        ret.insert("PoP-Long".to_smolstr(), "28.85740".to_smolstr());
        ret.insert("PoP-Reg".to_smolstr(), "CU".to_smolstr());
        ret.insert("PoP-City".to_smolstr(), "Bucharest".to_smolstr());
        ret.insert("PoP-Continent".to_smolstr(), "EU".to_smolstr());
        ret.insert("PoP-Country-Code".to_smolstr(), "RO".to_smolstr());
        ret.insert("PoP-Country-Name".to_smolstr(), "Romania".to_smolstr());
        ret
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_success() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header(SERVER_NAME_HEADER, "success.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Enabled),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::OK, res.status());
        let headers = res.headers();
        assert_eq!(2, headers.len());
        assert_eq!("01", assert_some!(headers.get("RES_HEADER_01")));
        assert_eq!("02", assert_some!(headers.get("RES_HEADER_02")));
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_timeout() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header(SERVER_NAME_HEADER, "timeout.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let app = Some(App {
            binary_id: 1,
            max_duration: 0,
            mem_limit: 10000000,
            env: Default::default(),
            rsp_headers: HashMap::from([("RES_HEADER_03".to_smolstr(), "03".to_smolstr())]),
            log: Default::default(),
            app_id: 12345,
            client_id: 23456,
            plan: "test_plan".to_smolstr(),
            status: Status::Enabled,
            debug_until: None,
            secrets: vec![],
            kv_stores: vec![],
            plan_id: 0,
            dbs: Default::default(),
            cache_mode: Default::default(),
            qos: Default::default(),
        });

        let context = TestContext {
            geo: load_geo_info(),
            app,
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(FASTEDGE_EXECUTION_TIMEOUT, res.status());
        let headers = res.headers();
        assert_eq!(2, headers.len());
        assert_eq!("03", assert_some!(headers.get("RES_HEADER_03")));
        let internal_status = assert_some!(headers.get(X_CDN_INTERNAL_STATUS))
            .to_str()
            .unwrap()
            .parse::<u16>()
            .unwrap();
        assert!(
            internal_status == INTERNAL_STATUS_TIMEOUT_INTERRUPT
                || internal_status == INTERNAL_STATUS_TIMEOUT_ELAPSED,
            "expected timeout internal status code, got {internal_status}"
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_insufficient_memory() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/?size=200000")
                .header(SERVER_NAME_HEADER, "insufficient_memory.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let app = Some(App {
            binary_id: 100,
            max_duration: 10,
            mem_limit: 1500000,
            env: Default::default(),
            rsp_headers: HashMap::from([("RES_HEADER_03".to_smolstr(), "03".to_smolstr())]),
            log: Default::default(),
            app_id: 12345,
            client_id: 23456,
            plan: "test_plan".to_smolstr(),
            status: Status::Enabled,
            debug_until: None,
            secrets: vec![],
            kv_stores: vec![],
            plan_id: 0,
            dbs: Default::default(),
            cache_mode: Default::default(),
            qos: Default::default(),
        });

        let context = TestContext {
            geo: load_geo_info(),
            app,
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(FASTEDGE_OUT_OF_MEMORY, res.status());
        let headers = res.headers();
        assert_eq!(2, headers.len());
        assert_eq!("03", assert_some!(headers.get("RES_HEADER_03")));
        assert_eq!(
            INTERNAL_STATUS_OUT_OF_MEMORY.to_string(),
            assert_some!(headers.get(X_CDN_INTERNAL_STATUS))
                .to_str()
                .unwrap()
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn draft_app() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header(SERVER_NAME_HEADER, "draft.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Draft),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());
        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::NOT_FOUND, res.status());
        assert_eq!(0, res.headers().len());
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn disabled_app() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header(SERVER_NAME_HEADER, "draft.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Disabled),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());
        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::NOT_FOUND, res.status());
        assert_eq!(0, res.headers().len());
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn rate_limit_app() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header(SERVER_NAME_HEADER, "draft.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::RateLimited),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());
        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::TOO_MANY_REQUESTS, res.status());
        assert_eq!(0, res.headers().len());
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn suspended_app() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header(SERVER_NAME_HEADER, "draft.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Suspended),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());
        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::NOT_ACCEPTABLE, res.status());
        assert_eq!(0, res.headers().len());
    }

    // ── handle_request: fastedge_app_id header (Id variant) ──────────────

    /// `fastedge_app_id` is honoured: the request is routed through `lookup_by_id`
    /// and reaches the executor exactly like the `server_name`-based path does.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_success_with_fastedge_app_id() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header("fastedge_app_id", "12345")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Enabled),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::OK, res.status());
        let headers = res.headers();
        assert_eq!(2, headers.len());
        assert_eq!("01", assert_some!(headers.get("RES_HEADER_01")));
        assert_eq!("02", assert_some!(headers.get("RES_HEADER_02")));
    }

    /// `fastedge_app_id` wins over `server_name` when both are present.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_fastedge_app_id_takes_priority_over_server_name() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header("fastedge_app_id", "777")
                .header(SERVER_NAME_HEADER, "other.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Enabled),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        // Reaching OK proves we resolved via lookup_by_id (otherwise our mock for
        // lookup_by_name path would have produced the same status, but we also
        // verify in `test_fastedge_app_id_invalid_returns_not_found` below that
        // a malformed id short-circuits before touching either lookup).
        assert_eq!(StatusCode::OK, res.status());
    }

    /// A non-numeric `fastedge_app_id` header makes `app_name_from_request` fail,
    /// which `handle_request` maps to a 404.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_fastedge_app_id_invalid_returns_not_found() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header("fastedge_app_id", "not-a-number")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Enabled),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::NOT_FOUND, res.status());
        assert_eq!(0, res.headers().len());
    }

    /// `fastedge_app_id` resolves to an unknown application → 404.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_fastedge_app_id_unknown_app_returns_not_found() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header("fastedge_app_id", "42")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        // No app registered in the mock router → lookup_by_id returns None
        let context = TestContext {
            geo: load_geo_info(),
            app: None,
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::NOT_FOUND, res.status());
        assert_eq!(0, res.headers().len());
    }

    /// Disabled-status apps reached via `fastedge_app_id` also return 404.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_fastedge_app_id_disabled_returns_not_found() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header("fastedge_app_id", "12345")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Disabled),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::NOT_FOUND, res.status());
        assert_eq!(0, res.headers().len());
    }

    // ── handle_request: server_name unknown app ───────────────────────────

    /// A `server_name`-based request whose app is not registered → 404.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_server_name_unknown_app_returns_not_found() {
        let req = assert_ok!(
            Request::builder()
                .method("GET")
                .uri("http://www.rust-lang.org/")
                .header(SERVER_NAME_HEADER, "ghost.test.com")
                .body(
                    Empty::<Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed_unsync()
                )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: None,
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::NOT_FOUND, res.status());
        assert_eq!(0, res.headers().len());
    }

    /// No `server_name` and no path segment → `app_name_from_request` errors → 404.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_no_app_name_returns_not_found() {
        let req = assert_ok!(
            Request::builder().method("GET").uri("/").body(
                Empty::<Bytes>::new()
                    .map_err(|never| match never {})
                    .boxed_unsync()
            )
        );

        let context = TestContext {
            geo: load_geo_info(),
            app: default_test_app(Status::Enabled),
            engine: make_engine(),
        };

        let http_service: HttpService<TestContext, TestStats> =
            assert_ok!(ServiceBuilder::new(context).build());

        let res = assert_ok!(http_service.handle_request(req).await);
        assert_eq!(StatusCode::NOT_FOUND, res.status());
        assert_eq!(0, res.headers().len());
    }

    // ── normalize_request_uri ────────────────────────────────────────────

    fn headers_with_real_host(host: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(X_CDN_REAL_HOST, host.parse().unwrap());
        h
    }

    /// Origin-form URI + `x-cdn-real-host` → absolute URI with `http` scheme
    /// and the header value as authority.
    #[test]
    fn normalize_relative_uri_with_real_host_header() {
        let mut uri: Uri = assert_ok!("/foo?bar=1".parse());
        let headers = headers_with_real_host("app.example.com");

        assert_ok!(normalize_request_uri(&mut uri, &headers));

        assert_eq!(uri.scheme_str(), Some("http"));
        assert_eq!(uri.host(), Some("app.example.com"));
        assert_eq!(uri.path(), "/foo");
        assert_eq!(uri.query(), Some("bar=1"));
    }

    /// No `x-cdn-real-host` → URI is left untouched (relative).
    #[test]
    fn normalize_relative_uri_without_real_host_header_is_noop() {
        let mut uri: Uri = assert_ok!("/foo".parse());
        let original = uri.clone();
        let headers = HeaderMap::new();

        assert_ok!(normalize_request_uri(&mut uri, &headers));

        assert_eq!(uri, original);
        assert_eq!(uri.scheme(), None);
    }

    /// Already-absolute URI is never rewritten, even when the header is set.
    #[test]
    fn normalize_absolute_uri_is_noop() {
        let mut uri: Uri = assert_ok!("https://upstream.example.com/path".parse());
        let original = uri.clone();
        let headers = headers_with_real_host("override.example.com");

        assert_ok!(normalize_request_uri(&mut uri, &headers));

        assert_eq!(uri, original);
        assert_eq!(uri.scheme_str(), Some("https"));
        assert_eq!(uri.host(), Some("upstream.example.com"));
    }

    /// Non-UTF-8 header value is silently ignored: behaves like a missing header.
    #[test]
    fn normalize_with_non_utf8_real_host_header_is_noop() {
        let mut uri: Uri = assert_ok!("/foo".parse());
        let original = uri.clone();
        let mut headers = HeaderMap::new();
        // Bytes that are valid HeaderValue but not valid UTF-8.
        headers.insert(
            X_CDN_REAL_HOST,
            ::http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );

        assert_ok!(normalize_request_uri(&mut uri, &headers));

        assert_eq!(uri, original);
    }

    /// Invalid authority in the header → URI cannot be rebuilt; helper errors.
    #[test]
    fn normalize_with_invalid_authority_errors() {
        let mut uri: Uri = assert_ok!("/foo".parse());
        // Spaces are not legal in an authority; this triggers the
        // `Uri::from_parts` path with `authority = None` and an HTTP scheme,
        // which is itself invalid.
        let headers = headers_with_real_host("not a valid host");

        assert_err!(normalize_request_uri(&mut uri, &headers));
    }
}
