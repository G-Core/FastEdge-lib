//! Test guest on the FastEdge `http-handler` interface. The request path picks what it does:
//!
//! * `/headers` — 200, the request headers as `name: value` lines
//! * `/fetch`   — GET the URL in the `x-fetch-url` header, answer with the origin's status and body
//! * `/sleep`   — sleep past any execution budget
//! * `/loop`    — spin past any execution budget, without a host call
//! * `/alloc`   — allocate past any memory limit
//! * else       — 200 `ok`

wit_bindgen::generate!({
    world: "reactor",
    path: "../../crates/reactor/wit",
});

use exports::gcore::fastedge::http_handler::Guest;
use gcore::fastedge::http::{Method, Request, Response};
use gcore::fastedge::http_client;

struct App;

impl Guest for App {
    fn process(req: Request) -> Response {
        let path = req.uri.split('?').next().unwrap_or_default();
        if path.ends_with("/headers") {
            let body: String = req
                .headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}\n"))
                .collect();
            respond(200, body.into_bytes())
        } else if path.ends_with("/fetch") {
            fetch(&req)
        } else if path.ends_with("/sleep") {
            std::thread::sleep(std::time::Duration::from_secs(3600));
            respond(200, b"woke up".to_vec())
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
            respond(200, b"ok".to_vec())
        }
    }
}

fn fetch(req: &Request) -> Response {
    let Some((_, url)) = req.headers.iter().find(|(name, _)| name == "x-fetch-url") else {
        return respond(400, b"no x-fetch-url".to_vec());
    };
    let outbound = Request {
        method: Method::Get,
        uri: url.clone(),
        headers: vec![
            ("x-from-app".to_string(), "1".to_string()),
            ("x-both".to_string(), "from-app".to_string()),
        ],
        body: None,
    };
    match http_client::send_request(&outbound) {
        Ok(response) => respond(response.status, response.body.unwrap_or_default()),
        Err(error) => respond(502, format!("{error:?}").into_bytes()),
    }
}

fn respond(status: u16, body: Vec<u8>) -> Response {
    Response {
        status,
        headers: Some(vec![("x-fixture".to_string(), "http-handler".to_string())]),
        body: Some(body),
    }
}

export!(App);
