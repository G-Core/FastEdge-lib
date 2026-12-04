mod http;
mod wasi_http;

use runtime::util::stats::StatsVisitor;
use std::collections::HashMap;
use std::sync::Arc;

use ::http::{HeaderMap, HeaderValue};
use anyhow::Result;
use async_trait::async_trait;
use bytes::{Buf, Bytes};
use http_backend::MAX_BUFFERED_BODY_BYTES;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::Body;
use runtime::{App, WasmEngine};
use smol_str::SmolStr;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

pub use http::HttpExecutorImpl;
pub use wasi_http::WasiHttpExecutorImpl;

pub(crate) static X_REAL_IP: &str = "x-real-ip";
pub(crate) static TRACEPARENT: &str = "traceparent";
pub(crate) static X_CDN_REQUESTOR: &str = "x-cdn-requestor";
pub(crate) static X_CDN_REAL_HOST: &str = "x-cdn-real-host";

#[derive(Debug)]
pub(crate) struct RequestBodyTooLarge;

impl std::fmt::Display for RequestBodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request body exceeds the FastEdge buffering limit")
    }
}

impl std::error::Error for RequestBodyTooLarge {}

/// Buffer an incoming application request body under the shared byte ceiling.
pub(crate) async fn collect_request_body<B>(body: B) -> Result<Bytes>
where
    B: Body + Send,
    B::Data: Buf + Send,
{
    // Normalize the upstream error before `Limited`, whose boxed error type
    // requires `Send + Sync` from the wrapped body's error.
    let body = body.map_err(|_| std::io::Error::other("body read error"));
    Limited::new(body, MAX_BUFFERED_BODY_BYTES)
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .map_err(|error| {
            if error.downcast_ref::<LengthLimitError>().is_some() {
                anyhow::Error::new(RequestBodyTooLarge)
            } else {
                anyhow::anyhow!("body read error: {error}")
            }
        })
}

#[cfg(test)]
mod body_limit_tests {
    use super::*;
    use http_body_util::Full;

    #[tokio::test]
    async fn request_body_limit_accepts_boundary_and_rejects_oversize() {
        let exact = Full::new(Bytes::from(vec![0; MAX_BUFFERED_BODY_BYTES]));
        assert_eq!(
            collect_request_body(exact).await.unwrap().len(),
            MAX_BUFFERED_BODY_BYTES
        );

        let oversized = Full::new(Bytes::from(vec![0; MAX_BUFFERED_BODY_BYTES + 1]));
        let error = collect_request_body(oversized).await.unwrap_err();
        assert!(error.chain().any(|cause| cause.is::<RequestBodyTooLarge>()));
    }
}

// async_trait puts a bare `#[must_use]` on the boxed future it returns.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait HttpExecutor {
    async fn execute<B>(
        self,
        req: hyper::Request<B>,
        stats: Arc<dyn StatsVisitor>,
    ) -> Result<hyper::Response<HyperOutgoingBody>>
    where
        B: BodyExt<Data = Bytes> + Send + 'static;
}

pub trait ExecutorFactory<C> {
    type Executor;
    /// Get (or build and cache) the executor for an app. Async so that a cache
    /// miss can offload the blocking load + instantiate work to the blocking
    /// pool instead of stalling the calling worker (or migrating its run
    /// queue, as `block_in_place` does).
    fn get_executor(
        &self,
        name: SmolStr,
        app: &App,
        engine: &WasmEngine<C>,
    ) -> impl std::future::Future<Output = Result<Self::Executor>> + Send;
}

pub(crate) fn get_properties(headers: &HeaderMap<HeaderValue>) -> HashMap<String, String> {
    let mut properties = HashMap::new();
    if let Some(client_ip) = headers.get(X_REAL_IP).and_then(|v| v.to_str().ok()) {
        properties.insert("client_ip".to_owned(), client_ip.to_owned());
    }
    if let Some(traceparent) = headers.get(TRACEPARENT).and_then(|v| v.to_str().ok()) {
        properties.insert("traceparent".to_owned(), traceparent.to_owned());
    }
    if let Some(requestor) = headers.get(X_CDN_REQUESTOR).and_then(|v| v.to_str().ok()) {
        properties.insert("requestor".to_owned(), requestor.to_owned());
    }
    properties
}
