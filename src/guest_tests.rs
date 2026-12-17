//! Requests run through the service of fastedge-run and a real guest, on both app interfaces.
//!
//! The guests are built from `fixtures/` (see its README) and committed under `src/fixtures/`.

use crate::app::App;
use crate::cache::MemoryCacheBackend;
use crate::context::Context;
use crate::http::HttpService;
use bytes::Bytes;
use http::{HeaderMap, Request, Response, StatusCode};
use http_backend::Backend;
use http_body_util::{BodyExt, Empty, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_tls::HttpsConnector;
use hyper_util::rt::TokioIo;
use runtime::service::ServiceBuilder;
use runtime::{CachedGraphRegistry, WasmConfig};
use smol_str::SmolStr;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use wasmtime::Engine;

static HTTP_HANDLER_APP: &[u8] = include_bytes!("fixtures/http_handler_app.wasm");
static WASI_HTTP_APP: &[u8] = include_bytes!("fixtures/wasi_http_app.wasm");

/// The interface of the guest under test, and so the executor that runs it.
#[derive(Clone, Copy, Debug)]
enum Interface {
    HttpHandler,
    WasiHttp,
}

impl Interface {
    /// What the guest of this interface puts in its `x-fixture` response header.
    fn name(self) -> &'static str {
        match self {
            Interface::HttpHandler => "http-handler",
            Interface::WasiHttp => "wasi-http",
        }
    }
}

fn pairs(pairs: &[(&str, &str)]) -> HashMap<SmolStr, SmolStr> {
    pairs
        .iter()
        .map(|(name, value)| (SmolStr::new(name), SmolStr::new(value)))
        .collect()
}

/// The service as `main` builds it, for the guest of `interface`; `configure` plays the
/// command line. Without `--wasi-http`, so the interface is the one the guest exports.
fn service(interface: Interface, configure: impl FnOnce(&mut Context)) -> HttpService {
    try_service(interface, configure).expect("service")
}

fn try_service(
    interface: Interface,
    configure: impl FnOnce(&mut Context),
) -> anyhow::Result<HttpService> {
    let engine = Engine::new(&WasmConfig::default()).expect("engine");
    let mut context = Context {
        headers: HashMap::new(),
        engine,
        app: App {
            max_duration: 100,
            mem_limit: 64 << 20,
            env: HashMap::new(),
            rsp_headers: HashMap::new(),
            secrets: vec![],
            kv_stores: vec![],
        },
        backend: Backend::new(HttpsConnector::new(), vec![]),
        wasm_bytes: match interface {
            Interface::HttpHandler => HTTP_HANDLER_APP.into(),
            Interface::WasiHttp => WASI_HTTP_APP.into(),
        },
        wasi_http: None,
        cache_backend: Arc::new(MemoryCacheBackend::new()),
        sql_backends: vec![],
        stores_service: None,
        graph_registry: CachedGraphRegistry::new(),
    };
    configure(&mut context);
    ServiceBuilder::new(context).build()
}

/// The error of a service that must not start.
fn start_error(interface: Interface, wasi_http: bool) -> String {
    match try_service(interface, |context| context.wasi_http = Some(wasi_http)) {
        Ok(_) => panic!("the service started"),
        Err(error) => format!("{error:#}"),
    }
}

#[tokio::test]
async fn wasi_http_flag_matching_the_app_starts() {
    try_service(Interface::WasiHttp, |c| c.wasi_http = Some(true)).expect("wasi-http");
    try_service(Interface::HttpHandler, |c| c.wasi_http = Some(false)).expect("http-handler");
}

#[tokio::test]
async fn wasi_http_flag_on_an_http_handler_app_fails_the_start() {
    let error = start_error(Interface::HttpHandler, true);
    assert!(error.contains("wasi:http/incoming-handler"), "{error}");
}

#[tokio::test]
async fn http_handler_flag_on_a_wasi_http_app_fails_the_start() {
    let error = start_error(Interface::WasiHttp, false);
    assert!(error.contains("gcore:fastedge/http-handler"), "{error}");
}

fn get(path: &str, headers: &[(&str, &str)]) -> Request<Empty<Bytes>> {
    let builder = headers
        .iter()
        .fold(Request::get(path), |builder, (name, value)| {
            builder.header(*name, *value)
        });
    builder.body(Empty::new()).expect("request")
}

/// Status, headers and body of the service's answer to `request`.
async fn call(
    service: &HttpService,
    request: Request<Empty<Bytes>>,
) -> (StatusCode, HeaderMap, String) {
    let response = service.handle(request).await.expect("response");
    let (parts, body) = response.into_parts();
    let body = body.collect().await.expect("response body").to_bytes();
    let body = String::from_utf8_lossy(&body).into_owned();
    (parts.status, parts.headers, body)
}

/// A local origin answering every request with 203 `from origin`. Returns its address and
/// the headers of the requests it got.
async fn origin() -> (String, Arc<Mutex<Vec<HeaderMap>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address").to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let requests = requests.clone();
            tokio::spawn(async move {
                let handler = service_fn(move |request: Request<hyper::body::Incoming>| {
                    requests.lock().unwrap().push(request.headers().clone());
                    async move {
                        Response::builder()
                            .status(203)
                            .body(Full::new(Bytes::from_static(b"from origin")))
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), handler)
                    .await;
            });
        }
    });
    (address, seen)
}

/// What the app sees of a request, and what the service adds to its answer.
async fn headers_reach_the_app_and_the_response(interface: Interface) {
    let service = service(interface, |context| {
        context.headers = pairs(&[("server_name", "test.localhost"), ("x-configured", "yes")]);
        context.app.rsp_headers = pairs(&[("x-rsp", "added"), ("x-empty", "")]);
    });

    let (status, headers, body) = call(&service, get("/headers", &[("x-client", "1")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers["x-fixture"], interface.name());
    // `--headers` and the client's own headers reach the app.
    assert!(body.contains("server_name: test.localhost\n"), "{body}");
    assert!(body.contains("x-configured: yes\n"), "{body}");
    assert!(body.contains("x-client: 1\n"), "{body}");
    // A request without a traceparent gets one.
    assert!(body.contains("traceparent: 00-"), "{body}");
    // `--rsp-headers` are added to the app's response, empty ones left out.
    assert_eq!(headers["x-rsp"], "added");
    assert!(!headers.contains_key("x-empty"));

    // The client's traceparent is the one the app sees.
    let traceparent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let request = get("/headers", &[("traceparent", traceparent)]);
    let (_, _, body) = call(&service, request).await;
    assert!(
        body.contains(&format!("traceparent: {traceparent}\n")),
        "{body}"
    );
}

#[tokio::test]
async fn http_handler_headers_reach_the_app_and_the_response() {
    headers_reach_the_app_and_the_response(Interface::HttpHandler).await;
}

#[tokio::test]
async fn wasi_http_headers_reach_the_app_and_the_response() {
    headers_reach_the_app_and_the_response(Interface::WasiHttp).await;
}

/// An app still waiting when its time is up is answered for with 532, and `--rsp-headers`
/// are on that answer too.
async fn timeout_is_a_532(interface: Interface) {
    let service = service(interface, |context| {
        context.app.rsp_headers = pairs(&[("x-rsp", "added")]);
    });

    let (status, headers, body) = call(&service, get("/sleep", &[])).await;
    assert_eq!(status.as_u16(), 532, "{body}");
    assert_eq!(headers["x-cdn-internal-status"], "3011");
    assert_eq!(body, "fastedge: Execution timeout");
    assert_eq!(headers["x-rsp"], "added");
}

// The clock is paused, so the wait for the budget (plus the 30 s the runtime allows for host
// calls) takes no time: tokio moves it on once the guest sleeps.
#[tokio::test(start_paused = true)]
async fn http_handler_timeout_is_a_532() {
    timeout_is_a_532(Interface::HttpHandler).await;
}

#[tokio::test(start_paused = true)]
async fn wasi_http_timeout_is_a_532() {
    timeout_is_a_532(Interface::WasiHttp).await;
}

/// An app that spins without ever calling the host is stopped when its time is up: the epoch
/// ticker of the service is what ends it.
async fn busy_loop_is_a_532(interface: Interface) {
    // 5 ticks: 50 ms.
    let service = service(interface, |context| context.app.max_duration = 5);

    let (status, headers, body) = call(&service, get("/loop", &[])).await;
    assert_eq!(status.as_u16(), 532, "{body}");
    assert_eq!(headers["x-cdn-internal-status"], "3010");
    assert_eq!(body, "fastedge: Execution timeout");
}

#[tokio::test]
async fn http_handler_busy_loop_is_a_532() {
    busy_loop_is_a_532(Interface::HttpHandler).await;
}

#[tokio::test]
async fn wasi_http_busy_loop_is_a_532() {
    busy_loop_is_a_532(Interface::WasiHttp).await;
}

/// An app that outgrows `--mem-limit` is answered for with 531.
async fn out_of_memory_is_a_531(interface: Interface) {
    let service = service(interface, |context| context.app.mem_limit = 16 << 20);

    let (status, headers, body) = call(&service, get("/alloc", &[])).await;
    assert_eq!(status.as_u16(), 531, "{body}");
    assert_eq!(headers["x-cdn-internal-status"], "3020");
    assert_eq!(body, "fastedge: Out of memory");

    // The next request gets a fresh instance.
    let (status, _, body) = call(&service, get("/", &[])).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "ok"));
}

#[tokio::test]
async fn http_handler_out_of_memory_is_a_531() {
    out_of_memory_is_a_531(Interface::HttpHandler).await;
}

#[tokio::test]
async fn wasi_http_out_of_memory_is_a_531() {
    out_of_memory_is_a_531(Interface::WasiHttp).await;
}

/// An outbound request of the app goes to the host it names, and its answer comes back.
async fn fetch_reaches_the_origin(interface: Interface) -> HeaderMap {
    let (address, seen) = origin().await;
    let service = service(interface, |context| {
        let propagate = vec!["x-trace".parse().unwrap(), "x-both".parse().unwrap()];
        context.backend = Backend::new(HttpsConnector::new(), propagate);
    });

    let url = format!("http://{address}/path");
    let request = get(
        "/fetch",
        &[
            ("x-fetch-url", &url),
            ("x-trace", "inbound"),
            ("x-both", "from-inbound"),
            ("x-private", "not propagated"),
        ],
    );
    let (status, headers, body) = call(&service, request).await;
    assert_eq!((status.as_u16(), body.as_str()), (203, "from origin"));
    assert_eq!(headers["x-fixture"], interface.name());

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "one outbound request");
    let outbound = seen[0].clone();
    assert_eq!(outbound["host"], address.as_str());
    assert_eq!(outbound["x-from-app"], "1");
    assert_eq!(outbound["x-both"], "from-app", "the app's own header wins");
    assert!(!outbound.contains_key("x-private"));
    outbound
}

/// `--propagate-header` names inbound headers the app's `http-client` requests inherit.
#[tokio::test]
async fn http_handler_fetch_reaches_the_origin() {
    let outbound = fetch_reaches_the_origin(Interface::HttpHandler).await;
    assert_eq!(outbound["x-trace"], "inbound");
}

/// A `wasi:http` outbound request leaves exactly as the app made it.
#[tokio::test]
async fn wasi_http_fetch_reaches_the_origin() {
    let outbound = fetch_reaches_the_origin(Interface::WasiHttp).await;
    assert!(!outbound.contains_key("x-trace"));
}
