//! Test guest on the standard `wasi:http` proxy world. Same routes as `http-handler-app`:
//!
//! * `/headers` — 200, the request headers as `name: value` lines
//! * `/fetch`   — GET the URL in the `x-fetch-url` header, answer with the origin's status and body
//! * `/sleep`   — sleep past any execution budget
//! * `/loop`    — spin past any execution budget, without a host call
//! * `/alloc`   — allocate past any memory limit
//! * else       — 200 `ok`

use wasi::http::outgoing_handler;
use wasi::http::types::{
    Fields, IncomingBody, IncomingRequest, Method, OutgoingBody, OutgoingRequest, OutgoingResponse,
    ResponseOutparam, Scheme,
};

struct App;

impl wasi::exports::http::incoming_handler::Guest for App {
    fn handle(request: IncomingRequest, out: ResponseOutparam) {
        let path_with_query = request.path_with_query().unwrap_or_default();
        let path = path_with_query.split('?').next().unwrap_or_default();
        let (status, body) = if path.ends_with("/headers") {
            let body: String = request
                .headers()
                .entries()
                .iter()
                .map(|(name, value)| format!("{name}: {}\n", String::from_utf8_lossy(value)))
                .collect();
            (200, body.into_bytes())
        } else if path.ends_with("/fetch") {
            fetch(&request)
        } else if path.ends_with("/sleep") {
            std::thread::sleep(std::time::Duration::from_secs(3600));
            (200, b"woke up".to_vec())
        } else if path.ends_with("/loop") {
            let mut n = 0u64;
            loop {
                n = std::hint::black_box(n.wrapping_add(1));
            }
        } else if path.ends_with("/alloc") {
            let mut hog: Vec<Vec<u8>> = Vec::new();
            loop {
                hog.push(vec![1u8; 1 << 20]);
            }
        } else {
            (200, b"ok".to_vec())
        };
        respond(out, status, &body);
    }
}

fn fetch(request: &IncomingRequest) -> (u16, Vec<u8>) {
    let Some(url) = request.headers().get("x-fetch-url").into_iter().next() else {
        return (400, b"no x-fetch-url".to_vec());
    };
    let url = String::from_utf8_lossy(&url).into_owned();
    // `http://authority/path`
    let rest = url.trim_start_matches("http://");
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };

    let headers = Fields::new();
    headers.append("x-from-app", b"1").unwrap();
    headers.append("x-both", b"from-app").unwrap();
    let outbound = OutgoingRequest::new(headers);
    outbound.set_method(&Method::Get).unwrap();
    outbound.set_scheme(Some(&Scheme::Http)).unwrap();
    outbound.set_authority(Some(authority)).unwrap();
    outbound.set_path_with_query(Some(path)).unwrap();

    let future = match outgoing_handler::handle(outbound, None) {
        Ok(future) => future,
        Err(error) => return (502, format!("{error:?}").into_bytes()),
    };
    future.subscribe().block();
    let response = match future.get() {
        Some(Ok(Ok(response))) => response,
        other => {
            return (
                502,
                format!("{:?}", other.map(|r| r.map(|r| r.map(|_| ())))).into_bytes(),
            );
        }
    };
    let status = response.status();
    let incoming = response.consume().unwrap();
    let mut body = Vec::new();
    {
        let stream = incoming.stream().unwrap();
        while let Ok(chunk) = stream.blocking_read(64 * 1024) {
            body.extend_from_slice(&chunk);
        }
    }
    let _trailers = IncomingBody::finish(incoming);
    (status, body)
}

fn respond(out: ResponseOutparam, status: u16, body: &[u8]) {
    let headers = Fields::new();
    headers.append("x-fixture", b"wasi-http").unwrap();
    let response = OutgoingResponse::new(headers);
    response.set_status_code(status).unwrap();
    let outgoing = response.body().unwrap();
    ResponseOutparam::set(out, Ok(response));
    {
        let stream = outgoing.write().unwrap();
        for chunk in body.chunks(4096) {
            stream.blocking_write_and_flush(chunk).unwrap();
        }
    }
    OutgoingBody::finish(outgoing, None).unwrap();
}

wasi::http::proxy::export!(App);
