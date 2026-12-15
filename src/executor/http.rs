//! Runs a request through the app's `gcore:fastedge/http-handler` export.

use super::{
    X_CDN_REAL_HOST, absolute_uri, instantiation_error, log_to_app, read_body, request_store,
};
use crate::http::{Connector, State, header_str};
use anyhow::{anyhow, bail};
use http::{Method, Request, Response, StatusCode};
use http_backend::Backend;
use http_body_util::{BodyExt, Full};
use hyper::body::Body;
use reactor::gcore::fastedge;
use runtime::InstancePre;
use runtime::store::StoreBuilder;
use std::time::Duration;
use wasmtime::component::Component;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

const HTTP_HANDLER: &str = "gcore:fastedge/http-handler";
const PROCESS: &str = "process";

/// Executor of apps built on the FastEdge `http-handler` interface.
#[derive(Clone)]
pub struct HttpExecutor {
    instance_pre: InstancePre<State>,
    store_builder: StoreBuilder,
    backend: Backend<Connector>,
}

impl HttpExecutor {
    /// Whether `component` exports the `http-handler` interface this executor calls.
    pub fn is_exported_by(component: &Component) -> bool {
        component
            .get_export_index(None, HTTP_HANDLER)
            .and_then(|handler| component.get_export_index(Some(&handler), PROCESS))
            .is_some()
    }

    pub fn new(
        instance_pre: InstancePre<State>,
        store_builder: StoreBuilder,
        backend: Backend<Connector>,
    ) -> Self {
        Self {
            instance_pre,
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

        let mut store = request_store(&self.store_builder, &self.backend, &parts.headers)?;
        let instance = match self.instance_pre.instantiate_async(&mut store).await {
            Ok(instance) => instance,
            Err(error) => return Err(instantiation_error(&store, error.into())),
        };
        let handler = instance.get_export_index(&mut store, None, HTTP_HANDLER);
        let process = instance
            .get_export_index(&mut store, handler.as_ref(), PROCESS)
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
    fn unsupported_method_is_an_error() {
        assert!(to_fastedge_method(&Method::GET).is_ok());
        assert!(to_fastedge_method(&Method::TRACE).is_err());
    }
}
