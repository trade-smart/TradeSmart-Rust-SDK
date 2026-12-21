//! `token_file.json`: the shared token file through [`write_token_file`] and [`read_token_file`]. A `write` case
//! writes a login and checks the two timestamp texts in the file; a `read` case writes the file as another SDK may
//! and checks the instants read (or the refusal). The reader's clock is fixed at 2026-11-10T12:00:00+05:30, so the
//! 2099 issue time is in the future and every other case is not.

use super::skips;
use std::path::Path;

use chrono::{DateTime, Utc};

use crate::auth::next_expiry;
use crate::core::json::parse_json;
use crate::env::Platform;
use crate::environments::Environment;
use crate::raw::RawValue;
use crate::secret::Secret;
use crate::testsupport::{load_vectors, object, string};
use crate::token::StoredLogin;
use crate::token::store::{read_token_file, write_token_file};

const TOKEN: &str = "synthetic-token-0001";
const CLIENT: &str = "SYNTH01";

fn reader_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-10T12:00:00+05:30")
        .unwrap()
        .to_utc()
}

/// Writes `text` with mode 0600 (on Unix), as another SDK would.
fn write_raw(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn every_case() {
    let vectors = load_vectors("token_file.json");
    assert!(!vectors.cases.is_empty());
    for case in &vectors.cases {
        skips::ran("token_file.json", &case.name);
        let name = &case.name;
        let input = object(&case.input);
        let expected = object(&case.expected);
        let text = |key: &str| string(input.get(key).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        match text("function") {
            "write" => {
                let issued = DateTime::parse_from_rfc3339(text("issued_at")).unwrap();
                let login = StoredLogin {
                    client_id: CLIENT.to_owned(),
                    access_token: Secret::new(TOKEN),
                    issued_at: issued,
                    expires_at: next_expiry(&issued).unwrap(),
                };
                write_token_file(&path, &login, Platform::host(), Environment::Production).unwrap();
                let file = parse_json(&std::fs::read(&path).unwrap()).unwrap();
                let file = object(&file);
                for key in ["issued_at", "expires_at"] {
                    assert_eq!(
                        string(file.get(key).unwrap()),
                        string(expected.get(key).unwrap()),
                        "{name}: {key}"
                    );
                }
                assert_eq!(string(file.get("client_id").unwrap()), CLIENT, "{name}");
                assert_eq!(string(file.get("access_token").unwrap()), TOKEN, "{name}");
            }
            "read" => {
                let content = serde_json::json!({
                    "client_id": CLIENT,
                    "access_token": TOKEN,
                    "issued_at": text("issued_at"),
                    "expires_at": text("expires_at"),
                });
                write_raw(&path, &content.to_string());
                let got = read_token_file(
                    &path,
                    reader_now(),
                    Platform::host(),
                    Environment::Production,
                );
                if let Some(error) = expected.get("error") {
                    assert!(
                        matches!(error, RawValue::String(s) if s == "invalid"),
                        "{name}"
                    );
                    let err = got.unwrap_err();
                    assert!(err.is_configuration(), "{name}: {err:?}");
                    assert!(
                        err.to_string().contains(path.to_str().unwrap()),
                        "{name}: {err}"
                    );
                    assert!(!format!("{err} {err:?}").contains(TOKEN), "{name}");
                    continue;
                }
                let login = got
                    .unwrap_or_else(|e| panic!("{name}: {e}"))
                    .unwrap_or_else(|| panic!("{name}: no login"));
                for (key, value) in [
                    ("issued_at", login.issued_at),
                    ("expires_at", login.expires_at),
                ] {
                    let want =
                        DateTime::parse_from_rfc3339(string(expected.get(key).unwrap())).unwrap();
                    assert_eq!(value, want, "{name}: {key}");
                }
                assert_eq!(login.client_id, CLIENT, "{name}");
                assert_eq!(login.access_token.expose(), TOKEN, "{name}");
            }
            other => panic!("{name}: unknown function {other}"),
        }
    }
    skips::finish("token_file.json");
}
