# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Common commands

```bash
# Build everything (CI uses --all-features)
cargo build --all-features

# Run the full unit-test suite (CI command)
cargo test --all
cargo test -p <crate>                       # one crate, e.g. -p cache
cargo test -p fastedge-run <test_name>      # one test by substring

# Lint / format (CI runs both with -Dwarnings)
cargo fmt --all -- --check
cargo clippy --all-targets --all-features

# Run the local CLI server against a wasm app
cargo run --bin fastedge-run -- http --port 8080 --wasm ./my_app.wasm
```

`RUSTFLAGS="-Dwarnings"` is the CI default — fix warnings before pushing.

## Repository setup gotchas

- **WIT is vendored via git subtree.** `crates/reactor/wit/` contains the `FastEdge-wit` sources directly, so no `git submodule update` step is required after clone or branch switches. To sync it with upstream, run `git subtree pull --prefix=crates/reactor/wit https://github.com/G-Core/FastEdge-wit.git main --squash`.
- **Custom Wasmtime fork.** All `wasmtime-*` deps point at `github.com/G-Core/wasmtime.git#release-48.0.0`. The repo-root `.cargo/config.toml` carries a `[patch]` block redirecting `wasmtime`, `wasmtime-wasi`, `wasmtime-wasi-nn` and `wasmtime-wasi-http` to a local sibling `../wasmtime` checkout; `wasmtime-wasi-io` and `wasmtime-environ` are not patched, so a local tree must stay in sync with the pushed branch.
- **Wasm components vs core modules.** `componentize_if_necessary` (in `crates/runtime/src/lib.rs`) auto-wraps core modules using the bundled Preview1 adapter (`crates/runtime/src/adapters/wasi_snapshot_preview1.reactor.wasm`). Don't replace that adapter casually — it's pinned to the Wasmtime fork.

## Architecture

The workspace is a layered Wasm execution stack. Top to bottom:

```
src/                 fastedge-run CLI binary: a local HTTP service (`src/http.rs`) and executors
                     (`src/executor/`) for one app, with stub stores, secrets and statistics
crates/runtime/      Wasmtime engine, WasmConfig, Data<T> store state, ProxyLimiter, pooling alloc
crates/reactor/      `bindgen!` of the FastEdge WIT world (host-trait surface for guests)
crates/http-backend/ Outbound HTTP for apps: the statistics trait and wire plumbing every embedder
                     shares, and the direct `Backend` of fastedge-run (the edge's proxy-routed one is not here)
crates/cache/        cache-sync host functions, CacheBackend trait
crates/key-value-store/  KV host functions (Redis-backed when feature `redis` is on)
crates/secret/       Secret variable host functions
crates/utils/        Dictionary host functions
```

### The host-state hub: `runtime::Data<T>`

Every Wasmtime `Store` holds a `Data<T>` (in `crates/runtime/src/lib.rs`). It bundles **every** host capability the guest can call: `WasiCtx` (Preview1 *or* Preview2 — the `Wasi` enum), `WasiHttpCtx`, `WasiNnCtx`, `SecretStore`, `key_value_store::StoreImpl`, `Dictionary`, `Utils`, and `cache::CacheImpl`. `T` is whatever per-request payload the embedder threads through (e.g. `HttpState`). Adding a new host interface means: write the WIT, add a field to `Data<T>`, register it in the linker in `runtime::WasmEngineBuilder`, and set it on the `StoreBuilder` where the embedder makes its executors (`Context::make_executor` in the CLI). `runtime::ContextT` is only the engine and the wasi-nn graph registry; the app's config type is the embedder's (`src/app.rs` here).

### Two parallel WASI worlds

`Data<T>` supports both Preview 1 and Preview 2 via the `Wasi` enum and `WasiVersion`. `preview1_wasi_ctx_mut` / `preview2_wasi_ctx_mut` panic if called against the wrong variant — pick the variant via `StoreBuilder::new(engine, version)`. The CLI selects via the `--wasi-http` flag (Preview 2 path).

### Executor selection

`src/executor/` has two executors, laid out like the edge's HTTP service:
- `HttpExecutor` (`http.rs`) — the FastEdge `gcore:fastedge/http-handler` WIT export (default).
- `WasiHttpExecutor` (`wasi_http.rs`) — standard `wasi:http/incoming-handler`.

`Context::make_executor` picks one at start, as an `Executor` enum that is cloned per request: by the
interface the app exports (`wasi:http/incoming-handler` first, then `gcore:fastedge/http-handler`), or
by `--wasi-http <BOOL>` when given. An app that does not export the chosen interface fails the start.

The edge's HTTP service (app routing, statistics, access log, outbound-request rewriting) is not
in this repository: `fastedge-run` has its own small service for one app. Keep what an app
developer observes — request/response headers, the error statuses below — in line with the edge.

### Internal status codes

5xx responses carry an `X-CDN-Internal-Status` header (3000–3999). The mapping (timeouts vs OOM vs trap kinds) lives in `classify` in `src/http.rs` and as the table in README.md — keep both in sync, and in line with the edge's HTTP service, when changing.

### Plugging in a cache backend

`cache::CacheBackend` is an `async_trait` (`Send + Sync`). `CacheImpl::new(Arc<dyn CacheBackend>)` wraps it for the linker. The CLI ships `MemoryCacheBackend` (`src/cache.rs`) as the default; production embedders supply their own. `NoCacheBackend` returns `AccessDenied` for every op — use it as the deny-by-default fallback.

## Crate features worth knowing

- `runtime`: no metrics, statistics or access-log backend is compiled in, and it does not report app-call outcomes itself — that is the embedder's business. It exposes live-instance counts through the plain atomics in `runtime::instances` (`live` / `flush_peak`), the `StatsVisitor` a store reports into, and `BackendRequest::ext_request_observer`, a per-request callback for a completed outbound wasi-http request.
- `key-value-store`: `redis` enables the Redis-backed implementation. `runtime` already turns this on; if you depend on `key-value-store` from elsewhere, opt in explicitly.
- `cache`: no features yet — backend choice is at runtime via the `Arc<dyn CacheBackend>` injected into `Data<T>`.

## Releasing

GitFlow with `cargo-release` + `git-cliff`. The workflow lives in `release.toml` and `.github/workflows/release.yaml`; bump levels and the full procedure are in README.md. Don't hand-edit `CHANGELOG.md` — `git-cliff` regenerates it via the `pre-release-hook`.
