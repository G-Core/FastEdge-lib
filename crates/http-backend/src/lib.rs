//! Outbound HTTP for apps (`gcore:fastedge/http-client`).
//!
//! This crate holds what every embedder shares — the outbound-request log and statistics
//! traits ([`access_log`], [`stats`]) and the wire plumbing ([`request_builder`], [`send`]) —
//! and [`Backend`], the direct implementation `fastedge-run` uses: a request goes to the host
//! the app named, as the app made it. The edge sends app requests through its own backend
//! proxy instead; that implementation is not part of this repository.

pub mod access_log;
pub mod stats;

use anyhow::Result;
use http::{HeaderMap, HeaderName, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::Connect;
use hyper_util::rt::TokioExecutor;
use std::time::Duration;
use tracing::{debug, trace, warn};

use reactor::gcore::fastedge::{
    http::{Error as HttpError, Method, Request, Response},
    http_client::Host,
};

/// Request header naming the host an inbound request was made to.
pub const SERVER_NAME_HEADER: &str = "server_name";

/// The app's outbound client: requests leave unchanged, to the host in their URL.
#[derive(Clone)]
pub struct Backend<C> {
    client: Client<C, Full<Bytes>>,
    /// Inbound headers passed on to outbound requests, by name.
    propagate_header_names: Vec<HeaderName>,
    /// Those headers of the request being served.
    propagate_headers: HeaderMap,
}

impl<C> Backend<C>
where
    C: Connect + Clone,
{
    /// `propagate_header_names` are the inbound request headers every outbound request
    /// inherits unless the app sets them itself.
    pub fn new(connector: C, propagate_header_names: Vec<HeaderName>) -> Self {
        let client = Client::builder(TokioExecutor::new())
            .set_host(false)
            .pool_idle_timeout(Duration::from_secs(30))
            .build(connector);
        Self {
            client,
            propagate_header_names,
            propagate_headers: HeaderMap::new(),
        }
    }
}

impl<C> Backend<C> {
    /// Takes the headers to propagate from the inbound request being served.
    pub fn propagate_headers(&mut self, headers: HeaderMap) {
        self.propagate_headers = headers
            .into_iter()
            .filter_map(|(name, value)| Some((name?, value)))
            .filter(|(name, _)| self.propagate_header_names.contains(name))
            .collect();
    }

    fn make_request(&self, req: Request) -> Result<http::Request<Full<Bytes>>> {
        let mut headers = req.headers;
        for (name, value) in &self.propagate_headers {
            if let Ok(value) = value.to_str()
                && !has_header(&headers, name.as_str())
            {
                headers.push((name.to_string(), value.to_string()));
            }
        }
        // The client does not set `Host`: take it from the URL unless the app set one.
        if !has_header(&headers, header::HOST.as_str())
            && let Ok(uri) = req.uri.parse::<Uri>()
            && let Some(authority) = uri.authority()
        {
            let host = match authority.port() {
                Some(port) => format!("{}:{}", authority.host(), port),
                None => authority.host().to_string(),
            };
            headers.push((header::HOST.to_string(), host));
        }

        let builder = headers
            .into_iter()
            .fold(request_builder(&req.method, req.uri), |builder, (k, v)| {
                builder.header(k, v)
            });
        debug!("request builder: {:?}", builder);
        Ok(builder.body(Full::new(Bytes::from(req.body.unwrap_or_default())))?)
    }
}

impl<C> Host for Backend<C>
where
    C: Connect + Clone + Send + Sync + 'static,
{
    async fn send_request(&mut self, req: Request) -> Result<Response, HttpError> {
        let request = self.make_request(req).map_err(|error| {
            warn!(cause=?error, "making outbound request");
            HttpError::RequestError
        })?;
        send(&self.client, request).await
    }
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

/// An `http` request builder for an app request's method and URL.
pub fn request_builder<U>(method: &Method, uri: U) -> http::request::Builder
where
    Uri: TryFrom<U>,
    <Uri as TryFrom<U>>::Error: Into<http::Error>,
{
    let method = match method {
        Method::Get => http::Method::GET,
        Method::Post => http::Method::POST,
        Method::Put => http::Method::PUT,
        Method::Delete => http::Method::DELETE,
        Method::Head => http::Method::HEAD,
        Method::Patch => http::Method::PATCH,
        Method::Options => http::Method::OPTIONS,
    };
    http::Request::builder().method(method).uri(uri)
}

/// Sends `request` and reads the whole response, as the app's `http-client` response.
pub async fn send<C>(
    client: &Client<C, Full<Bytes>>,
    request: http::Request<Full<Bytes>>,
) -> Result<Response, HttpError>
where
    C: Connect + Clone + Send + Sync + 'static,
{
    let res = client.request(request).await.map_err(|error| {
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

    let body_bytes = body
        .collect()
        .await
        .map_err(|error| {
            warn!(cause=?error, "receiving body from backend");
            HttpError::RequestError
        })?
        .to_bytes();
    let body = Some(body_bytes.to_vec());

    trace!(?status, ?headers, len = body_bytes.len(), "reply");

    Ok(Response {
        status,
        headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use claims::assert_ok;

    type MockBackend = Backend<mock_http_connector::Connector>;

    fn backend(propagate: &[&str]) -> MockBackend {
        let connector = mock_http_connector::Connector::builder().build();
        Backend::new(
            connector,
            propagate.iter().map(|name| name.parse().unwrap()).collect(),
        )
    }

    fn request(uri: &str, headers: &[(&str, &str)]) -> Request {
        Request {
            method: Method::Get,
            uri: uri.to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: None,
        }
    }

    #[tokio::test]
    async fn request_goes_to_the_host_the_app_named() {
        let mut builder = mock_http_connector::Connector::builder();
        builder
            .expect()
            .times(1)
            .with_method(http::Method::GET)
            .with_uri("http://example.com/path")
            .with_header("host", "example.com")
            .with_header("header01", "01")
            .returning("OK")
            .unwrap();
        let mut backend: MockBackend = Backend::new(builder.build(), vec![]);

        let req = request("http://example.com/path", &[("header01", "01")]);
        let res = assert_ok!(backend.send_request(req).await);
        assert_eq!(res.status, 200);
        assert_eq!(res.body.as_deref(), Some(b"OK".as_slice()));
    }

    /// No host filtering: a local test origin is a legitimate target for fastedge-run.
    #[tokio::test]
    async fn private_hosts_are_allowed() {
        let req = request("http://192.168.1.1:8080/api", &[]);
        let out = assert_ok!(backend(&[]).make_request(req));
        assert_eq!(out.uri(), "http://192.168.1.1:8080/api");
        assert_eq!(out.headers()["host"], "192.168.1.1:8080");
    }

    #[tokio::test]
    async fn host_header_of_the_app_is_kept() {
        let req = request("http://example.com/", &[("Host", "other.test")]);
        let out = assert_ok!(backend(&[]).make_request(req));
        assert_eq!(out.headers().get_all("host").iter().count(), 1);
        assert_eq!(out.headers()["host"], "other.test");
    }

    #[tokio::test]
    async fn propagated_headers_are_a_fallback() {
        let mut inbound = HeaderMap::new();
        inbound.insert("content-type", "from-inbound".parse().unwrap());
        inbound.insert("traceparent", "00-trace".parse().unwrap());
        inbound.insert("cookie", "not-propagated".parse().unwrap());
        let mut backend = backend(&["content-type", "traceparent"]);
        backend.propagate_headers(inbound);

        let req = request("http://example.com/", &[("Content-Type", "from-app")]);
        let out = assert_ok!(backend.make_request(req));
        assert_eq!(out.headers()["content-type"], "from-app");
        assert_eq!(out.headers()["traceparent"], "00-trace");
        assert!(!out.headers().contains_key("cookie"));
    }
}
