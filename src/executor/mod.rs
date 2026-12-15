//! Runs one request through the app. As on the edge there are two executors, one per guest
//! interface: [`HttpExecutor`] for `gcore:fastedge/http-handler` and [`WasiHttpExecutor`] for
//! `wasi:http/incoming-handler` (`--wasi-http`).

mod http;
mod wasi_http;

pub use self::http::HttpExecutor;
pub use self::wasi_http::WasiHttpExecutor;

use crate::http::{Connector, State, TRACEPARENT, header_str};
use ::http::{HeaderMap, Request, Response, Uri};
use anyhow::{Context as _, anyhow};
use bytes::Bytes;
use http_backend::Backend;
use http_body_util::BodyExt;
use hyper::body::Body;
use runtime::logger::Logger;
use runtime::store::{Store, StoreBuilder};
use std::collections::HashMap;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

const X_REAL_IP: &str = "x-real-ip";
const X_CDN_REQUESTOR: &str = "x-cdn-requestor";
const X_CDN_REAL_HOST: &str = "x-cdn-real-host";

/// The executor of the app fastedge-run serves, chosen by `--wasi-http`.
#[derive(Clone)]
pub enum Executor {
    Http(HttpExecutor),
    WasiHttp(WasiHttpExecutor),
}

impl Executor {
    pub async fn execute<B>(
        self,
        request: Request<B>,
    ) -> anyhow::Result<Response<HyperOutgoingBody>>
    where
        B: BodyExt + Send,
        <B as Body>::Data: Send,
    {
        match self {
            Executor::Http(executor) => executor.execute(request).await,
            Executor::WasiHttp(executor) => executor.execute(request).await,
        }
    }
}

/// The whole request body: neither executor streams it to the app.
async fn read_body<B: BodyExt>(body: B) -> anyhow::Result<Bytes> {
    Ok(body
        .collect()
        .await
        .map_err(|_| anyhow!("body read error"))?
        .to_bytes())
}

/// A store for one request, with the app's outbound client set up from the request headers.
fn request_store(
    store_builder: &StoreBuilder,
    backend: &Backend<Connector>,
    headers: &HeaderMap,
) -> anyhow::Result<Store<State>> {
    let mut properties = HashMap::new();
    for (property, header) in [
        ("client_ip", X_REAL_IP),
        ("traceparent", TRACEPARENT.as_str()),
        ("requestor", X_CDN_REQUESTOR),
    ] {
        if let Some(value) = header_str(headers, header) {
            properties.insert(property.to_owned(), value.to_owned());
        }
    }

    let mut http_backend = backend.clone();
    if let Some(traceparent) = header_str(headers, TRACEPARENT.as_str()) {
        http_backend.set_traceparent(traceparent.into());
    }
    http_backend
        .propagate_headers(headers.clone())
        .context("propagate headers")?;

    store_builder
        .clone()
        .with_properties(properties)
        .build(State { http_backend })
        .context("store build")
}

/// A denied memory growth during instantiation (the module's minimum memory is over the limit)
/// is recorded by the limiter: report it as out of memory, not as a generic error.
fn instantiation_error(store: &Store<State>, error: anyhow::Error) -> anyhow::Error {
    if store.is_oom() {
        runtime::store::OutOfMemory(error).into()
    } else {
        error
    }
}

/// Reports an execution error to the app's own log, where its author looks first.
async fn log_to_app(logger: Option<&Logger>, error: &anyhow::Error) {
    if let Some(logger) = logger {
        logger.write_msg(format!("Execution error: {error}")).await;
    }
}

/// Makes an origin-form URI (`/path`) absolute: `http://<authority>/path`. A URI that already
/// has a scheme is left alone, and so is an authority it already has.
fn absolute_uri(uri: &mut Uri, authority: &str) -> anyhow::Result<()> {
    if uri.scheme().is_some() {
        return Ok(());
    }
    let mut parts = uri.clone().into_parts();
    parts.scheme = Some(::http::uri::Scheme::HTTP);
    if parts.authority.is_none() {
        parts.authority = Some(authority.parse().context("request authority")?);
    }
    *uri = Uri::from_parts(parts)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_uri_grafts_scheme_and_authority() {
        let mut uri: Uri = "/path?q=1".parse().unwrap();
        absolute_uri(&mut uri, "example.com").unwrap();
        assert_eq!(uri, "http://example.com/path?q=1");
    }

    #[test]
    fn absolute_uri_keeps_an_absolute_uri() {
        let mut uri: Uri = "https://origin.test/path".parse().unwrap();
        absolute_uri(&mut uri, "example.com").unwrap();
        assert_eq!(uri, "https://origin.test/path");
    }

    #[test]
    fn absolute_uri_rejects_an_invalid_authority() {
        let mut uri: Uri = "/path".parse().unwrap();
        assert!(absolute_uri(&mut uri, "not a host").is_err());
    }
}
