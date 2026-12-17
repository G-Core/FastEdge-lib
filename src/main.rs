mod app;
mod cache;
mod context;
mod dotenv;
mod executor;
#[cfg(test)]
mod guest_tests;
mod http;
mod key_value;
mod postgres;
mod request_trace;
mod secret;
mod stores_service;

use crate::app::{App, KvStoreOption};
use crate::cache::{MemoryCacheBackend, ServiceCacheBackend};
use crate::http::HttpService;
use anyhow::Context as _;
use bytesize::MB;
use clap::{Args, Parser, Subcommand};
use context::Context;
use dotenv::{DotEnvInjector, EnvArgType};
use http_backend::{Backend, SERVER_NAME_HEADER};
use hyper_tls::HttpsConnector;
use runtime::service::{Service, ServiceBuilder};
use runtime::{CachedGraphRegistry, DEFAULT_EPOCH_TICK_INTERVAL, WasmConfig};
use smol_str::{SmolStr, ToSmolStr};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use wasmtime::Engine;

#[derive(Debug, Parser)]
#[command(name = "fastedge-run")]
#[command(about = "FastEdge test tool", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Execute http handler
    Http(HttpRunArgs),
}

#[derive(Debug, Args)]
struct HttpRunArgs {
    /// Http service listening port
    #[arg(short, long)]
    port: u16,
    /// Wasm file path
    #[arg(short, long)]
    wasm: PathBuf,
    /// Environment variable list
    #[arg(short, long, value_parser = parse_key_value::<SmolStr, SmolStr >)]
    env: Option<Vec<(SmolStr, SmolStr)>>,
    /// Add header from original request
    #[arg(long = "propagate-header", num_args = 0..)]
    propagate_headers: Vec<SmolStr>,
    /// Execution context headers added to request
    #[arg(long, value_parser = parse_key_value::< SmolStr, SmolStr >)]
    headers: Option<Vec<(SmolStr, SmolStr)>>,
    /// Append sample Geo PoP headers
    #[arg(long, default_value = "false")]
    geo: bool,
    /// Limit memory usage
    #[arg(short)]
    mem_limit: Option<usize>,
    /// Limit execution duration
    #[arg(long)]
    max_duration: Option<u64>,
    /// App interface: `true` for `wasi:http/incoming-handler`, `false` for
    /// `gcore:fastedge/http-handler`. Default: the one the app exports
    #[arg(long)]
    wasi_http: Option<bool>,
    /// Secret variable list
    #[arg(short, long, value_parser = parse_key_value::<SmolStr, SmolStr >)]
    secret: Option<Vec<(SmolStr, SmolStr)>>,
    /// Dotenv file path
    #[arg(long, num_args = 0..=1)]
    dotenv: Option<Option<PathBuf>>,
    /// Headers added to response
    #[arg(long, value_parser = parse_key_value::< SmolStr, SmolStr >)]
    rsp_headers: Option<Vec<(SmolStr, SmolStr)>>,
    /// key-value store redis url list (ex: --kv-stores myredis=redis://localhost)
    #[arg(long, value_parser = parse_key_value::< SmolStr, SmolStr >)]
    kv_stores: Option<Vec<(SmolStr, SmolStr)>>,
    /// `gcore:db/sql` database list: binding name and PostgreSQL connection string
    /// (ex: --dbs mydb=postgres://user:password@localhost/app)
    #[arg(long, value_parser = parse_key_value::< SmolStr, SmolStr >)]
    dbs: Option<Vec<(SmolStr, SmolStr)>>,
}

/// Execution budget of the app when `--max-duration` is not given.
const DEFAULT_MAX_DURATION_MS: u64 = 60_000;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // All FastEdge crates log through `tracing`, so install a `tracing` subscriber
    // (not a `log`-only logger) and let `RUST_LOG` drive the filter, e.g.
    // `RUST_LOG=info,fastedge_run=debug`.
    // With a stores service, the traceparent layer also sees the engine's `http` request
    // spans (and nothing else), whatever `RUST_LOG` says, for the storage trace.
    let traceparent = std::env::var_os(stores_service::ENV).map(|_| {
        request_trace::TraceparentLayer.with_filter(tracing_subscriber::filter::filter_fn(|m| {
            m.is_span() && m.name() == "http"
        }))
    });
    tracing_subscriber::registry()
        .with(traceparent)
        .with(tracing_subscriber::fmt::layer().with_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        ))
        .init();
    let args = Cli::parse();
    let config = WasmConfig::default();
    let engine = Engine::new(&config)?;

    match args.command {
        Commands::Http(run) => {
            let wasm_bytes = tokio::fs::read(&run.wasm).await?;

            let backend = Backend::new(
                HttpsConnector::new(),
                run.propagate_headers
                    .into_iter()
                    .filter_map(|h| h.parse().ok())
                    .collect(),
            );

            let has_dotenv_flag = run.dotenv.is_some();

            let dotenv_injector = if let Some(dotenv_path) = run.dotenv.flatten() {
                DotEnvInjector::new(Some(dotenv_path))
            } else {
                DotEnvInjector::new(None)
            };

            let rsp_headers = dotenv_injector.merge_with_dotenv_variables(
                has_dotenv_flag,
                EnvArgType::RspHeader,
                run.rsp_headers.unwrap_or_default().into_iter().collect(),
            );

            let env = dotenv_injector.merge_with_dotenv_variables(
                has_dotenv_flag,
                EnvArgType::Env,
                run.env.unwrap_or_default().into_iter().collect(),
            );

            let secret_args = dotenv_injector.merge_with_dotenv_variables(
                has_dotenv_flag,
                EnvArgType::Secrets,
                run.secret.unwrap_or_default().into_iter().collect(),
            );

            let secrets = secret::secret_options(secret_args)?;

            let stores_service = stores_service::StoresService::from_env();
            let mut kv_stores = dotenv_injector.merge_with_dotenv_variables(
                has_dotenv_flag,
                EnvArgType::KvStore,
                run.kv_stores.unwrap_or_default().into_iter().collect(),
            );
            // The service's seeded stores, unless --kv-stores or dotenv already name them
            // (e.g. a redis:// override).
            if let Some(service) = &stores_service {
                for name in service.kv_store_names().await {
                    kv_stores.entry(name.clone()).or_insert(name);
                }
            }

            let kv_stores = kv_stores
                .into_iter()
                .map(|(name, param)| KvStoreOption { name, param })
                .collect();

            let mut sql_backends: Vec<(String, Arc<dyn db::sql::SqlBackend>)> = vec![];
            for (name, url) in run.dbs.unwrap_or_default() {
                let backend = postgres::PostgresBackend::new(&url)
                    .with_context(|| format!("--dbs {name}"))?;
                sql_backends.push((name.to_string(), Arc::new(backend)));
            }

            let cli_app = App {
                // In epoch ticks.
                max_duration: run.max_duration.unwrap_or(DEFAULT_MAX_DURATION_MS)
                    / DEFAULT_EPOCH_TICK_INTERVAL,
                mem_limit: run.mem_limit.unwrap_or((128 * MB) as usize),
                env,
                rsp_headers,
                secrets,
                kv_stores,
            };

            let mut headers = dotenv_injector.merge_with_dotenv_variables(
                has_dotenv_flag,
                EnvArgType::ReqHeader,
                run.headers.unwrap_or_default().into_iter().collect(),
            );

            append_headers(run.geo, &mut headers);

            // Opt-in: forward the cache and non-redis KV stores to a local storage service.
            let cache_backend: Arc<dyn ::cache::CacheBackend> = match &stores_service {
                Some(service) => {
                    tracing::info!("cache and KV stores: forwarding to the storage service");
                    Arc::new(ServiceCacheBackend::new(service.clone()))
                }
                None => Arc::new(MemoryCacheBackend::new()),
            };

            let context = Context {
                headers,
                engine,
                app: cli_app,
                backend,
                wasm_bytes: wasm_bytes.into(),
                wasi_http: run.wasi_http,
                cache_backend,
                stores_service,
                graph_registry: CachedGraphRegistry::new(),
                sql_backends,
            };

            let http: HttpService = ServiceBuilder::new(context).build()?;
            let http = http.run(run.port);
            #[cfg(target_family = "unix")]
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

            #[cfg(target_family = "windows")]
            let mut terminate = tokio::signal::windows::ctrl_close()?;

            tokio::select! {
                res = http => res?,
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
        }
    };
    Ok(())
}

/// Append to request headers:
/// * server_name if it is missing
/// * Gcore PoP sample Geo headers
fn append_headers(geo: bool, headers: &mut HashMap<SmolStr, SmolStr>) {
    if !headers
        .keys()
        .any(|k| SERVER_NAME_HEADER.eq_ignore_ascii_case(k))
    {
        headers.insert(
            SERVER_NAME_HEADER.to_smolstr(),
            "test.localhost".to_smolstr(),
        );
    }

    if geo {
        headers.insert("pop-lat".to_smolstr(), "49.6113".to_smolstr());
        headers.insert("pop-long".to_smolstr(), "6.1294".to_smolstr());
        headers.insert("pop-reg".to_smolstr(), "lu".to_smolstr());
        headers.insert("pop-city".to_smolstr(), "luxembourg".to_smolstr());
        headers.insert("pop-continent".to_smolstr(), "eu".to_smolstr());
        headers.insert("pop-country-code".to_smolstr(), "lu".to_smolstr());
        headers.insert("pop-country-name".to_smolstr(), "luxembourg".to_smolstr());
    }
}

fn parse_key_value<T, U>(
    s: &str,
) -> Result<(T, U), Box<dyn std::error::Error + Send + Sync + 'static>>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
    U: std::str::FromStr,
    U::Err: std::error::Error + Send + Sync + 'static,
{
    let pos = s
        .find('=')
        .ok_or_else(|| format!("invalid KEY=value: no `=` found in `{s}`"))?;
    Ok((s[..pos].parse()?, s[pos + 1..].parse()?))
}
