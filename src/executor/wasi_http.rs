//! Runs a request through the app's `wasi:http/incoming-handler` export (`--wasi-http`).

use super::{
    X_CDN_REAL_HOST, absolute_uri, instantiation_error, log_to_app, read_body, request_store,
};
use crate::http::{Connector, State, header_str};
use anyhow::{Context as _, anyhow};
use http::{Request, Response};
use http_backend::Backend;
use http_body_util::{BodyExt, Full};
use hyper::body::Body;
use runtime::store::StoreBuilder;
use std::time::Duration;
use tracing::Instrument;
use wasmtime_wasi_http::WasiHttpView;
use wasmtime_wasi_http::p2::bindings::ProxyPre;
use wasmtime_wasi_http::p2::bindings::http::types::Scheme;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

/// Authority of the request URI the app sees when the request names none.
const DEFAULT_AUTHORITY: &str = "localhost";

/// Executor of apps built on the standard `wasi:http` proxy world.
#[derive(Clone)]
pub struct WasiHttpExecutor {
    proxy_pre: ProxyPre<runtime::Data<State>>,
    store_builder: StoreBuilder,
    backend: Backend<Connector>,
}

impl WasiHttpExecutor {
    /// `proxy_pre` is the app checked to export `wasi:http/incoming-handler`.
    pub fn new(
        proxy_pre: ProxyPre<runtime::Data<State>>,
        store_builder: StoreBuilder,
        backend: Backend<Connector>,
    ) -> Self {
        Self {
            proxy_pre,
            store_builder,
            backend,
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
        let (mut parts, body) = request.into_parts();
        let body = read_body(body).await?;

        // wasi-http's `incoming-request` needs a scheme and an authority.
        let host = header_str(&parts.headers, X_CDN_REAL_HOST)
            .unwrap_or(DEFAULT_AUTHORITY)
            .to_owned();
        absolute_uri(&mut parts.uri, &host)?;

        let mut store = request_store(&self.store_builder, &self.backend, &parts.headers)?;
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

        let proxy = match self.proxy_pre.instantiate_async(&mut store).await {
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
