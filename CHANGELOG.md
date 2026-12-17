## [0.24.1] - 2026-12-17

### 🚀 Features

- *(db)* Gcore:db host — SQL and KV interfaces, Postgres backend (FastEdge #663)
- *(db)* Native PostgreSQL backend for gcore:db/sql (FastEdge #691)
- *(fastedge-run)* Take the app interface from its exports, --wasi-http optional
- *(fastedge-run)* PostgreSQL backend for gcore:db/sql, --dbs NAME=URL

### 🐛 Bug Fixes

- *(fastedge-run)* Enforce --max-duration on apps that never yield
- *(fastedge-run)* Link gcore:db in the CLI service
- *(fastedge-run)* Refuse transaction control behind comments, count returned rows

### 📚 Documentation

- *(fastedge-run)* --max-duration is a deadline from the start of the request

### 🚜 Refactor

- Move http-service out of fastedge-lib, give fastedge-run its own service
- *(fastedge-run)* Separate executors for http-handler and wasi-http
- Split http-backend into the shared interface and the FastEdge implementation
- Move telemetry seams and the outbound-request log out of fastedge-lib
- Move the app config and embedder context traits out of fastedge-lib

### 🧪 Testing

- *(fastedge-run)* Run guest requests through the CLI service on both interfaces

### ⚙️ Miscellaneous Tasks

- *(wit)* Sync subtree with FastEdge-wit main (ed7b72b), drop gcore:db kv
## [0.24.0] - 2026-12-17

### 🚀 Features

- *(secret)* Secret slots in fastedge-run
- *(proxywasm)* Per-app QoS tiers from App::qos, per-tier CPU-busy gates

### 🐛 Bug Fixes

- *(wasi-nn-candle)* Bump candle to 0.11.1 to pull zip >= 9
- *(deps)* Bump wasmtime fork to 48.0.10 and rustls to 0.23.46 in Cargo.lock
- *(proxywasm)* Lenient qos of any type, high threshold below 100, hits per callback
- *(runtime)* Refund host I/O from the expired epoch deadline, not the current epoch
- *(http-backend)* Reject scoped IPv6 hosts, canonicalize backend host match

### ⚙️ Miscellaneous Tasks

- Release
## [0.23.0] - 2026-11-19

### 🚀 Features

- *(cli)* Opt-in forwarding of cache and KV stores to a local storage service
- *(cli)* Stores service wrong-type maps to Error::Other (WRONGTYPE)
- *(cli)* Attach the stores service's seeded KV stores unless already named
- *(cli)* Tag stores service calls with the request's traceparent

### 🐛 Bug Fixes

- *(cli)* Install a tracing subscriber so fastedge-run logs are visible again
- *(cli)* Keep # inside dotenv values; strip one matching quote pair
- *(cli)* Stores service KV errors use the edge's messages (WRONGTYPE, min > max)
- *(cli)* FASTEDGE_VAR_KV_STORE_ dotenv prefix names the store
- *(cli)* Install the traceparent layer only with a stores service, for http spans only
- *(cli)* Dotenv comment after the gap following = gives an empty value

### 📚 Documentation

- *(cli)* Why the stores service opt-in is an environment variable

### ⚙️ Miscellaneous Tasks

- Release
## [0.22.0] - 2026-10-21

### 🚀 Features

- *(stats)* Refactor stats handling to include caller IP and improve data structure
- *(stats)* Revert app_name parameter to new_stats_row
- *(stats)* Add cached read tracking to ReadStats and MeteredStore
- *(metrics)* Consolidate app call metrics into unified `fastedge_calls_total`
- *(proxywasm)* Add cache support with new host functions and cache backend integration
- *(metrics)* Add value cache metrics and improve lifecycle management
- *(kv-cache)* Enhance cache identity management with distinct store_id and metric_label
- *(kv-store)* Improve error handling and retry logic for Redis operations
- *(runtime)* Reduce default cache TTL to 60 seconds
- *(runtime)* Introduce epoch grace mechanism for improved timeout handling
- *(runtime)* Refine app-call error classification with init-phase support
- *(runtime)* Add rebase mechanism for improved stall grace handling
- *(access-log)* Per-request access log shipped via log sender
- *(stats)* Add support for excluding requests from specific User-Agents in stats
- *(runtime)* Upgrade Wasmtime to 48.0.0 and refactor HTTP hooks
- *(runtime)* Add epoch refund for precise HTTP wait time accounting
- *(wasi-nn)* Process-wide graph registry, single-flight loads, in-place model updates
- *(wasi-nn)* Per-graph OpenVINO device properties from app env
- *(wasi-nn-candle)* Implement Candle backend for LLaMA models

### 🐛 Bug Fixes

- *(http-service)* Preserve error chain so wasi-http timeouts return 532
- *(wasi-http)* Improve error handling for response tasks and logging
- *(runtime)* Consolidate timeout condition checks in error handling
- *(http)* Execute HTTP apps on the dedicated wasm runtime
- *(http)* Keep the consolidated timeout condition from fdae7ab
- *(http-backend)* Refuse numeric IPv4 notations in is_public_host

### 🚜 Refactor

- *(metrics)* Extract Prometheus backend from fastedge-lib into server
- *(metrics)* Improve error labeling logic and ensure peak >= live consistency in `runtime::instances`
- *(runtime)* Remove `epoch_grace` module and associated metrics

### ⚙️ Miscellaneous Tasks

- Update Cargo.lock with dependency version bumps and new additions
- *(runtime)* Upgrade Wasmtime to 48.0.2 and update dependency management
- *(dependencies)* Update multiple crate versions in Cargo.lock
- *(http-service)* Allow clippy::double_must_use on HttpExecutor
- Release
## [0.21.0] - 2026-09-01

### 🚀 Features

- *(logging)* Remove Kafka log support and migrate to VictoriaLogs exclusively
- *(logging)* Remove VictoriaLogs feature flag and make support always enabled
- *(memory)* Classify denied memory growth as out-of-memory during instantiation
- *(logging)* Revert Kafka log variant to Log enum
- *(metrics)* Add live/peak gauges for concurrent WASM instances
- *(redis)* Implement connection pooling for Redis backend
- *(kvrocks)* Add pool size limits for RedisStore connections

### 🐛 Bug Fixes

- Filter out cdn-loop header and ensure content-type fallback behavior
- *(hostnames)* Enhance hostname validation to reject loopback and cloud metadata addresses
- *(instances)* Update peak gauge description and logic for accurate scraping
- *(http)* Classify execution errors and update timeout handling
- *(tracing)* Change span type from info to error for better logging
- *(tracing)* Ensure proper span context during async request processing
- Unify timeout handling for elapsed deadlines

### ⚡ Performance

- Selective executor cache invalidation and non-blocking cold starts

### 🚜 Refactor

- *(tests)* Improve readability of assertions in test cases

### ⚙️ Miscellaneous Tasks

- *(dependencies)* Update various crate versions in Cargo.lock
- *(metrics)* Remove redundant tokio metrics, add client/kind labels, fix docs
- Remove FOSSA configuration file
- Release
## [0.20.0] - 2026-07-13

### 🚀 Features

- Add fail-fast Redis connection management with configurable timeouts and extend error metrics
- Increase default cache size to improve performance under high load

### 🚜 Refactor

- Improve Redis error tracing with detailed context and adjust instrumentation annotations

### ⚙️ Miscellaneous Tasks

- Release
## [0.19.0] - 2026-06-30

### 🚀 Features

- Normalize request URI and resolve hostname using x-cdn-real-host header
- Refactor URI normalization to use dedicated function for clarity and maintainability
- Add support for pausing epoch timeout during external HTTP requests

### ⚙️ Miscellaneous Tasks

- Promote reactor wit from submodule to subtree
- Upgrade actions/checkout from v4 to v7 in CI configuration files
- Upgrade actions/checkout from v5 to v7 in CI configuration
- Release
## [0.18.0] - 2026-06-10

### 🚀 Features

- Enhance error logging in WASI HTTP handler
- Improve WasmConfig initialization for performance and memory efficiency

### ⚙️ Miscellaneous Tasks

- Release
## [0.17.1] - 2026-06-04

### 🚀 Features

- Add support for CDN real host self-binding in backend requests
- Update FastEdge header handling for self-binding requests
- Update fastedge_header_hostname to lowercase and add test for spoofed header handling

### ⚙️ Miscellaneous Tasks

- Release
## [0.17.0] - 2026-06-02

### 🚀 Features

- Implement cache purge and purge_prefix methods
- Implement default behavior for purge and purge_prefix methods

### 🐛 Bug Fixes

- Correct prefix matching logic in purge_prefix method

### ⚙️ Miscellaneous Tasks

- Release
- Release
## [0.16.7] - 2026-05-18

### 🐛 Bug Fixes

- Set backend hostname to localhost during build

### ⚙️ Miscellaneous Tasks

- Release
## [0.16.6] - 2026-05-13

### 🚀 Features

- Add support for epoch-based deadline extensions for host I/O
- Enhance epoch deadline handling with credit refunding logic

### 🚜 Refactor

- Improve hostname resolution and clean up imports
- Simplify backend hostname resolution and header handling

### ⚙️ Miscellaneous Tasks

- Release
## [0.16.5] - 2026-05-11

### 🚜 Refactor

- Remove default `ACCESS_CONTROL_ALLOW_ORIGIN` and `CACHE_CONTROL` headers for cleaner response handling

### ⚙️ Miscellaneous Tasks

- Release
## [0.16.4] - 2026-05-11

### 🚜 Refactor

- Remove unused request IDs and streamline request handling
- Improve header handling and tracing consistency

### ⚙️ Miscellaneous Tasks

- Release
## [0.16.3] - 2026-05-11

### 🚜 Refactor

- Switch to `ConnectionManager` for RedisStore

### ⚙️ Miscellaneous Tasks

- Release
## [0.16.2] - 2026-05-06

### 🚀 Features

- Introduce `fastedge_app_id` header support and enhance app resolution logic

### 🚜 Refactor

- Adjust logging levels, rename `FIXME` to `TODO`, and minor code cleanup
- Update `hostname` method to support `ToSmolStr` and enhance test cases
- Reformating all code after switch to 2024 rust edition
- Simplify header propagation logic with `&& let` chains
- Use `SmolStr` for defaulting backend hostname and adjust tracing level to debug

### ⚙️ Miscellaneous Tasks

- Update Rust edition to 2024 and clean up static lifetime annotation
- Release
## [0.16.1] - 2026-05-05

### 🚀 Features

- Add `Fastedge_Header_Hostname` header support and allow `Host` header overrides

### ⚙️ Miscellaneous Tasks

- Release
## [0.16.0] - 2026-05-05

### 🚀 Features

- Redefine HTTP status codes and add internal status header for error responses
- Optimize Wasmtime engine configuration for performance improvements
- Added `cache` crate with README and update dependencies
- Implemented `MemoryCacheBackend` with expiration and basic cache operations

### 🐛 Bug Fixes

- Update `fail_reason` type from `u32` to `i32` in stats for consistency

### 🚜 Refactor

- Change `fail_reason` type from `u32` to `i32`, migrate `MemoryCacheBackend` to use `tokio::Mutex` for async safety
- Remove unused tracing annotations from `CacheImpl` and update `README` for clarity

### ⚙️ Miscellaneous Tasks

- Update dependencies in Cargo.lock and Cargo.toml to latest versions
- Update Wasmtime dependency to use `component-model` feature
- Release
## [0.15.0] - 2026-03-10

### 🚀 Features

- Add support for victoria_log feature with deserialization tests

### 🐛 Bug Fixes

- Update CLI get_store method to search by param instead of name and add tests
- Update Appender trait to include flush_event_datetime method
- Add flush_time field to Logger and update poll_flush method
- Refactor Logger initialization and improve writer pinning
- Remove NullAppender implementation and clear appenders vector

### 📚 Documentation

- Update usage guide for fastedge-run tool with detailed command options and examples

### ⚙️ Miscellaneous Tasks

- Release
## [0.14.0] - 2026-03-04

### 🚀 Features

- Add hostname support to Backend and Builder structs
- Implement multi-writer support in Logger for multiple appenders

### 🐛 Bug Fixes

- Change duration buckets to fastedge request duration metrics
- Remove NullAppender from Logger initialization in http.rs
- Remove NullAppender from Logger initialization in http.rs

### ⚙️ Miscellaneous Tasks

- Update dependencies in Cargo.lock to latest versions
- Release
## [0.13.5] - 2026-01-09

### 🐛 Bug Fixes

- Set default plan_id field in app configuration struct

### ⚙️ Miscellaneous Tasks

- Release
## [0.13.4] - 2026-01-06

### 🚀 Features

- Add stats tracking to HTTP execution context
- Simplify method signatures and improve executor property handling
- Update request ID handling and stats row creation to use SmolStr references
- Add stats tracking and new fields to HTTP state and key-value store
- Refactor dictionary module to utils and implement UserDiagStats trait
- Add external request stats tracking and implement ExtRequestStats trait
- Refactor external request stats handling and update WasiHttpView trait
- Clean up code formatting and improve readability in various modules
- Improve code readability in open function by adjusting formatting
- Remove unnecessary instrumentation from backend_request method

### 🐛 Bug Fixes

- Update unit test handle_request calls to use SmolStr references
- Add public host validation to prevent private host usage
- Add public host validation and extract host function; downgrade package versions to 0.13.0-2
- Update private IP address checks
- Improve readability of error assertions in request tests
- Reduce info logging level to debug for cache addition and request processing
- Change logging level from debug to info for cache addition

### ⚙️ Miscellaneous Tasks

- Update wit hash to reflect latest changes
- Release
- Release
## [0.13.2] - 2025-11-04

### 🐛 Bug Fixes

- Update Redis dependency to version 0.32 and improve error handling in async item retrieval

### ⚙️ Miscellaneous Tasks

- Release
## [0.13.1] - 2025-11-04

### 🐛 Bug Fixes

- Default no value for kv store param
- Update wit path in component bindgen and add submodule configuration

### 🚜 Refactor

- Rename zrange to zrange_by_score for clarity and update return type

### ⚙️ Miscellaneous Tasks

- Release
## [0.13.0] - 2025-10-09

### 🐛 Bug Fixes

- Use_tls for https scheme

### ⚙️ Miscellaneous Tasks

- Release

### 💼 Other

- Proxy-wasm dictionary interface and sdk v0.3.0
## [0.12.1] - 2025-10-03

### 🐛 Bug Fixes

- Replace cuckoo filter with bloom

### ⚙️ Miscellaneous Tasks

- Release
## [0.12.0] - 2025-09-24

### 🐛 Bug Fixes

- Added fossa CI workflow

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.10-rc.2] - 2025-09-18

### 🐛 Bug Fixes

- Make pub new kv store methods and forward sdk to proxywasm changes

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.10-rc.1] - 2025-09-18

### 🚀 Features

- Updating wasmtime to 36.0.0
- Updating key-value store interface
- Adding redis store impl

### 🐛 Bug Fixes

- Formating
- Changing score type to f64
- Formatting

### 🚜 Refactor

- Generic store type

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.9] - 2025-08-29

### 🐛 Bug Fixes

- Use direct backend for fastedge cli
- Compilation errors

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.8] - 2025-06-05

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.7] - 2025-04-25

### 🚀 Features

- Adding WasmConfig builder with max execution_stacks parameter

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.6] - 2025-04-04

### 🐛 Bug Fixes

- Backend request authority

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.5] - 2025-04-03

### 🐛 Bug Fixes

- Mapping store name with db url

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.4] - 2025-04-02

### 🚜 Refactor

- Updating wasmtime to 31.0.0

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.3] - 2025-04-02

### 🐛 Bug Fixes

- Updating wasmtime-wasi-nn to latest candle

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.2] - 2025-04-02

### 🐛 Bug Fixes

- Updating prometheus dependency to fix protobuf licence issue

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.1] - 2025-04-01

### 🐛 Bug Fixes

- Fixing catching close signal on windows platform

### ⚙️ Miscellaneous Tasks

- Release
## [0.11.0] - 2025-04-01

### 🐛 Bug Fixes

- Log backend send error and fixing unit tests
- Fastedge-run handler for terminate signal
- Updated audit-check version
- Disabling cargo audit
- Setting use_tls to false in OutgoingRequestConfig

### 🚜 Refactor

- StatRow structure

### ⚙️ Miscellaneous Tasks

- Release
## [0.10.2] - 2025-02-21

### 🐛 Bug Fixes

- Wasm app logging

### ⚙️ Miscellaneous Tasks

- Release
## [0.10.1] - 2025-02-20

### 🐛 Bug Fixes

- Mixing of http scheme and cloning of InstancePre obj

### ⚙️ Miscellaneous Tasks

- Release
## [0.10.0] - 2025-02-19

### 🚜 Refactor

- Wasmtime update
- Updating wasmtime dependency to 29.0.1

### ⚙️ Miscellaneous Tasks

- Release
## [0.9.4] - 2025-01-21

### 🐛 Bug Fixes

- Use ubuntu-22.04 as runner for cli to avoid glibc not found error
- Change cli tool name to fastedge-run

### ⚙️ Miscellaneous Tasks

- Release
## [0.9.3] - 2025-01-20

### 🐛 Bug Fixes

- Graceful shutdown for http service
- Incorrect stats written for failing wasi-http app
- Shellflip conditional compilation for non unix platform
- Windows compilation for unused variable

### ⚙️ Miscellaneous Tasks

- Release
## [0.9.2] - 2024-12-18

### 🚀 Features

- Adding secret get_effective_at method host implementation

### ⚙️ Miscellaneous Tasks

- Release
## [0.9.1] - 2024-12-06

### 🐛 Bug Fixes

- Remove usage of CI rust cache
- Raise and alert for secret decryption errors
- Set Fastedge_Header_Hostname header for backend

### ⚙️ Miscellaneous Tasks

- Release
## [0.9.0] - 2024-11-22

### 🐛 Bug Fixes

- Process http body chunks
- Adding on_response handler to process the end of body chunks
- Moving unit test to http sub-module

### ⚙️ Miscellaneous Tasks

- Release
## [0.8.1] - 2024-11-11

### ⚙️ Miscellaneous Tasks

- Release
## [0.8.0] - 2024-10-21

### 🚀 Features

- Impl draft secret libs
- Secret common lib implementation

### 🐛 Bug Fixes

- Minor clippy error fix

### ⚙️ Miscellaneous Tasks

- Release
## [0.7.0] - 2024-10-16

### 🚜 Refactor

- Drop async from write_stats method

### ⚙️ Miscellaneous Tasks

- Release
## [0.6.0] - 2024-09-20

### 🐛 Bug Fixes

- Stopping execution of blocking wasm code on timeout
- Formatting and handle wasi-http timeouts

### ⚙️ Miscellaneous Tasks

- Release
## [0.5.7] - 2024-09-12

### 🐛 Bug Fixes

- Adding support for cargo release and auto PR on new release
- Adding release process description
- Formatting check
- Setting prerelease flag for release candidates

### ⚙️ Miscellaneous Tasks

- Release
## [0.5.7-rc.2] - 2024-09-09

### 🐛 Bug Fixes

- Release pipeline

### ⚙️ Miscellaneous Tasks

- Release
## [0.5.7-rc.1] - 2024-09-09

### 🚀 Features

- Refactored ExecutorCache trait
- Fix version to Preview2
- Adding request duration and wasm memory used metrics

### 🐛 Bug Fixes

- Set by default total core instance
- Adding requestor field for wasi-http
- Request duration metric
- Change wasm memory usage metric type
- Print execution error and set proper process status code on error
- Change release pipeline
- Adding cargo realease settings

### ⚙️ Miscellaneous Tasks

- Release
## [0.5.2-3] - 2024-08-05

### 🐛 Bug Fixes

- Add os target
## [0.5.2-2] - 2024-08-05

### 🐛 Bug Fixes

- Add os target
## [0.5.2-1] - 2024-08-05

### 🐛 Bug Fixes

- Simplify tag creation and trigger release on push tag
## [0.5.2] - 2024-08-05

### 🐛 Bug Fixes

- Add server_name as local request authority and remove default http/https port
- Parsing envs and headers arg
- Changed hyper::Error to anyhow::Error
- Adding tag creation
- Adding tag creation
- Adding tag creation
- Adding tag creation
- Adding tag creation
- Adding tag creation
- Adding tag creation
- Drop windows from package list
- Release tag name
- Simplify tag creation and trigger release on push tag
## [0.5.0] - 2024-07-30

### 🚀 Features

- Adding support for graceful shutdown
- Adding cli support for wasi-http
- Update hyper deps to 1.4
- Add support for WASI HTTP interface
- Write request_id to clickhouse stats

### 🐛 Bug Fixes

- Remove unusual reference
- Add uri missing schema part
## [0.4.1] - 2024-06-26

### 🚀 Features

- Return custom error codes for internal fastedge errors
- Adding region field to stats and minor string fields perf optimisations

### 🐛 Bug Fixes

- Set by default 60s for max_duration cli parameter
- Add alloc fixture for unit tests
- Add alloc fixture for unit tests
- Adding app lookup by id trait
- Comment code coverage step
- Refactoring stats and metric sub modules
- Fix github pipeline
- Fix github release pipeline
- Add pipeline caching
- Add pipeline caching
- Release pipeline
- Release pipeline
- Make tls as optional http-service feature
- Small app log improvements

### ⚙️ Miscellaneous Tasks

- Release
## [0.3.7] - 2024-05-15

### 🚀 Features

- Adding matrix release for different platforms

### 🐛 Bug Fixes

- Clippy warning and new release flow
- Clippy warning and new release flow
- Clippy warning and new release flow
