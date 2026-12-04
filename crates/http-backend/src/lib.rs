pub mod access_log;
pub mod stats;

use crate::access_log::{ExtRequestLog, ExtRequestLogHandle};
use smol_str::{SmolStr, ToSmolStr};
use std::fmt::Debug;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Error, Result, anyhow};
use http::{HeaderMap, HeaderName, Uri, header, uri::Scheme};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::rt::ReadBufCursor;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::{Connect, HttpConnector};
use hyper_util::rt::TokioExecutor;
use pin_project::pin_project;
use tokio::net::TcpStream;
use tower_service::Service;
use tracing::{debug, trace, warn};

use crate::stats::{ExtRequestStats, ExtStatsTimer};
use reactor::gcore::fastedge::http::Headers;
use reactor::gcore::fastedge::{
    http::{Error as HttpError, Method, Request, Response},
    http_client::Host,
};

type HeaderNameList = Vec<HeaderName>;

pub const SERVER_NAME_HEADER: &str = "server_name";

/// Maximum size of an HTTP body FastEdge buffers in host memory.
pub const MAX_BUFFERED_BODY_BYTES: usize = 1024 * 1024;

/// Collect a body while enforcing the shared FastEdge buffering limit.
///
/// The limit is applied to bytes actually yielded by the body, so it also
/// covers chunked responses and peers that omit or lie about Content-Length.
pub async fn collect_limited_body<B>(
    body: B,
) -> Result<http_body_util::Collected<B::Data>, Box<dyn std::error::Error + Send + Sync>>
where
    B: hyper::body::Body,
    B::Data: bytes::Buf,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    Limited::new(body, MAX_BUFFERED_BODY_BYTES).collect().await
}

// Header names used by FastEdge routing — single source of truth so a typo
// can't slip in at one of the several push/filter sites that reference them.
const FASTEDGE_HOSTNAME: &str = "fastedge-hostname";
const FASTEDGE_SCHEME: &str = "fastedge-scheme";
// Lowercase form so it matches the lowercased key used in the inbound-header
// filter below; HTTP header names are case-insensitive on the wire.
const FASTEDGE_HEADER_HOSTNAME: &str = "fastedge_header_hostname";
const HOST_HEADER: &str = "host";
const CONTENT_LENGTH_HEADER: &str = "content-length";
const TRANSFER_ENCODING_HEADER: &str = "transfer-encoding";
const CDN_LOOP_HEADER: &str = "cdn-loop";
const FASTEDGE_APP_ID: &str = "fastedge-app-id";

// Default scheme used when an outbound URL doesn't specify one.
const DEFAULT_SCHEME: &str = "http";

// Loopback hostname injected into `fastedge-hostname` when self-binding the
// outbound call back to the app itself.
const SELF_BINDING_HOST: &str = "127.0.0.1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendStrategy {
    Direct,
    FastEdge,
}

#[pin_project]
pub struct Connection {
    #[pin]
    inner: TcpStream,
}

/// A custom Hyper client connector, which is needed to override Hyper's default behavior of
/// connecting to host specified by the request's URI; we instead want to connect to the host
/// specified by our backend configuration, regardless of what the URI says.
#[derive(Clone)]
pub struct FastEdgeConnector {
    inner: HttpConnector,
    backend: Uri,
}

#[derive(Clone)]
pub struct Backend<C> {
    pub client: Client<C, Full<Bytes>>,
    uri: Uri,
    propagate_headers: HeaderMap,
    propagate_header_names: HeaderNameList,
    max_sub_requests: usize,
    pub strategy: BackendStrategy,
    ext_http_stats: Option<Arc<dyn ExtRequestStats>>,
    hostname: Option<SmolStr>,
    /// Counter shared with the wasmtime Store: each outbound HTTP call
    /// deposits its elapsed wall-clock time (ms) here so the epoch
    /// deadline callback can refund those ticks to the guest.
    epoch_pause_ms: Arc<AtomicU64>,
    epoch_exclude_http_wait: bool,
    cdn_real_host: Option<SmolStr>,
    app_id: Option<u64>,
    /// Sink for the per-outbound-request access log. Baked into the backend
    /// template by the embedder; `None` disables outbound-request logging.
    ext_http_log: Option<Arc<dyn ExtRequestLog>>,
    /// W3C `traceparent` of the inbound request, set per request so each
    /// outbound record can be correlated back to it.
    traceparent: Option<SmolStr>,
}

pub struct Builder {
    uri: Uri,
    hostname: Option<SmolStr>,
    propagate_header_names: HeaderNameList,
    max_sub_requests: usize,
    strategy: BackendStrategy,
}

impl Builder {
    pub fn uri(&mut self, uri: Uri) -> &mut Self {
        self.uri = uri;
        self
    }

    pub fn hostname(&mut self, hostname: impl ToSmolStr) -> &mut Self {
        self.hostname = Some(hostname.to_smolstr());
        self
    }

    pub fn propagate_headers_names(&mut self, propagate: HeaderNameList) -> &mut Self {
        self.propagate_header_names = propagate;
        self
    }
    pub fn max_sub_requests(&mut self, max_sub_requests: usize) -> &mut Self {
        self.max_sub_requests = max_sub_requests;
        self
    }

    pub fn build<C>(&self, connector: C) -> Backend<C>
    where
        C: Connect + Clone,
    {
        let client = Client::builder(TokioExecutor::new())
            .set_host(false)
            .pool_idle_timeout(Duration::from_secs(30))
            .build(connector);

        Backend {
            client,
            uri: self.uri.to_owned(),
            propagate_headers: HeaderMap::new(),
            propagate_header_names: self.propagate_header_names.clone(),
            max_sub_requests: self.max_sub_requests,
            strategy: self.strategy,
            ext_http_stats: None,
            hostname: self.hostname.clone(),
            epoch_pause_ms: Arc::new(AtomicU64::new(0)),
            epoch_exclude_http_wait: false,
            cdn_real_host: None,
            app_id: None,
            ext_http_log: None,
            traceparent: None,
        }
    }
}

impl<C> Backend<C> {
    pub fn builder(strategy: BackendStrategy) -> Builder {
        Builder {
            uri: Uri::default(),
            hostname: None,
            propagate_header_names: vec![],
            max_sub_requests: usize::MAX,
            strategy,
        }
    }

    pub fn uri(&self) -> Uri {
        self.uri.to_owned()
    }

    pub fn hostname(&self) -> Option<SmolStr> {
        self.hostname.clone()
    }

    pub fn set_cdn_real_host(&mut self, cdn_real_host: SmolStr) {
        self.cdn_real_host = Some(cdn_real_host);
    }

    pub fn cdn_real_host(&self) -> Option<SmolStr> {
        self.cdn_real_host.clone()
    }

    pub fn set_app_id(&mut self, app_id: u64) {
        self.app_id = Some(app_id);
    }

    pub fn app_id(&self) -> Option<u64> {
        self.app_id
    }

    /// Set the outbound-request access-log sink (baked into the template once).
    pub fn set_ext_http_log(&mut self, log: Arc<dyn ExtRequestLog>) {
        self.ext_http_log = Some(log);
    }

    /// Set the inbound `traceparent` used to correlate outbound records.
    pub fn set_traceparent(&mut self, traceparent: SmolStr) {
        self.traceparent = Some(traceparent);
    }

    /// Snapshot the outbound-request log sink + correlation context into a
    /// cloneable handle, for logging from a context where `self` is not
    /// available (e.g. the WASI-HTTP spawned send task). `None` when no sink or
    /// `traceparent` is set.
    pub fn ext_request_log_handle(&self) -> Option<ExtRequestLogHandle> {
        match (self.ext_http_log.as_ref(), self.traceparent.as_ref()) {
            (Some(log), Some(traceparent)) => Some(ExtRequestLogHandle::new(
                log.clone(),
                traceparent.clone(),
                self.app_id.unwrap_or(0),
            )),
            _ => None,
        }
    }

    /// Emit one access-log record for a completed outbound request. No-op when
    /// no sink or no `traceparent` is set. `status` is `0` on failure.
    pub fn log_ext_request(
        &self,
        app_id: u64,
        method: &str,
        uri: &str,
        status: u16,
        elapsed: Duration,
    ) {
        if let (Some(log), Some(traceparent)) =
            (self.ext_http_log.as_ref(), self.traceparent.as_ref())
        {
            log.log_ext_request(traceparent, app_id, method, uri, status, elapsed);
        }
    }

    /// Set external request stats
    pub fn set_ext_http_stats(&mut self, stats: Arc<dyn ExtRequestStats>) {
        self.ext_http_stats.replace(stats);
    }

    /// Share the epoch-pause counter with the Store so that outbound HTTP
    /// time can be excluded from the guest's execution-time budget.
    pub fn set_epoch_pause_ms(&mut self, counter: Arc<AtomicU64>) {
        self.epoch_pause_ms = counter;
    }

    pub fn epoch_exclude_http_wait(&mut self, enabled: bool) {
        self.epoch_exclude_http_wait = enabled;
    }

    pub fn propagate_header_names(&self) -> HeaderNameList {
        self.propagate_header_names.clone()
    }

    /// Propagate filtered headers from original requests
    pub fn propagate_headers(&mut self, headers: HeaderMap) -> Result<()> {
        self.propagate_headers.clear();

        if self.strategy == BackendStrategy::FastEdge
            && let Some(ref hostname) = self.hostname
        {
            self.propagate_headers
                .insert(header::HOST, hostname.parse()?);
        }
        let headers = headers.into_iter().filter(|(k, _)| {
            if let Some(name) = k {
                self.propagate_header_names.contains(name)
            } else {
                false
            }
        });
        self.propagate_headers.extend(headers);

        Ok(())
    }

    fn propagate_headers_vec(&self) -> Vec<(String, String)> {
        self.propagate_headers
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.to_string(), v.to_string())))
            .collect::<Vec<(String, String)>>()
    }

    fn make_request(&self, req: Request) -> Result<http::Request<Full<Bytes>>> {
        trace!("strategy: {:?}", self.strategy);

        let builder = match self.strategy {
            BackendStrategy::Direct => {
                let mut headers = req.headers.into_iter().collect::<Vec<(String, String)>>();
                for (k, v) in self.propagate_headers_vec() {
                    if !headers
                        .iter()
                        .any(|(existing, _)| existing.eq_ignore_ascii_case(&k))
                    {
                        headers.push((k, v));
                    }
                }
                // CLI has to set Host header from URL, if it is not set already by the request
                if !headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case(header::HOST.as_str()))
                    && let Ok(uri) = req.uri.parse::<Uri>()
                    && let Some(host) = uri.authority().map(|a| {
                        if let Some(port) = a.port() {
                            format!("{}:{}", a.host(), port)
                        } else {
                            a.host().to_string()
                        }
                    })
                {
                    headers.push((header::HOST.as_str().to_string(), host))
                }

                let builder = http::Request::builder().uri(req.uri);

                let builder = match req.method {
                    Method::Get => builder.method(http::Method::GET),
                    Method::Post => builder.method(http::Method::POST),
                    Method::Put => builder.method(http::Method::PUT),
                    Method::Delete => builder.method(http::Method::DELETE),
                    Method::Head => builder.method(http::Method::HEAD),
                    Method::Patch => builder.method(http::Method::PATCH),
                    Method::Options => builder.method(http::Method::OPTIONS),
                };
                headers
                    .into_iter()
                    .fold(builder, |builder, (k, v)| builder.header(k, v))
            }
            BackendStrategy::FastEdge => {
                let original_url = req.uri.parse::<Uri>()?;
                trace!("send request original url: {:?}", original_url);
                let original_host = original_url.authority().map(|a| {
                    if let Some(port) = a.port() {
                        format!("{}:{}", a.host(), port)
                    } else {
                        a.host().to_string()
                    }
                });
                let request_host_header = req.headers.iter().find_map(|(k, v)| {
                    if k.eq_ignore_ascii_case("host") {
                        Some(v.to_owned())
                    } else {
                        None
                    }
                });

                let original_host = original_host
                    .or_else(|| request_host_header.clone())
                    .unwrap_or_default();

                anyhow::ensure!(
                    is_public_host(&original_host),
                    "private host not allowed: {}",
                    original_host
                );

                if let Some(ref backend) = self.hostname {
                    anyhow::ensure!(
                        !is_backend_host(&original_host, backend.as_str()),
                        "direct access to backend resource is not allowed: {}",
                        original_host
                    );
                }

                // When the outbound call targets the CDN "real host" (the host of the
                // original end-user request, carried in the `X-Cdn-Real-Host` header) on a
                // default port, the backend resource is the app itself. In that case route
                // the request back to `localhost`, expose the real host via
                // `Fastedge_Header_Hostname`, and ignore any `Host` header the app set.
                let self_binding = self
                    .cdn_real_host
                    .as_ref()
                    .zip(original_url.host())
                    .is_some_and(|(cdn_real_host, url_host)| {
                        let port_ok =
                            matches!(original_url.port_u16(), None | Some(80) | Some(443));
                        port_ok && cdn_real_host.eq_ignore_ascii_case(url_host)
                    });

                // filter headers
                let mut headers = req
                    .headers
                    .into_iter()
                    .map(|(k, v)| (k.to_lowercase(), v))
                    .filter(|(k, _)| {
                        !matches!(
                            k.as_str(),
                            HOST_HEADER
                                | CONTENT_LENGTH_HEADER
                                | TRANSFER_ENCODING_HEADER
                                | CDN_LOOP_HEADER
                        )
                    })
                    // Block all internal headers with the `fastedge` prefix so
                    // guest modules cannot spoof routing/internal metadata.
                    .filter(|(k, _)| !is_fastedge_internal_header(k))
                    .collect::<Vec<(String, String)>>();

                if self_binding {
                    // URL host is guaranteed present here (checked above).
                    let url_host = original_url.host().unwrap_or_default().to_string();
                    headers.push((FASTEDGE_HOSTNAME.to_string(), SELF_BINDING_HOST.to_string()));
                    headers.push((
                        FASTEDGE_SCHEME.to_string(),
                        original_url
                            .scheme_str()
                            .unwrap_or(DEFAULT_SCHEME)
                            .to_string(),
                    ));
                    headers.push((FASTEDGE_HEADER_HOSTNAME.to_string(), url_host));
                } else {
                    headers.push((FASTEDGE_HOSTNAME.to_string(), original_host));
                    headers.push((
                        FASTEDGE_SCHEME.to_string(),
                        original_url
                            .scheme_str()
                            .unwrap_or(DEFAULT_SCHEME)
                            .to_string(),
                    ));
                    //When HTTP app sets Host header, Fastegde needs to set Fastedge_Header_Hostname header for BE.
                    if let Some(request_host_header) = request_host_header {
                        headers.push((FASTEDGE_HEADER_HOSTNAME.to_string(), request_host_header));
                    }
                }
                for (k, v) in self.propagate_headers_vec() {
                    if !headers
                        .iter()
                        .any(|(existing, _)| existing.eq_ignore_ascii_case(&k))
                    {
                        headers.push((k, v));
                    }
                }

                // Inject the application identifier so the backend can
                // correlate the request with the originating FastEdge app.
                if let Some(app_id) = self.app_id {
                    headers.push((FASTEDGE_APP_ID.to_string(), app_id.to_string()));
                }

                let host = canonical_host_name(&headers, &original_url)?;
                let url = canonical_url(&original_url, &host, self.uri.path())?;

                let builder = http::Request::builder().uri(url);

                let builder = match req.method {
                    Method::Get => builder.method(http::Method::GET),
                    Method::Post => builder.method(http::Method::POST),
                    Method::Put => builder.method(http::Method::PUT),
                    Method::Delete => builder.method(http::Method::DELETE),
                    Method::Head => builder.method(http::Method::HEAD),
                    Method::Patch => builder.method(http::Method::PATCH),
                    Method::Options => builder.method(http::Method::OPTIONS),
                };
                headers
                    .into_iter()
                    .fold(builder, |builder, (k, v)| builder.header(k, v))
            }
        };
        debug!("request builder: {:?}", builder);
        let body = req.body.unwrap_or_default();
        Ok(builder.body(Full::new(Bytes::from(body)))?)
    }
}

impl<C> Host for Backend<C>
where
    C: Connect + Clone + Send + Sync + 'static,
{
    async fn send_request(&mut self, req: Request) -> Result<Response, HttpError> {
        // check the limit of sub requests
        if self.max_sub_requests == 0 {
            return Err(HttpError::TooManyRequests);
        } else {
            self.max_sub_requests -= 1;
        }

        // Capture the outbound method/target for the access-log record before
        // `make_request` consumes the request.
        let log_method = method_str(&req.method);
        let log_uri = req.uri.to_smolstr();

        let request = self.make_request(req).map_err(|error| {
            warn!(cause=?error, "making request to backend");
            HttpError::RequestError
        })?;

        // start external request stats timer
        let _stats_timer = self
            .ext_http_stats
            .as_ref()
            .map(|s| ExtStatsTimer::new(s.clone()));

        // Time the network I/O so we can refund the equivalent epoch ticks
        // to the guest. Both the request send and the body read count.
        let started = Instant::now();
        let result = async {
            let res = self.client.request(request).await.map_err(|error| {
                warn!(cause=?error, "sending request to backend");
                HttpError::RequestError
            })?;

            let status = res.status().as_u16();
            let (parts, body) = res.into_parts();
            let headers = if !parts.headers.is_empty() {
                Some(
                    parts
                        .headers
                        .iter()
                        .filter_map(|(name, value)| match value.to_str() {
                            Ok(value) => Some((name.to_string(), value.to_string())),
                            Err(error) => {
                                warn!(cause=?error, "invalid value: {:?}", value);
                                None
                            }
                        })
                        .collect::<Vec<(String, String)>>(),
                )
            } else {
                None
            };

            let body_bytes = collect_limited_body(body)
                .await
                .map_err(|error| {
                    if error
                        .downcast_ref::<http_body_util::LengthLimitError>()
                        .is_some()
                    {
                        warn!(
                            limit_bytes = MAX_BUFFERED_BODY_BYTES,
                            "backend response body exceeds limit"
                        );
                    } else {
                        warn!(cause=?error, "receiving body from backend");
                    }
                    HttpError::RequestError
                })?
                .to_bytes();
            let body = Some(body_bytes.to_vec());

            trace!(?status, ?headers, len = body_bytes.len(), "reply");

            Ok::<_, HttpError>(Response {
                status,
                headers,
                body,
            })
        }
        .await;
        let elapsed = started.elapsed();
        if self.epoch_exclude_http_wait {
            self.epoch_pause_ms
                .fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
        }

        // Emit one access-log record for this outbound request. Failures before a
        // response (connection error / timeout) are logged with status 0.
        let status = match &result {
            Ok(response) => response.status,
            Err(_) => 0,
        };
        self.log_ext_request(
            self.app_id.unwrap_or(0),
            &log_method,
            &log_uri,
            status,
            elapsed,
        );
        result
    }
}

/// Stable string label for a guest [`Method`], for the access log.
fn method_str(method: &Method) -> SmolStr {
    match method {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Put => "PUT",
        Method::Delete => "DELETE",
        Method::Head => "HEAD",
        Method::Patch => "PATCH",
        Method::Options => "OPTIONS",
    }
    .into()
}

// extract canonical host name
fn canonical_host_name(headers: &Headers, original_uri: &Uri) -> Result<String> {
    let host = headers.iter().find_map(|(k, v)| {
        if k.eq_ignore_ascii_case("host") {
            Some(v.to_owned())
        } else {
            None
        }
    });
    host.or_else(|| original_uri.host().map(|h| h.to_string()))
        .ok_or(anyhow!("Could determine a Host header"))
}

// make canonical uri for backend
fn canonical_url(original_url: &Uri, canonical_host: &str, backend_path: &str) -> Result<Uri> {
    let original_path_and_query = original_url.path_and_query().map(|p| p.as_str());
    let mut canonical_path = String::new();
    let canonical_uri = Uri::builder().scheme(Scheme::HTTP);

    // We get the authority from the canonical host. In some cases that might actually come
    // from the `original_uri`, but usually it's from an explicit `Host` header.
    let canonical_uri = canonical_uri.authority(canonical_host);

    // The path begins with the "path prefix" present in the backend's URI. This is often just
    // an empty path or `/`.
    canonical_path.push_str(backend_path);
    if !canonical_path.ends_with('/') {
        canonical_path.push('/');
    }

    // Finally we incorporate the requested path, taking care not to introduce extra `/`
    // separators when gluing things together.
    if let Some(original_path_and_query) = original_path_and_query {
        if let Some(stripped) = original_path_and_query.strip_prefix('/') {
            canonical_path.push_str(stripped)
        } else {
            canonical_path.push_str(original_path_and_query)
        }
    }

    canonical_uri
        .path_and_query(canonical_path)
        .build()
        .map_err(Error::msg)
}

impl FastEdgeConnector {
    pub fn new(backend: Uri) -> Self {
        let mut inner = HttpConnector::new();
        inner.enforce_http(false);

        Self { inner, backend }
    }
}

impl Service<Uri> for FastEdgeConnector {
    type Response = Connection;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future =
        Pin<Box<dyn Future<Output = std::result::Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, _req: Uri) -> Self::Future {
        trace!("connecting to: {}", self.backend);
        let connect_fut = self.inner.call(self.backend.clone());
        Box::pin(async move {
            let conn = connect_fut
                .await
                .map(|inner| Connection {
                    inner: inner.into_inner(),
                })
                .map_err(Box::new)?;
            Ok(conn)
        })
    }
}

impl hyper::rt::Read for Connection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: ReadBufCursor<'_>,
    ) -> Poll<std::result::Result<(), std::io::Error>> {
        let n = unsafe {
            let mut tbuf = tokio::io::ReadBuf::uninit(buf.as_mut());
            match tokio::io::AsyncRead::poll_read(self.project().inner, cx, &mut tbuf) {
                Poll::Ready(Ok(())) => tbuf.filled().len(),
                other => return other,
            }
        };

        unsafe {
            buf.advance(n);
        }
        Poll::Ready(Ok(()))
    }
}

impl hyper::rt::Write for Connection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::result::Result<usize, std::io::Error>> {
        tokio::io::AsyncWrite::poll_write(self.project().inner, cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), std::io::Error>> {
        tokio::io::AsyncWrite::poll_flush(self.project().inner, cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), std::io::Error>> {
        tokio::io::AsyncWrite::poll_shutdown(self.project().inner, cx)
    }
}

impl hyper_util::client::legacy::connect::Connection for Connection {
    fn connected(&self) -> hyper_util::client::legacy::connect::Connected {
        hyper_util::client::legacy::connect::Connected::new()
    }
}

/// Returns `true` if the header name uses the reserved `fastedge` prefix
/// (either `fastedge-` or `fastedge_`). These headers are internal routing
/// metadata and must not be set by guest modules.
pub fn is_fastedge_internal_header(name: &str) -> bool {
    matches!(
        name.get(0..9),
        Some(prefix)
            if prefix.eq_ignore_ascii_case("fastedge-") || prefix.eq_ignore_ascii_case("fastedge_")
    )
}

fn extract_host(addr: &str) -> &str {
    if addr.starts_with('[') {
        // IPv6 with port: [::1]:8080
        addr.split(']')
            .next()
            .unwrap_or(addr)
            .trim_start_matches('[')
    } else {
        // IPv4 with port or just host
        addr.rsplit_once(':').map(|(host, _)| host).unwrap_or(addr)
    }
}

pub fn is_public_host(host: &str) -> bool {
    // A `%` in a host is only ever an IPv6 zone identifier (RFC 6874,
    // `[fe80::1%25eth0]`, which `http::Uri` accepts): registered names cannot
    // carry percent-encoding here. A scoped literal does not parse as `IpAddr`,
    // so it would otherwise fall through to the hostname checks and pass as
    // public while naming a link-local or loopback address.
    if host.contains('%') {
        return false;
    }
    // A bare IPv6 literal (`::1`) has no brackets for `extract_host` to strip,
    // and its last segment would otherwise be taken for a port.
    if let Ok(ip) = host.parse::<IpAddr>() {
        return !is_private_ip(&ip);
    }
    // Resolvers ignore trailing root-label dots: `169.254.169.254.` is that IP.
    let host = extract_host(host).trim_end_matches('.');
    // Try to parse as IP address
    match host.parse::<IpAddr>() {
        Ok(ip) => !is_private_ip(&ip),
        // Numeric IPv4 spellings `IpAddr` rejects but `inet_aton` accepts
        // (`2852039166`, `0x7f000001`, `017700000001`, `127.1`) are refused
        // outright rather than decoded: no real hostname ends in a numeric label.
        Err(_) if ends_in_number(host) => false,
        // Not an IP literal: reject hostnames that are guaranteed to resolve to
        // a loopback/internal address. Arbitrary hostnames still need to be
        // re-validated against their resolved IP at connection time (see
        // `is_private_ip`) to fully close the SSRF vector (CWE-918).
        Err(_) => !is_private_hostname(host),
    }
}

/// WHATWG URL "ends in a number": the last label is decimal digits or a
/// `0x`-prefixed hex number, so the host is an IPv4 address in some notation.
fn ends_in_number(host: &str) -> bool {
    let last = host.rsplit('.').next().unwrap_or(host);
    if let Some(hex) = last.strip_prefix("0x").or_else(|| last.strip_prefix("0X")) {
        return hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit())
}

/// Returns `true` for hostnames that must never be treated as public because
/// they are defined to resolve to loopback/internal addresses.
///
/// `localhost` (and any `*.localhost` subdomain) is reserved by RFC 6761 and
/// always maps to a loopback address, so it is rejected regardless of the
/// resolver. A trailing root-label dot (`localhost.`) is normalized away.
///
/// Well-known cloud metadata hostnames are also rejected here as
/// defense-in-depth against SSRF (CWE-918): they resolve to link-local
/// metadata endpoints that can hand out instance credentials. This is a
/// best-effort denylist — it does not replace validating the *resolved* IP at
/// connection time, which is required to stop arbitrary hostnames and DNS
/// rebinding. (Most clouds — AWS/Azure/Oracle/DigitalOcean — address the
/// metadata service by the `169.254.169.254` IP directly, which is already
/// blocked as link-local; GCP additionally exposes it by name.)
fn is_private_hostname(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        // GCP metadata server (and its bare alias).
        || host == "metadata.google.internal"
        || host == "metadata"
}

/// Returns `true` if the given `target_host` resolves to the same authority as
/// the backend resource URI. This is used to prevent guest modules from making
/// direct outbound requests to the internal backend, bypassing FastEdge routing.
///
/// Both sides are canonicalized the way a resolver sees them: case-folded and
/// without trailing root-label dots, so `be.server.` or `BE.server.:443` still
/// match `be.server`.
pub fn is_backend_host(target_host: &str, backend_uri: &str) -> bool {
    let backend = canonical_host(backend_uri);
    !backend.is_empty() && canonical_host(extract_host(target_host)) == backend
}

fn canonical_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn is_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ipv4) => is_private_ipv4(ipv4),
        IpAddr::V6(ipv6) => is_private_ipv6(ipv6),
    }
}

/// Check if an IPv4 address is private / not globally-reachable.
///
/// This mirrors the (unstable) `std::net::Ipv4Addr::is_global` with inverted
/// logic, implemented with explicit octet checks so it does not depend on
/// unstable std APIs. Every non-globally-routable range is treated as private
/// to prevent guest outbound SSRF (CWE-918).
fn is_private_ipv4(ip: &Ipv4Addr) -> bool {
    let [a, b, c, d] = ip.octets();
    a == 0 // "This network" (0.0.0.0/8, RFC 1122)
        || ip.is_private() // 10/8, 172.16/12, 192.168/16 (RFC 1918)
        || ip.is_loopback() // 127.0.0.0/8 (RFC 1122)
        || ip.is_link_local() // 169.254.0.0/16 (RFC 3927)
        // Shared address space / CGNAT (RFC 6598): 100.64.0.0/10
        || (a == 100 && (b & 0xC0) == 0x40)
        // IETF protocol assignments (RFC 6890): 192.0.0.0/24, except the two
        // globally-reachable PCP anycast addresses 192.0.0.9 and 192.0.0.10.
        || (a == 192 && b == 0 && c == 0 && d != 9 && d != 10)
        // 6to4 relay anycast (RFC 3068 / RFC 7526): 192.88.99.0/24
        || (a == 192 && b == 88 && c == 99)
        // Benchmarking (RFC 2544): 198.18.0.0/15
        || (a == 198 && (b & 0xFE) == 18)
        || ip.is_documentation() // 192.0.2/24, 198.51.100/24, 203.0.113/24 (RFC 5737)
        || ip.is_broadcast() // 255.255.255.255 (RFC 919)
        // Reserved for future use (RFC 1112): 240.0.0.0/4 (broadcast already covered above)
        || (a & 0xF0) == 240
}

/// Check if an IPv6 address is private
/// This is a a copu of std::net::Ipv6Addr::is_global with inverted logic and some additions
fn is_private_ipv6(ip: &Ipv6Addr) -> bool {
    ip.is_unspecified()
        || ip.is_loopback()
        || matches!(ip.segments(), [0, 0, 0, 0, 0, 0xffff, _, _])
        || matches!(ip.segments(), [0x64, 0xff9b, 1, _, _, _, _, _])
        || matches!(ip.segments(), [0x100, 0, 0, 0, _, _, _, _])
        || (matches!(ip.segments(), [0x2001, b, _, _, _, _, _, _] if b < 0x200)
            && !(u128::from_be_bytes(ip.octets()) == 0x2001_0001_0000_0000_0000_0000_0000_0001
                || u128::from_be_bytes(ip.octets()) == 0x2001_0001_0000_0000_0000_0000_0000_0002
                || matches!(ip.segments(), [0x2001, 3, _, _, _, _, _, _])
                || matches!(ip.segments(), [0x2001, 4, 0x112, _, _, _, _, _])
                || matches!(ip.segments(), [0x2001, b, _, _, _, _, _, _] if (0x20..=0x3F).contains(&b))))
        || matches!(ip.segments(), [0x2002, _, _, _, _, _, _, _])
        || matches!(ip.segments(), [0x5f00, ..])
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
}

#[cfg(test)]
mod tests {
    use super::*;
    use claims::assert_ok;
    use http::StatusCode;

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn simple_http_request() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            .with_header("fastedge-hostname", "example.com")
            .with_header("fastedge-scheme", "http")
            .with_header("host", "be.server")
            .with_header("header01", "01")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![("header01".to_string(), "01".to_string())],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn error_http_request() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            .with_header("fastedge-hostname", "example.com")
            .with_header("fastedge-scheme", "http")
            .with_header("host", "be.server")
            .with_header("header01", "01")
            .returning(StatusCode::REQUEST_TIMEOUT)
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![("header01".to_string(), "01".to_string())],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::REQUEST_TIMEOUT, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn simple_http_request_with_host() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            .with_header("fastedge-hostname", "example.com")
            .with_header("fastedge-scheme", "http")
            .with_header("host", "be.server")
            .with_header("header01", "01")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "/path".to_string(),
            headers: vec![
                ("header01".to_string(), "01".to_string()),
                ("host".to_string(), "example.com".to_string()),
            ],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn simple_https_request() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://rust-lang.org")
            .with_header("fastedge-hostname", "rust-lang.org")
            .with_header("fastedge-scheme", "https")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .build(connector);
        let req = Request {
            method: Method::Get,
            uri: "https://rust-lang.org".to_string(),
            headers: vec![],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn cdn_real_host_self_binding() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            .with_header("fastedge-hostname", "127.0.0.1")
            .with_header("fastedge-scheme", "http")
            .with_header("fastedge_header_hostname", "example.com")
            .with_header("host", "be.server")
            .with_header("header01", "01")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        backend.set_cdn_real_host("example.com".into());
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![("header01".to_string(), "01".to_string())],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn cdn_real_host_self_binding_ignores_app_host_header() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            .with_header("fastedge-hostname", "127.0.0.1")
            .with_header("fastedge-scheme", "https")
            // app-provided Host header is ignored; the real host comes from the URL
            .with_header("fastedge_header_hostname", "example.com")
            .with_header("host", "be.server")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        backend.set_cdn_real_host("example.com".into());
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "https://example.com:443/path".to_string(),
            headers: vec![("host".to_string(), "app-set-host.com".to_string())],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn cdn_real_host_non_default_port_skips_self_binding() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            // non-default port => behaves like a normal external call
            .with_header("fastedge-hostname", "example.com:8080")
            .with_header("fastedge-scheme", "http")
            .with_header("host", "be.server")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        backend.set_cdn_real_host("example.com".into());
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com:8080/path".to_string(),
            headers: vec![],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn cdn_real_host_self_binding_strips_spoofed_header_hostname() {
        // App tries to spoof the internal `fastedge_header_hostname` routing
        // header. The filter must strip it; `with_header_once` asserts only the
        // FastEdge-set value reaches the backend (no duplicate/leak).
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            .with_header("fastedge-hostname", "127.0.0.1")
            .with_header("fastedge-scheme", "http")
            .with_header_once("fastedge_header_hostname", "example.com")
            .with_header("host", "be.server")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        backend.set_cdn_real_host("example.com".into());
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![(
                "fastedge_header_hostname".to_string(),
                "evil.example.com".to_string(),
            )],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn cdn_real_host_mismatch_skips_self_binding() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            .with_header("fastedge-hostname", "example.com")
            .with_header("fastedge-scheme", "http")
            .with_header("host", "be.server")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        backend.set_cdn_real_host("other.com".into());
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn filter_headers() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server")
            .with_header("fastedge-hostname", "rust-lang.org")
            .with_header("fastedge-scheme", "http")
            .with_header("header01", "01")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        let headers = HeaderMap::new();
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://rust-lang.org".to_string(),
            headers: vec![
                ("host".to_string(), "example.com".to_string()),
                ("header01".to_string(), "01".to_string()),
                ("content-lenght".to_string(), "unexpected".to_string()),
                ("Transfer-Encoding".to_string(), "unexpected".to_string()),
                ("fastedge-hostname".to_string(), "unexpected".to_string()),
                ("fastedge-scheme".to_string(), "unexpected".to_string()),
                // App tries to spoof the internal real-host routing header.
                (
                    "fastedge_header_hostname".to_string(),
                    "evil.example.com".to_string(),
                ),
            ],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn propagate_headers() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server")
            .with_header("fastedge-hostname", "example.com")
            .with_header("fastedge-scheme", "http")
            .with_header("header01", "01")
            .with_header("host", "be.server")
            .with_header("propagate-header", "VALUE")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .propagate_headers_names(vec!["Propagate-Header".parse().unwrap()])
                .build(connector);
        let mut headers = HeaderMap::new();
        headers.insert(
            "No-Propagate-Header",
            claims::assert_ok!("VALUE".try_into()),
        );
        headers.insert("Propagate-Header", claims::assert_ok!("VALUE".try_into()));
        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com".to_string(),
            headers: vec![("header01".to_string(), "01".to_string())],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[test]
    fn make_request_keeps_app_content_type_over_propagated_one() {
        let connector = mock_http_connector::Connector::builder().build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .propagate_headers_names(vec!["content-type".parse().unwrap()])
                .build(connector);

        let mut incoming_headers = HeaderMap::new();
        incoming_headers.insert("content-type", "from-original".parse().unwrap());
        backend.propagate_headers(incoming_headers).unwrap();

        let req = Request {
            method: Method::Post,
            uri: "http://example.com/path".to_string(),
            headers: vec![("content-type".to_string(), "from-app".to_string())],
            body: None,
        };

        let out = backend.make_request(req).unwrap();
        assert_eq!(
            out.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("from-app")
        );
        assert_eq!(out.headers().get_all("content-type").iter().count(), 1);
    }

    #[test]
    fn make_request_uses_propagated_content_type_when_app_does_not_set_it() {
        let connector = mock_http_connector::Connector::builder().build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .propagate_headers_names(vec!["content-type".parse().unwrap()])
                .build(connector);

        let mut incoming_headers = HeaderMap::new();
        incoming_headers.insert("content-type", "from-original".parse().unwrap());
        backend.propagate_headers(incoming_headers).unwrap();

        let req = Request {
            method: Method::Post,
            uri: "http://example.com/path".to_string(),
            headers: vec![],
            body: None,
        };

        let out = backend.make_request(req).unwrap();
        assert_eq!(
            out.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("from-original")
        );
        assert_eq!(out.headers().get_all("content-type").iter().count(), 1);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn backend_path() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/backend_path/path/")
            .with_header("fastedge-hostname", "example.com")
            .with_header("fastedge-scheme", "http")
            .with_header("header01", "01")
            .with_header("host", "be.server")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .propagate_headers_names(vec!["Propagate-Header".parse().unwrap()])
                .uri(assert_ok!("http://be.server/backend_path/".parse()))
                .build(connector);
        let headers = HeaderMap::new();

        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path/".to_string(),
            headers: vec![("header01".to_string(), "01".to_string())],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req).await);
        assert_eq!(http::StatusCode::OK, res.status);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn max_sub_requests() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(2)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/")
            .with_header("fastedge-hostname", "example.com")
            .with_header("fastedge-scheme", "http")
            .with_header("header01", "01")
            .with_header("host", "be.server")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .propagate_headers_names(vec!["Propagate-Header".parse().unwrap()])
                .max_sub_requests(2)
                .build(connector);
        let headers = HeaderMap::new();

        claims::assert_ok!(backend.propagate_headers(headers));
        let req = Request {
            method: Method::Get,
            uri: "http://example.com/".to_string(),
            headers: vec![("header01".to_string(), "01".to_string())],
            body: None,
        };
        let res = claims::assert_ok!(backend.send_request(req.clone()).await);
        assert_eq!(http::StatusCode::OK, res.status);

        let res = claims::assert_ok!(backend.send_request(req.clone()).await);
        assert_eq!(http::StatusCode::OK, res.status);

        let error = claims::assert_err!(backend.send_request(req).await);
        assert_eq!("too-many-requests", error.name());
    }

    #[test]
    fn test_is_public_host_private_ipv4() {
        // Loopback
        assert!(!is_public_host("127.0.0.1"));
        assert!(!is_public_host("127.0.0.1:8080"));

        // Private networks
        assert!(!is_public_host("10.0.0.1"));
        assert!(!is_public_host("10.255.255.255:3000"));
        assert!(!is_public_host("172.16.0.1"));
        assert!(!is_public_host("172.31.255.254:8080"));
        assert!(!is_public_host("192.168.1.1"));
        assert!(!is_public_host("192.168.0.1:9000"));

        // Link-local
        assert!(!is_public_host("169.254.0.1"));
        assert!(!is_public_host("169.254.169.254:80"));

        // Broadcast
        assert!(!is_public_host("255.255.255.255"));

        // This network (0.0.0.0/8)
        assert!(!is_public_host("0.0.0.0"));
        assert!(!is_public_host("0.1.2.3:8080"));

        // Documentation addresses
        assert!(!is_public_host("192.0.2.1"));
        assert!(!is_public_host("198.51.100.1"));
        assert!(!is_public_host("203.0.113.1"));

        // Shared address space / CGNAT (RFC 6598): 100.64.0.0/10
        assert!(!is_public_host("100.64.0.0"));
        assert!(!is_public_host("100.100.100.200"));
        assert!(!is_public_host("100.127.255.255:8080"));

        // Benchmarking (RFC 2544): 198.18.0.0/15
        assert!(!is_public_host("198.18.0.1"));
        assert!(!is_public_host("198.19.255.255:80"));

        // 6to4 relay anycast (RFC 3068): 192.88.99.0/24
        assert!(!is_public_host("192.88.99.1"));

        // Reserved for future use (RFC 1112): 240.0.0.0/4
        assert!(!is_public_host("240.0.0.1"));
        assert!(!is_public_host("250.1.2.3:9000"));
    }

    #[test]
    fn test_is_public_host_cgnat_boundaries_are_public() {
        // Addresses just outside 100.64.0.0/10 remain public.
        assert!(is_public_host("100.63.255.255"));
        assert!(is_public_host("100.128.0.0"));
        // Just outside 198.18.0.0/15.
        assert!(is_public_host("198.17.255.255"));
        assert!(is_public_host("198.20.0.0"));
    }

    #[test]
    fn test_is_public_host_public_ipv4() {
        // Public IP addresses
        assert!(is_public_host("8.8.8.8"));
        assert!(is_public_host("8.8.8.8:53"));
        assert!(is_public_host("1.1.1.1"));
        assert!(is_public_host("1.1.1.1:443"));
        assert!(is_public_host("93.184.216.34"));
        assert!(is_public_host("93.184.216.34:80"));
    }

    #[test]
    fn test_is_public_host_private_ipv6() {
        // Loopback
        assert!(!is_public_host("[::1]"));
        assert!(!is_public_host("[::1]:8080"));

        // Unspecified
        assert!(!is_public_host("[::]"));
        assert!(!is_public_host("[::]:8080"));

        // Link-local
        assert!(!is_public_host("[fe80::1]"));
        assert!(!is_public_host("[fe80::1]:8080"));

        // Unique local
        assert!(!is_public_host("[fc00::1]"));
        assert!(!is_public_host("[fd00::1]"));
        assert!(!is_public_host("[fd00::1]:9000"));

        // IPv4-mapped IPv6
        assert!(!is_public_host("[::ffff:127.0.0.1]"));
        assert!(!is_public_host("[::ffff:192.168.1.1]"));
    }

    #[test]
    fn test_is_public_host_rejects_scoped_ipv6() {
        // RFC 6874 zone identifiers, as `http::Uri` hands them over.
        assert!(!is_public_host("[fe80::1%25eth0]"));
        assert!(!is_public_host("[fe80::1%251]:80"));
        assert!(!is_public_host("[::1%25lo]"));
        // Unencoded zone, and without brackets (a guest-set `Host` header).
        assert!(!is_public_host("[fe80::1%eth0]"));
        assert!(!is_public_host("fe80::1%eth0"));
        // Even on an otherwise public address: a zone has no meaning off-link.
        assert!(!is_public_host("[2001:4860:4860::8888%25eth0]"));
    }

    #[test]
    fn test_scoped_ipv6_uri_is_rejected() {
        for uri in [
            "http://[fe80::1%25eth0]/internal",
            "http://[fe80::1%251]:80/internal",
            "http://[::1%25lo]/",
        ] {
            let uri: http::Uri = uri.parse().expect("http accepts scoped IPv6");
            let authority = uri.authority().unwrap();
            let host = match authority.port() {
                Some(port) => format!("{}:{}", authority.host(), port),
                None => authority.host().to_string(),
            };
            assert!(!is_public_host(&host), "{host} must not be public");
        }
    }

    #[test]
    fn test_is_public_host_public_ipv6() {
        // Public IPv6 addresses
        assert!(is_public_host("[2001:4860:4860::8888]"));
        assert!(is_public_host("[2001:4860:4860::8888]:443"));
        assert!(is_public_host("[2606:4700:4700::1111]"));
        assert!(is_public_host("[2606:4700:4700::1111]:80"));
    }

    #[test]
    fn test_is_public_host_domain_names() {
        // Domain names should be considered public
        assert!(is_public_host("example.com"));
        assert!(is_public_host("example.com:8080"));
        assert!(is_public_host("www.example.com"));
        assert!(is_public_host("api.example.com:443"));
        assert!(is_public_host("subdomain.example.co.uk"));
        // `localhost` is reserved (RFC 6761) and always loopback → not public.
        assert!(!is_public_host("localhost"));
        assert!(!is_public_host("localhost:8080"));
        assert!(!is_public_host("LOCALHOST"));
        assert!(!is_public_host("localhost."));
        assert!(!is_public_host("foo.localhost"));
        assert!(!is_public_host("foo.localhost:3000"));
        // Well-known cloud metadata hostnames → not public.
        assert!(!is_public_host("metadata.google.internal"));
        assert!(!is_public_host("metadata.google.internal:80"));
        assert!(!is_public_host("Metadata.Google.Internal"));
        assert!(!is_public_host("metadata.google.internal."));
        assert!(!is_public_host("metadata"));
    }

    #[test]
    fn test_is_public_host_numeric_ipv4_notations() {
        // inet_aton spellings of private addresses (CWE-918 bypass).
        assert!(!is_public_host("2852039166")); // 169.254.169.254
        assert!(!is_public_host("2852039166:80"));
        assert!(!is_public_host("2130706433")); // 127.0.0.1
        assert!(!is_public_host("0x7f000001"));
        assert!(!is_public_host("0X7F000001:8080"));
        assert!(!is_public_host("017700000001"));
        assert!(!is_public_host("127.1"));
        assert!(!is_public_host("127.0.1"));
        assert!(!is_public_host("127.000.000.001"));
        assert!(!is_public_host("0177.0.0.1"));
        assert!(!is_public_host("0xa9.0xfe.0xa9.0xfe"));
        assert!(!is_public_host("example.0x7f"));
        // Non-canonical spellings of public addresses are refused too.
        assert!(!is_public_host("134744072")); // 8.8.8.8
        assert!(!is_public_host("0x"));
        // Trailing root-label dots.
        assert!(!is_public_host("169.254.169.254."));
        assert!(!is_public_host("127.0.0.1..:80"));
        assert!(is_public_host("8.8.8.8."));
        // Bare (unbracketed) IPv6 literals.
        assert!(!is_public_host("::1"));
        assert!(!is_public_host("::ffff:169.254.169.254"));
        assert!(!is_public_host("fe80::1"));
        assert!(is_public_host("2001:4860:4860::8888"));
        // Hostnames with numeric non-final labels stay public.
        assert!(is_public_host("123.example.com"));
        assert!(is_public_host("0x7f.example.com"));
        assert!(is_public_host("1e100.net"));
        assert!(is_public_host("example.com."));
    }

    #[test]
    fn test_extract_host() {
        // IPv4 with port
        assert_eq!(extract_host("127.0.0.1:8080"), "127.0.0.1");
        assert_eq!(extract_host("192.168.1.1:3000"), "192.168.1.1");

        // IPv4 without port
        assert_eq!(extract_host("127.0.0.1"), "127.0.0.1");

        // IPv6 with port
        assert_eq!(extract_host("[::1]:8080"), "::1");
        assert_eq!(
            extract_host("[2001:4860:4860::8888]:443"),
            "2001:4860:4860::8888"
        );

        // IPv6 without port
        assert_eq!(extract_host("[::1]"), "::1");

        // Domain names
        assert_eq!(extract_host("example.com:8080"), "example.com");
        assert_eq!(extract_host("example.com"), "example.com");
        assert_eq!(extract_host("sub.example.com:443"), "sub.example.com");
    }

    #[test]
    fn test_make_request_rejects_private_ipv4() {
        let connector = mock_http_connector::Connector::builder().build();
        let backend = Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
            .build(connector);

        // Test loopback
        let req = Request {
            method: Method::Get,
            uri: "http://127.0.0.1/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );

        // Test private network
        let req = Request {
            method: Method::Get,
            uri: "http://192.168.1.1:8080/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );

        // Test another private network
        let req = Request {
            method: Method::Get,
            uri: "http://10.0.0.1/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );

        // Test link-local
        let req = Request {
            method: Method::Get,
            uri: "http://169.254.169.254/metadata".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );
    }

    #[test]
    fn test_make_request_filters_cdn_loop_header() {
        let connector = mock_http_connector::Connector::builder().build();
        let backend = Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
            .hostname("be.server")
            .build(connector);

        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![
                ("cdn-loop".to_string(), "guest-value".to_string()),
                ("x-custom".to_string(), "keep-me".to_string()),
            ],
            body: None,
        };

        let result = backend
            .make_request(req)
            .expect("request should be built successfully");

        assert!(result.headers().get("cdn-loop").is_none());
        assert_eq!(
            result
                .headers()
                .get("x-custom")
                .and_then(|v| v.to_str().ok()),
            Some("keep-me")
        );
    }

    #[test]
    fn test_make_request_rejects_private_ipv4_from_host_header() {
        let connector = mock_http_connector::Connector::builder().build();
        let backend = Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
            .build(connector);

        // Test with Host header containing private IP
        let req = Request {
            method: Method::Get,
            uri: "/path".to_string(),
            headers: vec![("host".to_string(), "192.168.1.1".to_string())],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );

        // Test with Host header containing private IP with port
        let req = Request {
            method: Method::Get,
            uri: "/path".to_string(),
            headers: vec![("host".to_string(), "127.0.0.1:8080".to_string())],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );
    }

    #[test]
    fn test_make_request_rejects_private_ipv6() {
        let connector = mock_http_connector::Connector::builder().build();
        let backend = Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
            .build(connector);

        // Test loopback
        let req = Request {
            method: Method::Get,
            uri: "http://[::1]/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );

        // Test unique local
        let req = Request {
            method: Method::Get,
            uri: "http://[fc00::1]:8080/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );

        // Test link-local
        let req = Request {
            method: Method::Get,
            uri: "http://[fe80::1]/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("private host not allowed")
        );
    }

    #[test]
    fn test_make_request_accepts_public_ip() {
        let connector = mock_http_connector::Connector::builder().build();
        let backend = Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
            .build(connector);

        // Test public IPv4
        let req = Request {
            method: Method::Get,
            uri: "http://8.8.8.8/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_ok());

        // Test public IPv6
        let req = Request {
            method: Method::Get,
            uri: "http://[2001:4860:4860::8888]/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_ok());

        // Test domain name
        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_ok());
    }

    #[test]
    fn test_make_request_direct_strategy_allows_private_ip() {
        let connector = mock_http_connector::Connector::builder().build();
        let backend = Backend::<mock_http_connector::Connector>::builder(BackendStrategy::Direct)
            .build(connector);

        // Direct strategy should allow private IPs
        let req = Request {
            method: Method::Get,
            uri: "http://127.0.0.1/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_ok());

        let req = Request {
            method: Method::Get,
            uri: "http://192.168.1.1/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_ok());
    }

    #[test]
    fn test_is_backend_host() {
        let backend_uri = "be.server";

        // Exact match
        assert!(is_backend_host("be.server", backend_uri));
        // Case-insensitive match
        assert!(is_backend_host("BE.SERVER", backend_uri));
        // With port (host extraction strips port)
        assert!(is_backend_host("be.server:9090", backend_uri));
        // Different host
        assert!(!is_backend_host("example.com", backend_uri));
        // Empty URI has no authority
        assert!(!is_backend_host("be.server", ""));
        assert!(!is_backend_host(".", ""));
        // Trailing root-label dot names the same host
        assert!(is_backend_host("be.server.", backend_uri));
        assert!(is_backend_host("be.server.:443", backend_uri));
        assert!(is_backend_host("BE.Server.:443", backend_uri));
        assert!(is_backend_host("be.server", "be.server."));
        // A longer name under the backend's is a different host
        assert!(!is_backend_host("be.server.evil.example", backend_uri));
    }

    #[test]
    fn test_make_request_rejects_backend_host() {
        let connector = mock_http_connector::Connector::builder().build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .uri("http://be.server/".parse().unwrap())
                .build(connector);
        let headers = HeaderMap::new();
        backend.propagate_headers(headers).unwrap();

        let req = Request {
            method: Method::Get,
            uri: "http://be.server/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("direct access to backend resource is not allowed")
        );
    }

    fn make_fastedge_request(uri: &str) -> anyhow::Error {
        let connector = mock_http_connector::Connector::builder().build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .uri("http://be.server/".parse().unwrap())
                .build(connector);
        backend.propagate_headers(HeaderMap::new()).unwrap();
        let req = Request {
            method: Method::Get,
            uri: uri.to_string(),
            headers: vec![],
            body: None,
        };
        backend.make_request(req).expect_err(uri)
    }

    #[test]
    fn test_make_request_rejects_backend_host_with_trailing_dot() {
        for uri in ["http://be.server./path", "http://BE.server.:443/path"] {
            let err = make_fastedge_request(uri).to_string();
            assert!(
                err.contains("direct access to backend resource is not allowed"),
                "{uri}: {err}"
            );
        }
    }

    #[test]
    fn test_make_request_rejects_scoped_ipv6() {
        for uri in ["http://[fe80::1%25eth0]/internal", "http://[::1%25lo]:80/"] {
            let err = make_fastedge_request(uri).to_string();
            assert!(err.contains("private host not allowed"), "{uri}: {err}");
        }
    }

    #[test]
    fn test_is_fastedge_internal_header() {
        // Headers with fastedge- prefix are internal
        assert!(is_fastedge_internal_header("fastedge-hostname"));
        assert!(is_fastedge_internal_header("fastedge-scheme"));
        assert!(is_fastedge_internal_header("fastedge-custom"));
        // Headers with fastedge_ prefix are internal
        assert!(is_fastedge_internal_header("fastedge_header_hostname"));
        assert!(is_fastedge_internal_header("fastedge_anything"));
        // Case-insensitive
        assert!(is_fastedge_internal_header("FastEdge-Secret"));
        assert!(is_fastedge_internal_header("FASTEDGE_DATA"));
        // Non-fastedge headers are allowed
        assert!(!is_fastedge_internal_header("x-custom-header"));
        assert!(!is_fastedge_internal_header("content-type"));
        assert!(!is_fastedge_internal_header("host"));
    }

    #[test]
    fn test_make_request_strips_fastedge_prefixed_headers() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://be.server/path")
            .with_header("fastedge-hostname", "example.com")
            .with_header("fastedge-scheme", "http")
            .with_header("host", "be.server")
            .with_header("x-allowed", "yes")
            .returning("OK")
            .unwrap();
        let connector = builder.build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .hostname("be.server")
                .build(connector);
        let headers = HeaderMap::new();
        backend.propagate_headers(headers).unwrap();

        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![
                ("fastedge_evil".to_string(), "should-be-removed".to_string()),
                (
                    "fastedge-spoof".to_string(),
                    "should-be-removed".to_string(),
                ),
                ("x-allowed".to_string(), "yes".to_string()),
            ],
            body: None,
        };
        // The request should succeed — internal headers are silently stripped,
        // and the connector mock only expects "x-allowed" from app headers.
        let result = backend.make_request(req);
        assert!(result.is_ok());
        let built = result.unwrap();
        // Verify fastedge-prefixed app headers are not present
        assert!(built.headers().get("fastedge_evil").is_none());
        assert!(built.headers().get("fastedge-spoof").is_none());
        // Verify allowed header is present
        assert_eq!(
            built.headers().get("x-allowed").unwrap().to_str().unwrap(),
            "yes"
        );
    }

    #[test]
    fn test_make_request_includes_fastedge_app_id() {
        let connector = mock_http_connector::Connector::builder().build();
        let mut backend =
            Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
                .build(connector);
        backend.set_app_id(12345);

        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_ok());
        let built = result.unwrap();
        assert_eq!(
            built
                .headers()
                .get("fastedge-app-id")
                .unwrap()
                .to_str()
                .unwrap(),
            "12345"
        );
    }

    #[test]
    fn test_make_request_no_fastedge_app_id_when_unset() {
        let connector = mock_http_connector::Connector::builder().build();
        let backend = Backend::<mock_http_connector::Connector>::builder(BackendStrategy::FastEdge)
            .build(connector);

        let req = Request {
            method: Method::Get,
            uri: "http://example.com/path".to_string(),
            headers: vec![],
            body: None,
        };
        let result = backend.make_request(req);
        assert!(result.is_ok());
        let built = result.unwrap();
        assert!(built.headers().get("fastedge-app-id").is_none());
    }

    #[tokio::test]
    async fn collect_limited_body_accepts_exact_limit_and_rejects_one_byte_over() {
        let exact = Full::new(Bytes::from(vec![0; MAX_BUFFERED_BODY_BYTES]));
        let collected = collect_limited_body(exact).await.unwrap();
        assert_eq!(collected.to_bytes().len(), MAX_BUFFERED_BODY_BYTES);

        let oversized = Full::new(Bytes::from(vec![0; MAX_BUFFERED_BODY_BYTES + 1]));
        let error = collect_limited_body(oversized).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<http_body_util::LengthLimitError>()
                .is_some(),
            "unexpected body limit error: {error}"
        );
    }
}
