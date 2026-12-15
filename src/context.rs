use crate::executor::{Executor, HttpExecutor, WasiHttpExecutor};
use crate::http::{Connector, State};
use crate::key_value::CliStoreManager;
use crate::secret::SecretImpl;
use crate::stores_service::StoresService;
use http_backend::Backend;
use http_backend::stats::ExtRequestStats;
use key_value_store::ReadStats;
use runtime::app::{KvStoreOption, SecretOption};
use runtime::logger::{Console, Logger};
use runtime::util::stats::{CdnPhase, StatsVisitor};
use runtime::{
    App, CachedGraphRegistry, ContextT, PreCompiledLoader, WasiVersion, WasmEngine,
    componentize_if_necessary,
};
use secret::SecretStore;
use smol_str::SmolStr;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use utils::{Dictionary, UserDiagStats};
use wasmtime::component::Component;
use wasmtime::{Engine, Module};

/// Test tool execution context
#[derive(Clone)]
pub struct Context {
    pub(crate) headers: HashMap<SmolStr, SmolStr>,
    pub(crate) engine: Engine,
    pub(crate) app: App,
    pub(crate) backend: Backend<Connector>,
    pub(crate) wasm_bytes: Arc<[u8]>,
    pub(crate) wasi_http: bool,
    pub(crate) cache_backend: Arc<dyn cache::CacheBackend>,
    pub(crate) stores_service: Option<Arc<StoresService>>,
    pub(crate) graph_registry: CachedGraphRegistry,
}

impl PreCompiledLoader<u64> for Context {
    fn load_component(&self, _id: u64) -> anyhow::Result<Component> {
        let wasm_sample = componentize_if_necessary(&self.wasm_bytes)?;
        Ok(Component::new(&self.engine, wasm_sample)?)
    }

    fn load_module(&self, _id: u64) -> anyhow::Result<Module> {
        unreachable!("fastedge-run loads components only, not core wasm modules")
    }
}

impl ContextT for Context {
    type BackendConnector = Connector;
    fn make_logger(&self, _app_name: SmolStr, _wrk: &App) -> Logger {
        let logger = Logger::default();
        logger.with_appender(Console::default())
    }

    fn backend(&self) -> Backend<Connector> {
        self.backend.to_owned()
    }

    fn loader(&self) -> &dyn PreCompiledLoader<u64> {
        self
    }

    fn engine_ref(&self) -> &Engine {
        &self.engine
    }

    fn graph_registry(&self) -> CachedGraphRegistry {
        self.graph_registry.clone()
    }

    fn make_secret_store(&self, secrets: &Vec<SecretOption>) -> anyhow::Result<SecretStore> {
        let mut secret_impl = SecretImpl::default();
        for s in secrets {
            secret_impl.insert(s.name.to_string(), s.secret_values.clone());
        }
        Ok(SecretStore::new(Arc::new(secret_impl)))
    }

    fn make_key_value_store(&self, stores: &Vec<KvStoreOption>) -> key_value_store::Builder {
        let allowed_stores = stores
            .iter()
            .map(|s| (s.name.clone(), s.param.clone()))
            .collect();
        let manager = CliStoreManager {
            stores: stores.clone(),
            service: self.stores_service.clone(),
        };
        key_value_store::Builder::new(allowed_stores, Arc::new(manager))
    }

    fn new_stats_row(
        &self,
        _request_id: &SmolStr,
        _app: &SmolStr,
        _caller_ip: std::net::Ipv4Addr,
        _cfg: &App,
    ) -> Arc<dyn StatsVisitor> {
        Arc::new(StatsStub)
    }
}

impl Context {
    /// Builds the executor of the app. Blocking and CPU-bound: it compiles the component and
    /// preloads the app's wasi-nn graphs.
    pub(crate) fn make_executor(&self, engine: &WasmEngine<State>) -> anyhow::Result<Executor> {
        let app = &self.app;
        let mut dictionary = Dictionary::new();
        for (k, v) in app.env.iter() {
            dictionary.insert(k.to_string(), v.to_string());
        }

        let env = app.env.iter().collect::<Vec<(&SmolStr, &SmolStr)>>();

        let logger = self.make_logger(SmolStr::default(), app);
        let secret_store = self.make_secret_store(app.secrets.as_ref())?;
        let key_value_store = self.make_key_value_store(app.kv_stores.as_ref());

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
            .cache_backend(self.cache_backend.clone());

        let component = self.loader().load_component(app.binary_id)?;
        let instance_pre = engine.component_instantiate_pre(&component)?;
        Ok(if self.wasi_http {
            Executor::WasiHttp(WasiHttpExecutor::new(
                instance_pre,
                store_builder,
                self.backend(),
            ))
        } else {
            Executor::Http(HttpExecutor::new(
                instance_pre,
                store_builder,
                self.backend(),
            ))
        })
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
