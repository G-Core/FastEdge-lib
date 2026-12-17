//! The app `fastedge-run` serves, as its command line and dotenv files describe it.

use smol_str::SmolStr;
use std::collections::HashMap;

/// Limits and bindings of the app.
#[derive(Clone)]
pub struct App {
    /// Execution budget, in epoch ticks.
    pub max_duration: u64,
    /// Linear memory limit, in bytes.
    pub mem_limit: usize,
    pub env: HashMap<SmolStr, SmolStr>,
    /// Headers added to every response.
    pub rsp_headers: HashMap<SmolStr, SmolStr>,
    pub secrets: Vec<SecretOption>,
    pub kv_stores: Vec<KvStoreOption>,
}

/// A KV store the app may open by `name`.
#[derive(Clone)]
pub struct KvStoreOption {
    pub name: SmolStr,
    /// What backs the store: a `redis://` URL, or its name in the storage service.
    pub param: SmolStr,
}

/// A secret and its slots.
#[derive(Clone)]
pub struct SecretOption {
    pub name: SmolStr,
    pub secret_values: Vec<SecretValue>,
}

/// One slot of a secret: `value` applies from `effective_from` on.
#[derive(Clone, Debug, PartialEq)]
pub struct SecretValue {
    pub effective_from: u64,
    pub value: String,
}
