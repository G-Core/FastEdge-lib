//! Runs one request through the app: either the `gcore:fastedge/http-handler` export or, with
//! `--wasi-http`, the `wasi:http/incoming-handler` one.

use crate::http::{Connector, State, TRACEPARENT, header_str};
use anyhow::{Context as _, anyhow, bail};
use http::request::Parts;
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_backend::Backend;
use http_body_util::{BodyExt, Full};
use hyper::body::Body;
use reactor::gcore::fastedge;
use runtime::InstancePre;
use runtime::logger::Logger;
use runtime::store::{Store, StoreBuilder};
use std::collections::HashMap;
use std::time::Duration;
use tracing::Instrument;
use wasmtime_wasi_http::WasiHttpView;
use wasmtime_wasi_http::p2::bindings::ProxyPre;
use wasmtime_wasi_http::p2::bindings::http::types::Scheme;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

const X_REAL_IP: &str = "x-real-ip";
const X_CDN_REQUESTOR: &str = "x-cdn-requestor";
const X_CDN_REAL_HOST: &str = "x-cdn-real-host";

/// Authority of the request URI the app sees when the request names none.
const DEFAULT_AUTHORITY: &str = "localhost";

#[derive(Clone)]
pub struct Executor {
    instance_pre: InstancePre<State>,
    store_builder: StoreBuilder,
    backend: Backend<Connector>,
    wasi_http: bool,
}

impl Executor {
    pub fn new(
        instance_pre: InstancePre<State>,
        store_builder: StoreBuilder,
        backend: Backend<Connector>,
        wasi_http: bool,
    ) -> Self {
        Self {
            instance_pre,
            store_builder,
            backend,
            wasi_http,
        }
    }

    pub async fn execute<B>(
        self,
        request: Request<B>,
    ) -> anyhow::Result<Response<HyperOutgoingBody>>
    where
        B: BodyExt + Send,
        <B as Body>::Data: Send,
    {
        let (parts, body) = request.into_parts();
        let body = body
            .collect()
            .await
            .map_err(|_| anyhow!("body read error"))?
            .to_bytes();
        if self.wasi_http {
            self.execute_wasi_http(parts, body).await
        } else {
            self.execute_http(parts, body).await
        }
    }

    /// A store for one request, with the app's outbound client set up from the request headers.
    fn store(&self, headers: &HeaderMap) -> anyhow::Result<Store<State>> {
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

        let mut http_backend = self.backend.clone();
        if let Some(traceparent) = header_str(headers, TRACEPARENT.as_str()) {
            http_backend.set_traceparent(traceparent.into());
        }
        http_backend
            .propagate_headers(headers.clone())
            .context("propagate headers")?;

        self.store_builder
            .clone()
            .with_properties(properties)
            .build(State { http_backend })
            .context("store build")
    }

    async fn execute_http(
        self,
        mut parts: Parts,
        body: bytes::Bytes,
    ) -> anyhow::Result<Response<HyperOutgoingBody>> {
        // As on the edge, the app sees an absolute URI only when `x-cdn-real-host` names the host.
        if let Some(host) = header_str(&parts.headers, X_CDN_REAL_HOST) {
            absolute_uri(&mut parts.uri, host)?;
        }
        let request = fastedge::http::Request {
            method: to_fastedge_method(&parts.method)?,
            uri: parts.uri.to_string(),
            headers: parts
                .headers
                .iter()
                .filter_map(|(name, value)| {
                    Some((name.to_string(), value.to_str().ok()?.to_owned()))
                })
                .collect(),
            body: (!body.is_empty()).then(|| body.to_vec()),
        };

        let mut store = self.store(&parts.headers)?;
        let instance = match self.instance_pre.instantiate_async(&mut store).await {
            Ok(instance) => instance,
            Err(error) => return Err(instantiation_error(&store, error.into())),
        };
        let handler = instance.get_export_index(&mut store, None, "gcore:fastedge/http-handler");
        let process = instance
            .get_export_index(&mut store, handler.as_ref(), "process")
            .ok_or_else(|| anyhow!("gcore:fastedge/http-handler instance not found"))?;
        let process = instance
            .get_typed_func::<(fastedge::http::Request,), (fastedge::http::Response,)>(
                &mut store, process,
            )?;

        let timeout = Duration::from_millis(store.data().timeout);
        let call = tokio::time::timeout(timeout, process.call_async(&mut store, (request,)));
        let (response,) = match call.await? {
            Ok(response) => response,
            Err(error) => {
                let error = anyhow::Error::from(error);
                log_to_app(store.data().logger.as_ref(), &error).await;
                return Err(error);
            }
        };

        let builder = Response::builder().status(StatusCode::try_from(response.status)?);
        let builder = response
            .headers
            .unwrap_or_default()
            .iter()
            .fold(builder, |builder, (name, value)| {
                builder.header(name, value)
            });
        let body = response
            .body
            .map(|b| Full::from(b).map_err(|never| match never {}).boxed_unsync())
            .unwrap_or_default();
        builder.body(body).map_err(anyhow::Error::msg)
    }

    async fn execute_wasi_http(
        self,
        mut parts: Parts,
        body: bytes::Bytes,
    ) -> anyhow::Result<Response<HyperOutgoingBody>> {
        // wasi-http's `incoming-request` needs a scheme and an authority.
        let host = header_str(&parts.headers, X_CDN_REAL_HOST)
            .unwrap_or(DEFAULT_AUTHORITY)
            .to_owned();
        absolute_uri(&mut parts.uri, &host)?;

        let mut store = self.store(&parts.headers)?;
        let body: HyperOutgoingBody = Full::new(body)
            .map_err(|never| match never {})
            .boxed_unsync();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let request = store
            .data_mut()
            .http()
            .new_incoming_request(Scheme::Http, Request::from_parts(parts, body))
            .map_err(anyhow::Error::from)
            .context("new incoming request")?;
        let out = store
            .data_mut()
            .http()
            .new_response_outparam(sender)
            .map_err(anyhow::Error::from)
            .context("new response outparam")?;

        let proxy = ProxyPre::new(self.instance_pre)?;
        let proxy = match proxy.instantiate_async(&mut store).await {
            Ok(proxy) => proxy,
            Err(error) => return Err(instantiation_error(&store, error.into())),
        };

        // The handler keeps running after it has set the response, to stream the body.
        let task = tokio::spawn(
            async move {
                let timeout = Duration::from_millis(store.data().timeout);
                let call = proxy
                    .wasi_http_incoming_handler()
                    .call_handle(&mut store, request, out);
                let result = match tokio::time::timeout(timeout, call).await {
                    Ok(result) => result.map_err(anyhow::Error::from),
                    Err(elapsed) => Err(elapsed.into()),
                };
                if let Err(error) = &result {
                    log_to_app(store.data().logger.as_ref(), error).await;
                }
                result
            }
            .in_current_span(),
        );

        match receiver.await {
            Ok(Ok(response)) => {
                // The response is on its way, so a later failure of the handler (a timeout while
                // streaming the body) can only be reported here.
                tokio::spawn(
                    async move {
                        match task.await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => tracing::warn!(cause=?error, "incoming handler"),
                            Err(error) => tracing::warn!(cause=?error, "incoming handler task"),
                        }
                    }
                    .in_current_span(),
                );
                Ok(response)
            }
            Ok(Err(error)) => Err(error.into()),
            Err(_) => {
                let error = match task.await {
                    Ok(Ok(())) => anyhow!("handler completed without setting a response"),
                    Ok(Err(error)) => error,
                    Err(error) => error.into(),
                };
                // Context, not a new message: the status is chosen from the root cause.
                Err(error).context("guest never invoked `response-outparam::set` method")
            }
        }
    }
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
    parts.scheme = Some(http::uri::Scheme::HTTP);
    if parts.authority.is_none() {
        parts.authority = Some(authority.parse().context("request authority")?);
    }
    *uri = Uri::from_parts(parts)?;
    Ok(())
}

fn to_fastedge_method(method: &Method) -> anyhow::Result<fastedge::http::Method> {
    Ok(match *method {
        Method::GET => fastedge::http::Method::Get,
        Method::POST => fastedge::http::Method::Post,
        Method::PUT => fastedge::http::Method::Put,
        Method::DELETE => fastedge::http::Method::Delete,
        Method::HEAD => fastedge::http::Method::Head,
        Method::PATCH => fastedge::http::Method::Patch,
        Method::OPTIONS => fastedge::http::Method::Options,
        ref method => bail!("unsupported method: {}", method),
    })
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

    #[test]
    fn unsupported_method_is_an_error() {
        assert!(to_fastedge_method(&Method::GET).is_ok());
        assert!(to_fastedge_method(&Method::TRACE).is_err());
    }
}
