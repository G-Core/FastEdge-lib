use crate::app::{App, KvStoreOption, SecretOption};
use crate::executor::{Executor, HttpExecutor, WasiHttpExecutor};
use crate::http::{Connector, State};
use crate::key_value::CliStoreManager;
use crate::secret::SecretImpl;
use crate::stores_service::StoresService;
use anyhow::Context as _;
use http_backend::Backend;
use http_backend::stats::ExtRequestStats;
use key_value_store::ReadStats;
use runtime::logger::{Console, Logger};
use runtime::util::stats::{CdnPhase, StatsVisitor};
use runtime::{CachedGraphRegistry, ContextT, WasiVersion, WasmEngine, componentize_if_necessary};
use secret::SecretStore;
use smol_str::SmolStr;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use utils::{Dictionary, UserDiagStats};
use wasmtime::Engine;
use wasmtime::component::Component;
use wasmtime_wasi_http::p2::bindings::ProxyPre;

/// Test tool execution context
#[derive(Clone)]
pub struct Context {
    pub(crate) headers: HashMap<SmolStr, SmolStr>,
    pub(crate) engine: Engine,
    pub(crate) app: App,
    pub(crate) backend: Backend<Connector>,
    pub(crate) wasm_bytes: Arc<[u8]>,
    /// `--wasi-http`: the app interface to serve, or `None` to take the one the app exports.
    pub(crate) wasi_http: Option<bool>,
    pub(crate) cache_backend: Arc<dyn cache::CacheBackend>,
    pub(crate) stores_service: Option<Arc<StoresService>>,
    pub(crate) graph_registry: CachedGraphRegistry,
    /// `--dbs`: one backend per binding, shared by every request (and its connection with them).
    pub(crate) sql_backends: Vec<(String, Arc<dyn db::sql::SqlBackend>)>,
}

impl ContextT for Context {
    fn engine_ref(&self) -> &Engine {
        &self.engine
    }

    fn graph_registry(&self) -> CachedGraphRegistry {
        self.graph_registry.clone()
    }
}

impl Context {
    /// Builds the executor of the app. Blocking and CPU-bound: it compiles the component and
    /// preloads the app's wasi-nn graphs.
    ///
    /// The executor follows the interface the app exports — `wasi:http/incoming-handler` first,
    /// then `gcore:fastedge/http-handler` — unless `--wasi-http` names one; an app that does not
    /// export the interface it is to be served on fails here, not on every request.
    pub(crate) fn make_executor(&self, engine: &WasmEngine<State>) -> anyhow::Result<Executor> {
        let app = &self.app;
        let mut dictionary = Dictionary::new();
        for (k, v) in app.env.iter() {
            dictionary.insert(k.to_string(), v.to_string());
        }

        let env = app.env.iter().collect::<Vec<(&SmolStr, &SmolStr)>>();

        let logger = Logger::default().with_appender(Console::default());
        let secret_store = self.make_secret_store(&app.secrets);
        let key_value_store = self.make_key_value_store(&app.kv_stores);

        let store_builder = engine
            .store_builder(WasiVersion::Preview2)
            .set_env(&env)
            .preload_wasi_nn()?
            .max_memory_size(app.mem_limit)
            .max_epoch_ticks(app.max_duration)
            .logger(logger)
            .secret_store(secret_store)
            .key_value_store(key_value_store)
            .dictionary(dictionary)
            .cache_backend(self.cache_backend.clone())
            .sql_backends(self.sql_backends.clone());

        let component = Component::new(&self.engine, componentize_if_necessary(&self.wasm_bytes)?)?;
        let instance_pre = engine.component_instantiate_pre(&component)?;
        let proxy_pre = ProxyPre::new(instance_pre.clone());
        let http_handler = HttpExecutor::is_exported_by(&component);
        let wasi_http = match self.wasi_http {
            Some(wasi_http) => wasi_http,
            None if proxy_pre.is_ok() => true,
            None if http_handler => false,
            None => anyhow::bail!(
                "the app exports neither `wasi:http/incoming-handler` nor \
                 `gcore:fastedge/http-handler`"
            ),
        };
        Ok(if wasi_http {
            let proxy_pre = proxy_pre.map_err(anyhow::Error::from).context(
                "`--wasi-http true`: the app does not export `wasi:http/incoming-handler`",
            )?;
            Executor::WasiHttp(WasiHttpExecutor::new(
                proxy_pre,
                store_builder,
                self.backend.clone(),
            ))
        } else {
            anyhow::ensure!(
                http_handler,
                "`--wasi-http false`: the app does not export `gcore:fastedge/http-handler`"
            );
            Executor::Http(HttpExecutor::new(
                instance_pre,
                store_builder,
                self.backend.clone(),
            ))
        })
    }
}

impl Context {
    fn make_secret_store(&self, secrets: &[SecretOption]) -> SecretStore {
        let mut secret_impl = SecretImpl::default();
        for s in secrets {
            secret_impl.insert(s.name.to_string(), s.secret_values.clone());
        }
        SecretStore::new(Arc::new(secret_impl))
    }

    fn make_key_value_store(&self, stores: &[KvStoreOption]) -> key_value_store::Builder {
        let allowed_stores = stores
            .iter()
            .map(|s| (s.name.clone(), s.param.clone()))
            .collect();
        let manager = CliStoreManager {
            stores: stores.to_vec(),
            service: self.stores_service.clone(),
        };
        key_value_store::Builder::new(allowed_stores, Arc::new(manager))
    }
}

/// The statistics of a request go nowhere in fastedge-run.
pub struct StatsStub;

impl ReadStats for StatsStub {
    fn count_kv_read(&self, _value: i32) {}

    fn count_kv_byod_read(&self, _value: i32) {}

    fn count_kv_read_cached(&self) {}
}

impl UserDiagStats for StatsStub {
    fn set_user_diag(&self, _diag: &str) {}
}

impl ExtRequestStats for StatsStub {
    fn observe_ext(&self, _elapsed: Duration) {}
}

impl StatsVisitor for StatsStub {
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
