use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use crate::executor;
use crate::executor::{HttpExecutor, X_CDN_REAL_HOST};
use crate::state::HttpState;
use ::http::{HeaderMap, Request, Response, Uri, header};
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use http_backend::Backend;
use http_body_util::BodyExt;
use runtime::util::stats::{StatsTimer, StatsVisitor};
use runtime::{InstancePre, store::StoreBuilder};
use smol_str::SmolStr;
use tracing::Instrument;
use wasmtime_wasi_http::WasiHttpView;
use wasmtime_wasi_http::p2::bindings::ProxyPre;
use wasmtime_wasi_http::p2::bindings::http::types::Scheme;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

/// Execute context used by ['HttpService']
#[derive(Clone)]
pub struct WasiHttpExecutorImpl<C: 'static> {
    instance_pre: InstancePre<HttpState<C>>,
    store_builder: StoreBuilder,
    backend: Backend<C>,
    epoch_exclude_http_wait: bool,
    app_id: u64,
}

#[async_trait]
impl<C> HttpExecutor for WasiHttpExecutorImpl<C>
where
    C: Clone + Send + Sync + 'static,
{
    async fn execute<B>(
        self,
        req: Request<B>,
        stats: Arc<dyn StatsVisitor>,
    ) -> anyhow::Result<Response<HyperOutgoingBody>>
    where
        B: BodyExt<Data = bytes::Bytes> + Send + 'static,
    {
        // Start timing for stats
        let stats_timer = StatsTimer::new(stats.clone());

        let (sender, receiver) = tokio::sync::oneshot::channel();
        let (mut parts, body) = req.into_parts();

        let backend_hostname = self
            .backend
            .hostname()
            .context("backend hostname must be set")?;
        let backend_host_header = backend_hostname.parse().context("invalid hostname")?;
        let hostname = resolve_authority(&parts.headers, backend_hostname);

        // Promote a relative request URI (origin-form from hyper, e.g. `/foo`)
        // to an absolute URI so the wasi-http `incoming-request` resource
        // exposes a valid scheme + authority to the guest. `Uri::from_parts`
        // also requires authority once a scheme is set, so both fields must be
        // populated together.
        if parts.uri.scheme().is_none() {
            let mut uparts = parts.uri.clone().into_parts();
            uparts.scheme = Some(::http::uri::Scheme::HTTP);
            if uparts.authority.is_none() {
                uparts.authority = hostname.parse().ok()
            }
            parts.uri = Uri::from_parts(uparts)?;
        }

        // Pass the request body through to wasi:http as a stream. Buffering it
        // here would duplicate the full request in host memory before guest code
        // has a chance to consume it.
        let body = body.map_err(|_| {
            wasmtime_wasi_http::Error::Connect(std::io::Error::other(
                "incoming request body read failed",
            ))
        });

        let properties = executor::get_properties(&parts.headers);
        let mut store_builder = self
            .store_builder
            .with_properties(properties)
            .epoch_exclude_http_wait(self.epoch_exclude_http_wait);
        let epoch_pause_ms = self
            .epoch_exclude_http_wait
            .then(|| Arc::new(AtomicU64::new(0)));
        if let Some(counter) = epoch_pause_ms.clone() {
            // Shared counter so host calls implemented in `http-backend`
            // can also refund epoch ticks via the Store callback.
            store_builder = store_builder.epoch_pause_ms(counter);
        }
        let mut http_backend = self.backend;
        http_backend.set_app_id(self.app_id);
        if let Some(traceparent) = parts
            .headers
            .get(executor::TRACEPARENT)
            .and_then(|v| v.to_str().ok())
        {
            http_backend.set_traceparent(traceparent.into());
        }
        http_backend.epoch_exclude_http_wait(self.epoch_exclude_http_wait);
        if let Some(counter) = epoch_pause_ms {
            http_backend.set_epoch_pause_ms(counter);
        }

        if let Some(cdn_real_host) = parts
            .headers
            .get(X_CDN_REAL_HOST)
            .and_then(|v| v.to_str().ok())
        {
            http_backend.set_cdn_real_host(cdn_real_host.into());
        }

        http_backend
            .propagate_headers(parts.headers.clone())
            .context("propagate headers")?;

        let propagate_header_names = http_backend.propagate_header_names();
        let mut propagate_headers: HeaderMap = parts
            .headers
            .iter()
            .filter_map(|(k, v)| {
                if propagate_header_names.contains(k) {
                    Some((k.to_owned(), v.to_owned()))
                } else {
                    None
                }
            })
            .collect();

        propagate_headers.insert(header::HOST, backend_host_header);

        let backend_uri = http_backend.uri();
        let state = HttpState {
            http_backend,
            uri: backend_uri,
            propagate_headers,
            stats: stats.clone(),
        };

        let mut store = store_builder.build(state).context("store build")?;
        let instance_pre = self.instance_pre.clone();

        let request = Request::from_parts(parts, body);
        let req = store
            .data_mut()
            .http()
            .new_incoming_request(Scheme::Http, request)
            .map_err(anyhow::Error::from)
            .context("new incoming request")?;
        let out = store
            .data_mut()
            .http()
            .new_response_outparam(sender)
            .map_err(anyhow::Error::from)
            .context("new response outparam")?;
        let proxy_pre = ProxyPre::new(instance_pre)?;

        let proxy = match proxy_pre.instantiate_async(&mut store).await {
            Ok(proxy) => proxy,
            Err(error) => {
                // A denied memory growth during instantiation (e.g. the module's
                // declared minimum memory exceeds `mem_limit`) is recorded by the
                // limiter; classify it as out-of-memory instead of a generic error.
                if store.is_oom() {
                    return Err(runtime::store::OutOfMemory(error.into()).into());
                }
                return Err(error.into());
            }
        };

        let task_stats = stats.clone();
        let task = tokio::task::spawn(
            async move {
                let duration = Duration::from_millis(store.data().timeout);
                let exec_result = match tokio::time::timeout(
                    duration,
                    proxy
                        .wasi_http_incoming_handler()
                        .call_handle(&mut store, req, out),
                )
                .await
                {
                    // Convert into `anyhow::Error` here so the task's error type
                    // stays what `fail_reason_of`/`map_err` classify. The
                    // conversion rebuilds the context chain, so `root_cause()`
                    // still downcasts to `wasmtime::Trap`.
                    Ok(inner) => inner.map_err(anyhow::Error::from),
                    // tokio timeout elapsed (outer deadline hit).
                    Err(elapsed) => Err(elapsed.into()),
                };
                if let Err(e) = exec_result {
                    // Record the failure reason on the shared stats. The response
                    // headers may already have been flushed (the guest called
                    // `response-outparam::set` before trapping mid-body), in which
                    // case `receiver.await` already returned `Ok` and the request
                    // would otherwise be accounted in stats as a successful `200`.
                    // Setting `fail_reason` makes the stats row reflect the actual
                    // failure. See `crate::fail_reason_of`.
                    task_stats.fail_reason(crate::fail_reason_of(&e) as i32);
                    // log to application logger  error
                    if let Some(ref logger) = store.data().logger {
                        logger.write_msg(format!("Execution error: {}", e)).await;
                    }
                    return Err(e);
                };

                drop(stats_timer); // Stop timing for stats
                task_stats.memory_used(store.memory_used() as u64);

                Ok(())
            }
            .in_current_span(),
        );

        match receiver.await {
            Ok(Ok(response)) => {
                // The response headers are already on their way to the client, so a
                // later failure of the task (e.g. an epoch interrupt while streaming
                // the body) can no longer be propagated to the caller. This watcher
                // is the only place it can be reported.
                //
                // It is spawned *only* on this path. On every other path the error
                // still reaches the caller and is logged upstream, so watching here
                // as well would log the same failure twice.
                tokio::task::spawn(
                    async move {
                        match task.await {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => tracing::warn!(cause=?e, "incoming handler"),
                            // Panic or cancellation. Nothing else observes the task
                            // once headers are flushed, so report it here too.
                            Err(e) => tracing::warn!(cause=?e, "incoming handler task"),
                        }
                    }
                    .in_current_span(),
                );
                stats.status_code(response.status().as_u16());
                Ok(response)
            }
            // The guest set an error response, which is returned to the caller
            // below - so the task must not log it as well. Dropping the handle only
            // detaches the task: it still runs to completion and still records
            // `fail_reason` on the shared stats.
            Ok(Err(error)) => Err(error.into()),
            Err(_) => {
                let e = match task.await {
                    // The guest returned without ever setting the outparam, so there
                    // is no task error to attribute. Synthesise one rather than
                    // asserting the task failed, which would panic on this path.
                    Ok(Ok(())) => anyhow!("handler completed without setting a response"),
                    Ok(Err(e)) => e,
                    Err(e) => e.into(),
                };
                // Attach context instead of formatting `e` into a new message so the
                // source chain is preserved: `map_err`/`fail_reason_of` rely on
                // `root_cause()` downcasting to `wasmtime::Trap` / `Elapsed` to
                // classify timeouts. Flattening it into a string made every failure
                // here look like a generic execute error (530 instead of 532).
                Err(e).context("guest never invoked `response-outparam::set` method")
            }
        }
    }
}

impl<C> WasiHttpExecutorImpl<C>
where
    C: Clone + Send + Sync + 'static,
{
    pub fn new(
        instance_pre: InstancePre<HttpState<C>>,
        store_builder: StoreBuilder,
        backend: Backend<C>,
        epoch_exclude_http_wait: bool,
        app_id: u64,
    ) -> Self {
        Self {
            instance_pre,
            store_builder,
            backend,
            epoch_exclude_http_wait,
            app_id,
        }
    }
}

/// Resolve the authority used to absolutize the incoming request URI.
///
/// Precedence:
/// 1. `x-cdn-real-host` request header (if set and valid UTF-8).
/// 2. The backend's configured hostname stripped to its parent domain
///    (e.g. `app.example.com` -> `example.com`).
/// 3. The backend's configured hostname as-is when it contains no dot.
fn resolve_authority(headers: &HeaderMap, backend_hostname: SmolStr) -> SmolStr {
    headers
        .get(X_CDN_REAL_HOST)
        .and_then(|v| v.to_str().ok())
        .map(SmolStr::from)
        .unwrap_or_else(|| match backend_hostname.find('.') {
            None => backend_hostname,
            Some(i) => {
                let (_, domain) = backend_hostname.split_at(i + 1);
                SmolStr::from(domain)
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::http::HeaderValue;

    fn headers_with_real_host(host: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(X_CDN_REAL_HOST, host.parse().unwrap());
        h
    }

    /// `x-cdn-real-host` wins over the backend hostname.
    #[test]
    fn resolve_authority_prefers_real_host_header() {
        let headers = headers_with_real_host("override.test.com");
        let authority = resolve_authority(&headers, SmolStr::from("backend.example.com"));
        assert_eq!(authority, "override.test.com");
    }

    /// Without the header, the backend hostname is stripped to its parent domain.
    #[test]
    fn resolve_authority_falls_back_to_parent_domain() {
        let headers = HeaderMap::new();
        let authority = resolve_authority(&headers, SmolStr::from("app.example.com"));
        assert_eq!(authority, "example.com");
    }

    /// Multi-level subdomains: only the leftmost label is removed.
    #[test]
    fn resolve_authority_strips_only_leftmost_label() {
        let headers = HeaderMap::new();
        let authority = resolve_authority(&headers, SmolStr::from("a.b.c.example.com"));
        assert_eq!(authority, "b.c.example.com");
    }

    /// Single-label hostnames have no dot, so they're returned unchanged.
    #[test]
    fn resolve_authority_keeps_single_label_host() {
        let headers = HeaderMap::new();
        let authority = resolve_authority(&headers, SmolStr::from("localhost"));
        assert_eq!(authority, "localhost");
    }

    /// Non-UTF-8 header value is silently ignored: behaves like a missing header.
    #[test]
    fn resolve_authority_ignores_non_utf8_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            X_CDN_REAL_HOST,
            HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        let authority = resolve_authority(&headers, SmolStr::from("backend.example.com"));
        assert_eq!(authority, "example.com");
    }
}
