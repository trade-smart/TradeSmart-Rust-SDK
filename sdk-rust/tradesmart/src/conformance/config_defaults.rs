//! `config_defaults.json`: every case through [`ClientConfig::from_map`]. The strings `NaN`, `Infinity` and
//! `-Infinity` stand for those floats; a `user_agent` of `tradesmart-python/<version>` stands for this SDK's own.

use super::skips;
use std::time::Duration;

use crate::config::{ClientConfig, ConfigValue, RateLimitMode};
use crate::raw::RawValue;
use crate::testsupport::{load_vectors, object, string};

pub(super) fn to_config_value(case: &str, raw: &RawValue) -> ConfigValue {
    match raw {
        RawValue::Null => ConfigValue::Null,
        RawValue::Bool(b) => ConfigValue::Bool(*b),
        RawValue::Number(n) => {
            let text = n.as_str();
            if text.contains(['.', 'e', 'E']) {
                ConfigValue::Float(text.parse().unwrap())
            } else {
                ConfigValue::Int(text.parse().unwrap())
            }
        }
        RawValue::String(s) => match s.as_str() {
            "NaN" => ConfigValue::Float(f64::NAN),
            "Infinity" => ConfigValue::Float(f64::INFINITY),
            "-Infinity" => ConfigValue::Float(f64::NEG_INFINITY),
            _ => ConfigValue::Text(s.clone()),
        },
        other => panic!("{case}: unsupported override {other:?}"),
    }
}

fn secs(case: &str, field: &str, got: Duration, want: &RawValue) {
    let RawValue::Number(n) = want else {
        panic!("{case}: {field}: expected {want:?}")
    };
    let want = Duration::try_from_secs_f64(n.as_str().parse().unwrap()).unwrap();
    assert_eq!(got, want, "{case}: {field}");
}

fn int(case: &str, field: &str, got: u64, want: &RawValue) {
    let RawValue::Number(n) = want else {
        panic!("{case}: {field}: expected {want:?}")
    };
    assert_eq!(got.to_string(), n.as_str(), "{case}: {field}");
}

fn text(case: &str, field: &str, got: Option<&str>, want: &RawValue) {
    match want {
        RawValue::Null => assert_eq!(got, None, "{case}: {field}"),
        RawValue::String(s) => {
            let want = s.replace("tradesmart-python/<version>", "tradesmart-rust/2.4.0");
            assert_eq!(got, Some(want.as_str()), "{case}: {field}");
        }
        other => panic!("{case}: {field}: expected {other:?}"),
    }
}

fn flag(case: &str, field: &str, got: bool, want: &RawValue) {
    assert_eq!(&RawValue::Bool(got), want, "{case}: {field}");
}

fn check_field(case: &str, cfg: &ClientConfig, field: &str, want: &RawValue) {
    match field {
        "base_url" => text(case, field, Some(&cfg.base_url), want),
        "ws_url" => text(case, field, Some(&cfg.ws_url), want),
        "authorize_url" => text(case, field, Some(&cfg.authorize_url), want),
        "script_master_base_url" => text(case, field, Some(&cfg.script_master_base_url), want),
        "connect_timeout" => secs(case, field, cfg.connect_timeout, want),
        "read_timeout" => secs(case, field, cfg.read_timeout, want),
        "max_retries" => int(case, field, cfg.max_retries.into(), want),
        "backoff_base" => secs(case, field, cfg.backoff_base, want),
        "backoff_cap" => secs(case, field, cfg.backoff_cap, want),
        "rate_limit_mode" => {
            let got = match cfg.rate_limit_mode {
                RateLimitMode::Wait => "wait",
                RateLimitMode::Raise => "raise",
            };
            text(case, field, Some(got), want);
        }
        "order_rate_limit_max_wait" => secs(case, field, cfg.order_rate_limit_max_wait, want),
        "order_rate_limit_per_second" => {
            int(case, field, cfg.order_rate_limit_per_second.into(), want);
        }
        "order_rate_limit_per_minute" => {
            int(case, field, cfg.order_rate_limit_per_minute.into(), want);
        }
        "algo_id" => text(case, field, cfg.algo_id.as_deref(), want),
        "user_agent" => text(case, field, Some(&cfg.user_agent), want),
        "log_payloads" => flag(case, field, cfg.log_payloads, want),
        "check_token_expiry" => flag(case, field, cfg.check_token_expiry, want),
        "heartbeat_interval" => secs(case, field, cfg.heartbeat_interval, want),
        "ws_auth_timeout" => secs(case, field, cfg.ws_auth_timeout, want),
        "reconnect_max_attempts" => match (cfg.reconnect_max_attempts, want) {
            (None, RawValue::Null) => {}
            (Some(n), want) => int(case, field, n.into(), want),
            (None, other) => panic!("{case}: {field}: got None, want {other:?}"),
        },
        "reconnect_backoff_base" => secs(case, field, cfg.reconnect_backoff_base, want),
        "reconnect_backoff_cap" => secs(case, field, cfg.reconnect_backoff_cap, want),
        "keepalive_expiry" => secs(case, field, cfg.keepalive_expiry, want),
        "max_connections" => int(case, field, cfg.max_connections as u64, want),
        "max_keepalive_connections" => int(case, field, cfg.max_keepalive_connections as u64, want),
        "stream_backlog_limit" => int(case, field, cfg.stream_backlog_limit as u64, want),
        "script_master_refresh_time" => {
            text(case, field, Some(&cfg.script_master_refresh_time), want);
        }
        "script_master_recheck_minutes" => {
            int(case, field, cfg.script_master_recheck_minutes.into(), want);
        }
        "instruments_dir" => text(
            case,
            field,
            cfg.instruments_dir
                .as_deref()
                .and_then(std::path::Path::to_str),
            want,
        ),
        other => panic!("{case}: unknown field {other}"),
    }
}

#[test]
fn every_case() {
    let vectors = load_vectors("config_defaults.json");
    assert_eq!(
        vectors.cases.len(),
        64,
        "the vector file changed: every case must be checked"
    );
    for case in &vectors.cases {
        skips::ran("config_defaults.json", &case.name);
        let input = object(&case.input);
        let expected = object(&case.expected);
        let overrides = object(input.get("overrides").unwrap());
        let values: Vec<(&str, ConfigValue)> = overrides
            .iter()
            .map(|(k, v)| (k, to_config_value(&case.name, v)))
            .collect();
        let got = ClientConfig::from_map(&values);
        if let Some(error) = expected.get("error") {
            assert_eq!(string(error), "ConfigurationError", "{}", case.name);
            let err = got.unwrap_err();
            assert!(err.is_configuration(), "{}: {err:?}", case.name);
            assert_eq!(err.contract_name(), "ConfigurationError", "{}", case.name);
            assert_eq!(
                err.to_string(),
                string(expected.get("message").unwrap()),
                "{}",
                case.name
            );
            continue;
        }
        let cfg = got.unwrap_or_else(|e| panic!("{}: {e}", case.name));
        // `fields: null` checks every expected key; otherwise the named ones (the same set).
        let fields: Vec<&str> = match input.get("fields") {
            Some(RawValue::Array(names)) => names.iter().map(string).collect(),
            _ => expected.keys().collect(),
        };
        assert!(!fields.is_empty(), "{}", case.name);
        for field in fields {
            let want = expected
                .get(field)
                .unwrap_or_else(|| panic!("{}: no expected {field}", case.name));
            check_field(&case.name, &cfg, field, want);
        }
    }
    skips::finish("config_defaults.json");
}
