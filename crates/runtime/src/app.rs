use chrono::{DateTime, Utc};
use serde::de::Visitor;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smol_str::SmolStr;
use std::collections::HashMap;
use std::fmt;
use std::fmt::Formatter;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct App {
    pub binary_id: u64,
    pub max_duration: u64,
    pub mem_limit: usize,
    #[serde(default)]
    pub env: HashMap<SmolStr, SmolStr>,
    #[serde(default)]
    pub rsp_headers: HashMap<SmolStr, SmolStr>,
    #[serde(default)]
    pub log: Log,
    #[serde(default)]
    pub app_id: u64,
    pub client_id: u64,
    pub plan: SmolStr,
    #[serde(default)]
    pub status: Status,
    #[serde(default)]
    pub debug_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub secrets: Vec<SecretOption>,
    #[serde(default)]
    pub kv_stores: Vec<KvStoreOption>,
    /// Database bindings: `name` is what the app opens, `conn` the encrypted connection string.
    #[serde(default)]
    pub dbs: Vec<DbOption>,
    #[serde(default)]
    pub plan_id: u64,
    #[serde(default)]
    pub cache_mode: CacheMode,
    /// Admission priority under overload, derived from the app's plan by the
    /// control plane. Absent means [`Qos::Normal`].
    #[serde(default)]
    pub qos: Qos,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct KvStoreOption {
    /// The url
    #[serde(default)]
    pub param: SmolStr,
    #[serde(default)]
    pub name: SmolStr,
    #[serde(default)]
    pub prefix: SmolStr,
    /// Maximum **bytes** held by this store's in-process value cache (keys,
    /// values and per-entry overhead), not a number of entries: entry count
    /// cannot bound memory, since the same 25 000 entries are 2 MiB of
    /// 64-byte values or 200 MiB of 8 KiB ones.
    #[serde(default = "KvStoreOption::default_cache_size")]
    pub cache_size: u64,
    #[serde(default = "KvStoreOption::default_cache_ttl")]
    pub cache_ttl: u64,
}

impl KvStoreOption {
    /// 10 MiB. Was 25 000 *entries* until 2026-09-15; the unit changed with
    /// the cache's weigher, and the field was set nowhere in prod or preprod,
    /// so every store simply takes this default.
    fn default_cache_size() -> u64 {
        10 * 1024 * 1024
    }

    fn default_cache_ttl() -> u64 {
        60
    }
}

pub type SecretValues = Vec<SecretValue>;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SecretValue {
    pub effective_from: u64,
    pub value: String,
}

/// A database binding of the app.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DbOption {
    /// The binding name the app passes to `database.open`.
    pub name: SmolStr,
    /// The connection string, encrypted like a secret value (`SecretValue::value`, same key).
    /// The guest never sees it.
    pub conn: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SecretOption {
    pub name: SmolStr,
    pub secret_values: SecretValues,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Log {
    #[default]
    None,
    Kafka,
    Victoria,
}

#[derive(Debug, Clone, PartialEq)]
#[repr(u8)]
pub enum Status {
    Draft = 0,
    Enabled = 1,
    Disabled = 2,
    RateLimited = 3,
    Suspended = 5,
}

#[derive(Debug, Clone, PartialEq)]
#[repr(u8)]
pub enum CacheMode {
    Disabled = 0,
    Enabled = 1,
}

/// Admission priority of an app when the node is overloaded: lower tiers are
/// shed first. Ordered, so `Low < Normal < High`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Qos {
    Low = 1,
    #[default]
    Normal = 2,
    High = 3,
}

impl Qos {
    pub const ALL: [Qos; 3] = [Qos::Low, Qos::Normal, Qos::High];

    /// Dense index (`0..3`) for per-tier arrays.
    pub const fn index(self) -> usize {
        self as usize - 1
    }

    /// Metric label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Qos::Low => "low",
            Qos::Normal => "normal",
            Qos::High => "high",
        }
    }
}

struct QosVisitor;

impl<'de> Visitor<'de> for QosVisitor {
    type Value = Qos;

    fn expecting(&self, formatter: &mut Formatter) -> fmt::Result {
        formatter.write_str("QoS tier (1 = low, 2 = normal, 3 = high)")
    }

    /// Lenient on purpose, unlike `Status`: an unknown tier (`0` = unset, or a
    /// tier added by the control plane before this binary knows it) must not
    /// fail the whole app config, which would take the app offline. It falls
    /// back to `Normal`, i.e. today's behaviour.
    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(match v {
            1 => Qos::Low,
            3 => Qos::High,
            _ => Qos::Normal,
        })
    }

    /// Any value of any other type is just as unknown, so just as `Normal`:
    /// a negative number, a float, `null`, a string. Failing on it would drop
    /// the whole app on the next config refresh.
    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        match u64::try_from(v) {
            Ok(v) => self.visit_u64(v),
            Err(_) => Ok(Qos::Normal),
        }
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Qos::Normal)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Qos::Normal)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Qos::Normal)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Qos::Normal)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Qos::Normal)
    }
}

impl<'de> Deserialize<'de> for Qos {
    fn deserialize<D>(deserializer: D) -> Result<Qos, D::Error>
    where
        D: Deserializer<'de>,
    {
        // `any`, not `u64`: the tier must accept whatever the control plane
        // sends (see `QosVisitor`), and the app config is JSON, which is
        // self-describing.
        deserializer.deserialize_any(QosVisitor)
    }
}

impl Default for Status {
    fn default() -> Self {
        Self::Enabled
    }
}

impl Default for CacheMode {
    fn default() -> Self {
        Self::Disabled
    }
}

struct StatusVisitor;

impl<'de> Visitor<'de> for StatusVisitor {
    type Value = Status;

    fn expecting(&self, formatter: &mut Formatter) -> fmt::Result {
        formatter.write_str("unsigned integer value")
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        match v {
            0 => Ok(Status::Draft),
            1 => Ok(Status::Enabled),
            2 => Ok(Status::Disabled),
            3 | 4 => Ok(Status::RateLimited),
            5 => Ok(Status::Suspended),
            _ => Err(E::custom("status not in range: [0..5]")),
        }
    }
}

impl<'de> Deserialize<'de> for Status {
    fn deserialize<D>(deserializer: D) -> anyhow::Result<Status, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_u64(StatusVisitor)
    }
}

struct CacheModeVisitor;

impl<'de> Visitor<'de> for CacheModeVisitor {
    type Value = CacheMode;

    fn expecting(&self, formatter: &mut Formatter) -> fmt::Result {
        formatter.write_str("unsigned integer value (0 = disabled, 1 = enabled)")
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        match v {
            0 => Ok(CacheMode::Disabled),
            1 => Ok(CacheMode::Enabled),
            _ => Err(E::custom("cache_mode not in range: [0..1]")),
        }
    }
}

impl<'de> Deserialize<'de> for CacheMode {
    fn deserialize<D>(deserializer: D) -> Result<CacheMode, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_u64(CacheModeVisitor)
    }
}

impl Serialize for CacheMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_u8(match self {
            CacheMode::Disabled => 0,
            CacheMode::Enabled => 1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claims::{assert_err, assert_ok};
    use serde_json::json;
    use smol_str::ToSmolStr;

    #[test]
    fn test_status_deserialize() {
        assert_eq!(Status::Draft, assert_ok!(serde_json::from_str("0")));
        assert_eq!(Status::Enabled, assert_ok!(serde_json::from_str("1")));
        assert_eq!(Status::Disabled, assert_ok!(serde_json::from_str("2")));
        assert_eq!(Status::RateLimited, assert_ok!(serde_json::from_str("3")));
        assert_eq!(Status::RateLimited, assert_ok!(serde_json::from_str("4")));
        assert_eq!(Status::Suspended, assert_ok!(serde_json::from_str("5")));
        assert_err!(serde_json::from_str::<Status>("6"));
    }

    #[test]
    fn deserialize_app() {
        let json = json!({
            "binary_id": 110,
            "max_duration": 10,
            "mem_limit": 1000000,
            "rsp_headers": {"RES_HEADER_03": "03"},
            "app_id": 12345,
            "client_id": 23456,
            "plan": "test_plan",
            "plan_id": 0,
            "status": 1,
            "debug_until": "2037-01-01T12:00:27.87Z",
            "secrets":[{"name":"SECRET","secret_values":[{"effective_from":0,"value":"encrypted"}]}],
            "dbs":[{"name":"db","conn":"encrypted"}]

        });
        let json = assert_ok!(serde_json::to_string_pretty(&json));

        let expected = App {
            binary_id: 110,
            max_duration: 10,
            mem_limit: 1000000,
            env: Default::default(),
            rsp_headers: HashMap::from([("RES_HEADER_03".to_smolstr(), "03".to_smolstr())]),
            log: Default::default(),
            app_id: 12345,
            client_id: 23456,
            plan: "test_plan".to_smolstr(),
            status: Status::Enabled,
            debug_until: Some(assert_ok!("2037-01-01T12:00:27.87Z".parse())),
            secrets: vec![SecretOption {
                name: "SECRET".to_smolstr(),
                secret_values: vec![SecretValue {
                    effective_from: 0,
                    value: "encrypted".to_string(),
                }],
            }],
            kv_stores: vec![],
            dbs: vec![DbOption {
                name: "db".to_smolstr(),
                conn: "encrypted".to_string(),
            }],
            plan_id: 0,
            cache_mode: CacheMode::Disabled,
            qos: Qos::Normal,
        };

        assert_eq!(expected, assert_ok!(serde_json::from_str(&json)));
    }

    #[test]
    fn test_log_deserialize_default() {
        let log: Log = assert_ok!(serde_json::from_str("\"none\""));
        assert_eq!(log, Log::None);
    }

    #[test]
    fn test_log_deserialize_missing_defaults_to_none() {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            log: Log,
        }
        let w: Wrapper = assert_ok!(serde_json::from_str("{}"));
        assert_eq!(w.log, Log::None);
    }

    #[test]
    fn test_log_deserialize_victoria_logs() {
        let log: Log = assert_ok!(serde_json::from_str("\"victoria\""));
        assert_eq!(log, Log::Victoria);
    }

    #[test]
    fn deserialize_app_with_victoria_log() {
        let json = json!({
            "binary_id": 1,
            "max_duration": 5,
            "mem_limit": 512000,
            "app_id": 1,
            "client_id": 2,
            "plan": "basic",
            "plan_id": 0,
            "status": 1,
            "log": "victoria"
        });
        let json = assert_ok!(serde_json::to_string(&json));
        let app: App = assert_ok!(serde_json::from_str(&json));
        assert_eq!(app.log, Log::Victoria);
    }

    #[test]
    fn test_log_deserialize_invalid() {
        assert_err!(serde_json::from_str::<Log>("\"unknown\""));
    }

    #[test]
    fn test_kv_store_option_deserialize_defaults() {
        let json = r#"{
        "name": "store",
        "prefix": "pre"
    }"#;
        let kv: KvStoreOption = serde_json::from_str(json).unwrap();
        assert_eq!(kv.param, "");
        assert_eq!(kv.name, "store");
        assert_eq!(kv.prefix, "pre");
        assert_eq!(kv.cache_size, 10 * 1024 * 1024);
        assert_eq!(kv.cache_ttl, 60);
    }

    #[test]
    fn test_kv_store_option_deserialize_custom() {
        let json = r#"{
        "param": "url2",
        "name": "store2",
        "prefix": "pre2",
        "cache_size": 5000000,
        "cache_ttl": 120
    }"#;
        let kv: KvStoreOption = serde_json::from_str(json).unwrap();
        assert_eq!(kv.param, "url2");
        assert_eq!(kv.name, "store2");
        assert_eq!(kv.prefix, "pre2");
        assert_eq!(kv.cache_size, 5000000);
        assert_eq!(kv.cache_ttl, 120);
    }

    #[test]
    fn test_cache_mode_deserialize_disabled() {
        assert_eq!(
            CacheMode::Disabled,
            assert_ok!(serde_json::from_str::<CacheMode>("0"))
        );
    }

    #[test]
    fn test_cache_mode_deserialize_enabled() {
        assert_eq!(
            CacheMode::Enabled,
            assert_ok!(serde_json::from_str::<CacheMode>("1"))
        );
    }

    #[test]
    fn test_cache_mode_deserialize_out_of_range() {
        assert_err!(serde_json::from_str::<CacheMode>("2"));
        assert_err!(serde_json::from_str::<CacheMode>("255"));
    }

    #[test]
    fn test_cache_mode_deserialize_invalid_type() {
        // Strings are not accepted - only unsigned integers
        assert_err!(serde_json::from_str::<CacheMode>("\"enabled\""));
        assert_err!(serde_json::from_str::<CacheMode>("true"));
    }

    #[test]
    fn test_cache_mode_default_is_disabled() {
        assert_eq!(CacheMode::default(), CacheMode::Disabled);
    }

    #[test]
    fn test_cache_mode_serialize() {
        assert_eq!("0", assert_ok!(serde_json::to_string(&CacheMode::Disabled)));
        assert_eq!("1", assert_ok!(serde_json::to_string(&CacheMode::Enabled)));
    }

    #[test]
    fn test_cache_mode_roundtrip() {
        for mode in [CacheMode::Disabled, CacheMode::Enabled] {
            let serialized = assert_ok!(serde_json::to_string(&mode));
            let deserialized: CacheMode = assert_ok!(serde_json::from_str(&serialized));
            assert_eq!(mode, deserialized);
        }
    }

    #[test]
    fn test_cache_mode_default_when_missing() {
        // Verify `#[serde(default)]` on App.cache_mode works
        let json = json!({
            "binary_id": 1,
            "max_duration": 5,
            "mem_limit": 512000,
            "app_id": 1,
            "client_id": 2,
            "plan": "basic",
        });
        let json = assert_ok!(serde_json::to_string(&json));
        let app: App = assert_ok!(serde_json::from_str(&json));
        assert_eq!(app.cache_mode, CacheMode::Disabled);
    }

    #[test]
    fn test_cache_mode_explicit_enabled_in_app() {
        let json = json!({
            "binary_id": 1,
            "max_duration": 5,
            "mem_limit": 512000,
            "app_id": 1,
            "client_id": 2,
            "plan": "basic",
            "cache_mode": 1,
        });
        let json = assert_ok!(serde_json::to_string(&json));
        let app: App = assert_ok!(serde_json::from_str(&json));
        assert_eq!(app.cache_mode, CacheMode::Enabled);
    }

    #[test]
    fn test_qos_deserialize() {
        assert_eq!(Qos::Low, assert_ok!(serde_json::from_str("1")));
        assert_eq!(Qos::Normal, assert_ok!(serde_json::from_str("2")));
        assert_eq!(Qos::High, assert_ok!(serde_json::from_str("3")));
    }

    #[test]
    fn test_qos_unknown_falls_back_to_normal() {
        // `0` (unset) and tiers this binary does not know must not fail the app.
        assert_eq!(Qos::Normal, assert_ok!(serde_json::from_str("0")));
        assert_eq!(Qos::Normal, assert_ok!(serde_json::from_str("4")));
        assert_eq!(Qos::Normal, assert_ok!(serde_json::from_str("255")));
    }

    #[test]
    fn test_qos_other_types_fall_back_to_normal() {
        // Negative numbers, floats, null, strings, booleans: none may fail
        // the app config.
        for value in [
            "-1",
            "-9223372036854775808",
            "1.5",
            "null",
            "\"high\"",
            "true",
        ] {
            assert_eq!(
                Qos::Normal,
                assert_ok!(serde_json::from_str::<Qos>(value)),
                "{value}"
            );
        }
    }

    #[test]
    fn test_qos_null_in_app_config_is_normal() {
        let json = json!({
            "binary_id": 1,
            "max_duration": 5,
            "mem_limit": 512000,
            "app_id": 1,
            "client_id": 2,
            "plan": "basic",
            "qos": null,
        });
        let app: App = assert_ok!(serde_json::from_value(json));
        assert_eq!(app.qos, Qos::Normal);
        let json = json!({
            "binary_id": 1,
            "max_duration": 5,
            "mem_limit": 512000,
            "app_id": 1,
            "client_id": 2,
            "plan": "basic",
            "qos": -1,
        });
        let app: App = assert_ok!(serde_json::from_value(json));
        assert_eq!(app.qos, Qos::Normal);
    }

    #[test]
    fn test_qos_order_and_index() {
        assert!(Qos::Low < Qos::Normal && Qos::Normal < Qos::High);
        for (i, qos) in Qos::ALL.into_iter().enumerate() {
            assert_eq!(qos.index(), i);
        }
    }

    #[test]
    fn test_qos_default_when_missing() {
        let json = json!({
            "binary_id": 1,
            "max_duration": 5,
            "mem_limit": 512000,
            "app_id": 1,
            "client_id": 2,
            "plan": "basic",
        });
        let json = assert_ok!(serde_json::to_string(&json));
        let app: App = assert_ok!(serde_json::from_str(&json));
        assert_eq!(app.qos, Qos::Normal);
    }
}
