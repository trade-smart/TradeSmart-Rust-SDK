//! The environment the harness selected, planned as the harness plans its own client, before any client is built:
//! `TRADESMART_ENV` unset or `production` keeps the `TRADESMART_BASE_URL` override; any other name needs
//! `TRADESMART_ENV_BASE_URL`, `TRADESMART_ENV_WS_URL` and `TRADESMART_ENV_AUTHORIZE_URL`
//! (`TRADESMART_ENV_SCRIPT_MASTER_URL` optional), never falls back to production, and keeps its login in
//! `<token folder>/<env>-token.json`. Also the order rate the harness may set (`TRADESMART_LIVE_DRIVER_ORDER_RATE`).

use std::path::{Path, PathBuf};

use tradesmart::ClientConfig;

/// The lowest per-minute order rate the harness may set.
pub const MIN_ORDER_RATE: u32 = 10;
/// The highest per-minute order rate the harness may set.
pub const MAX_ORDER_RATE: u32 = 600;
/// The variable of the order rate.
pub const ORDER_RATE_VARIABLE: &str = "TRADESMART_LIVE_DRIVER_ORDER_RATE";
/// The variable of the token file.
pub const TOKEN_FILE_VARIABLE: &str = "TRADESMART_TOKEN_FILE";
/// The name of the default environment.
pub const PRODUCTION: &str = "production";
/// The variable of the harness's per-run nonce (echoed in the handshake).
pub const NONCE_VARIABLE: &str = "TRADESMART_LIVE_DRIVER_RUN";
/// The variable of the account the harness expects (the offline program reports it as its own).
pub const ACCOUNT_VARIABLE: &str = "TRADESMART_LIVE_ORDER_ACCOUNT";

/// The harness's per-minute order limit: a plain integer from 10 to 600 (ASCII digits, no sign, no leading zero, no
/// decimals, nothing around it), or `None`.
pub fn order_rate(text: &str) -> Option<u32> {
    let mut bytes = text.bytes();
    let first_ok = matches!(bytes.next(), Some(b'1'..=b'9'));
    if !first_ok || !bytes.all(|b| b.is_ascii_digit()) {
        return None;
    }
    let rate: u32 = text.parse().ok()?;
    (MIN_ORDER_RATE..=MAX_ORDER_RATE)
        .contains(&rate)
        .then_some(rate)
}

/// The environment the harness selected.
#[derive(Debug, Clone)]
pub struct Plan {
    /// `production` or the lower-case `TRADESMART_ENV` name.
    pub name: String,
    /// The client configuration for it: its URLs, the order rate; the SDK's default timeouts.
    pub config: ClientConfig,
    /// The environment's own token file, which the client must be built with (as `TRADESMART_TOKEN_FILE`); `None`
    /// for production (the SDK's own resolution).
    pub token_file: Option<PathBuf>,
}

/// The token file locations, by the SDK's own rules.
pub struct TokenPaths<'a> {
    /// The per-user default token file (`TRADESMART_TOKEN_FILE` ignored): the production login.
    pub standard: PathBuf,
    /// The absolute path of a `TRADESMART_TOKEN_FILE` value.
    pub resolve: &'a dyn Fn(&str) -> Result<PathBuf, String>,
    /// Whether the first token file holds the same access token as the second (the production file), both read with
    /// the SDK's own reader; `Ok(false)` when either file does not exist, `Err` when one cannot be read.
    pub same_login: &'a dyn Fn(&Path, &Path) -> Result<bool, String>,
}

/// Plans the environment from `lookup` (the process environment); nothing is built here.
///
/// # Errors
///
/// Why the driver must not start: an invalid environment name or order rate, a missing URL, and, outside production,
/// a token file (`TRADESMART_TOKEN_FILE` or the environment's default) that is the production token file (by a
/// symbolic or, on Unix, a hard link), is named `token.json` (any case) or holds the production login's token (a copy,
/// or a hard link on Windows; a comparison that cannot be made refuses too), or a `TRADESMART_ACCESS_TOKEN` (it would
/// bypass the environment's login).
pub fn plan_environment(
    lookup: &dyn Fn(&str) -> Option<String>,
    paths: &TokenPaths<'_>,
) -> Result<Plan, String> {
    let value = |name: &str| {
        lookup(name)
            .map(|v| v.trim().to_owned())
            .unwrap_or_default()
    };
    let mut name = value("TRADESMART_ENV").to_ascii_lowercase();
    if name.is_empty() {
        PRODUCTION.clone_into(&mut name);
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!(
            "TRADESMART_ENV={name:?} is not a valid environment name (use lower-case letters, digits and hyphens only)"
        ));
    }
    let mut config = ClientConfig::default();
    if let Some(text) = lookup(ORDER_RATE_VARIABLE) {
        config.order_rate_limit_per_minute = order_rate(&text).ok_or_else(|| {
            format!("{ORDER_RATE_VARIABLE} must be a plain integer from 10 to 600")
        })?;
    }
    if name == PRODUCTION {
        let base = value("TRADESMART_BASE_URL");
        if !base.is_empty() {
            config.base_url = base;
        }
        return Ok(Plan {
            name,
            config,
            token_file: None,
        });
    }
    let missing: Vec<&str> = [
        "TRADESMART_ENV_BASE_URL",
        "TRADESMART_ENV_WS_URL",
        "TRADESMART_ENV_AUTHORIZE_URL",
    ]
    .into_iter()
    .filter(|v| value(v).is_empty())
    .collect();
    if !missing.is_empty() {
        return Err(format!(
            "TRADESMART_ENV={name} needs: {}",
            missing.join(", ")
        ));
    }
    let folder = paths.standard.parent().unwrap_or(Path::new("."));
    let mut token_file = folder.join(format!("{name}-token.json"));
    let given = value(TOKEN_FILE_VARIABLE);
    let source = if given.is_empty() {
        "the default token file"
    } else {
        token_file = (paths.resolve)(&given)?;
        "TRADESMART_TOKEN_FILE"
    };
    // Both checks hold for the default file too: a link from <env>-token.json to the production login would send the
    // production token to this environment's host.
    if same_file(&token_file, &paths.standard) {
        return Err(format!(
            "TRADESMART_ENV={name}: {source} is the production token file (or a link to it); remove it or point it \
             elsewhere (each environment keeps its own login)"
        ));
    }
    let named = token_file
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("token.json"));
    if named {
        return Err(format!(
            "TRADESMART_ENV={name}: {source} is named token.json (the production login's name); unset it"
        ));
    }
    // A copy of the production login (or a hard link where the file's identity cannot be read) has a path and an
    // identity of its own: its token gives it away.
    match (paths.same_login)(&token_file, &paths.standard) {
        Ok(false) => {}
        Ok(true) => {
            return Err(format!(
                "TRADESMART_ENV={name}: {source} holds the production login's token (a copy or a hard link of the \
                 production token file); log in to {name} so that it has a login of its own"
            ));
        }
        Err(why) => {
            return Err(format!(
                "TRADESMART_ENV={name}: cannot compare {source} with the production login ({why}); fix or remove \
                 the file named"
            ));
        }
    }
    if !value("TRADESMART_ACCESS_TOKEN").is_empty() {
        let file = token_file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err(format!(
            "TRADESMART_ENV={name}: TRADESMART_ACCESS_TOKEN is set in the shell; it would bypass {file} and could \
             send another environment's token; unset it"
        ));
    }
    config.base_url = value("TRADESMART_ENV_BASE_URL");
    config.ws_url = value("TRADESMART_ENV_WS_URL");
    config.authorize_url = value("TRADESMART_ENV_AUTHORIZE_URL");
    let master = value("TRADESMART_ENV_SCRIPT_MASTER_URL");
    if !master.is_empty() {
        config.script_master_base_url = master;
    }
    Ok(Plan {
        name,
        config,
        token_file: Some(token_file),
    })
}

/// Whether two paths name the same file: the same file identity on Unix (device and inode, so a hard link is the
/// same file), else the same path with links followed (for the part that exists), letter case ignored on Windows.
/// (On Windows a hard link is caught by the token comparison of [`plan_environment`] instead.)
pub fn same_file(a: &Path, b: &Path) -> bool {
    if same_identity(a, b) {
        return true;
    }
    let (x, y) = (real_path(a), real_path(b));
    if cfg!(windows) {
        x.to_string_lossy().to_lowercase() == y.to_string_lossy().to_lowercase()
    } else {
        x == y
    }
}

/// Whether both paths exist and are the same file by identity (device and inode; links followed).
#[cfg(unix)]
fn same_identity(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// The file identity (volume serial and file index) needs an unstable API or a system call on Windows: never known.
#[cfg(not(unix))]
fn same_identity(_a: &Path, _b: &Path) -> bool {
    false
}

/// `path` with the links of its existing part resolved.
fn real_path(path: &Path) -> PathBuf {
    if let Ok(resolved) = path.canonicalize() {
        return resolved;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => match parent.canonicalize() {
            Ok(dir) => dir.join(name),
            Err(_) => path.to_path_buf(),
        },
        _ => path.to_path_buf(),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn plan(pairs: &[(&str, &str)], standard: &Path) -> Result<Plan, String> {
        plan_comparing(pairs, standard, &|_, _| Ok(false))
    }

    /// [`plan`] with `same_login` as the token comparison.
    fn plan_comparing(
        pairs: &[(&str, &str)],
        standard: &Path,
        same_login: &dyn Fn(&Path, &Path) -> Result<bool, String>,
    ) -> Result<Plan, String> {
        let map = env(pairs);
        let lookup = move |name: &str| map.get(name).cloned();
        let resolve = |value: &str| Ok(PathBuf::from(value));
        plan_environment(
            &lookup,
            &TokenPaths {
                standard: standard.to_path_buf(),
                resolve: &resolve,
                same_login,
            },
        )
    }

    /// A hard link to the production login (no symbolic link to follow, so a path comparison cannot see it) is
    /// refused by the file's identity, as `TRADESMART_TOKEN_FILE` and as the environment's default file.
    #[cfg(unix)]
    #[test]
    fn a_hard_link_to_the_production_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        std::fs::create_dir_all(standard.parent().unwrap()).unwrap();
        std::fs::write(&standard, "{}").unwrap();
        let elsewhere = dir.path().join("uat-token.json");
        std::fs::hard_link(&standard, &elsewhere).unwrap();
        let mut pairs = UAT.to_vec();
        let given = elsewhere.to_string_lossy().into_owned();
        pairs.push((TOKEN_FILE_VARIABLE, &given));
        let error = plan(&pairs, &standard).unwrap_err();
        assert!(error.contains("production token file"), "{error}");
        let default = standard.with_file_name("uat-token.json");
        std::fs::hard_link(&standard, &default).unwrap();
        let error = plan(&UAT, &standard).unwrap_err();
        assert!(error.contains("production token file"), "{error}");
        assert!(same_file(&default, &standard));
        assert!(same_file(&elsewhere, &default));
    }

    /// A file of its own that holds the production login's token (a copy) is refused: the comparison is asked about
    /// the environment's file and the production file, in that order.
    #[test]
    fn a_file_holding_the_production_token_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        let asked = std::cell::RefCell::new(Vec::new());
        let same = |a: &Path, b: &Path| {
            asked.borrow_mut().push((a.to_path_buf(), b.to_path_buf()));
            Ok(true)
        };
        let error = plan_comparing(&UAT, &standard, &same).unwrap_err();
        assert!(
            error.contains("holds the production login's token"),
            "{error}"
        );
        assert!(error.contains("the default token file"), "{error}");
        assert_eq!(
            asked.into_inner(),
            [(standard.with_file_name("uat-token.json"), standard.clone())]
        );
        // Production compares nothing: it uses the production login by design.
        let never =
            |_: &Path, _: &Path| -> Result<bool, String> { panic!("compared in production") };
        assert!(plan_comparing(&[], &standard, &never).is_ok());
    }

    /// Writes a login holding `token` to `path` as another SDK would (mode 0600 on Unix).
    #[cfg(tradesmart_livedriver)]
    fn write_login(path: &Path, token: &str) {
        let now = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
        let ist = chrono::FixedOffset::east_opt(19_800).unwrap();
        let issued = now.with_timezone(&ist).format("%Y-%m-%dT%H:%M:%S%:z");
        let text = format!(
            r#"{{"client_id": "SYNTH01", "access_token": "{token}", "issued_at": "{issued}", "expires_at": "{issued}"}}"#
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    /// With the SDK's own reader (the build with the tap): a copy of the production login is refused, as
    /// `TRADESMART_TOKEN_FILE` and as the default file; a login of its own passes.
    #[cfg(tradesmart_livedriver)]
    #[test]
    fn a_copy_of_the_production_login_is_refused_by_the_sdks_reader() {
        let same = |a: &Path, b: &Path| {
            tradesmart::livedriver_tap::same_saved_token(a, b).map_err(|e| e.to_string())
        };
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        write_login(&standard, "synthetic-production-token");
        let default = standard.with_file_name("uat-token.json");
        write_login(&default, "synthetic-production-token");
        let error = plan_comparing(&UAT, &standard, &same).unwrap_err();
        assert!(
            error.contains("holds the production login's token"),
            "{error}"
        );
        assert!(!error.contains("synthetic-production-token"), "{error}");
        let elsewhere = dir.path().join("other/uat.json");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::copy(&standard, &elsewhere).unwrap();
        let mut pairs = UAT.to_vec();
        let given = elsewhere.to_string_lossy().into_owned();
        pairs.push((TOKEN_FILE_VARIABLE, &given));
        let error = plan_comparing(&pairs, &standard, &same).unwrap_err();
        assert!(
            error.contains("TRADESMART_TOKEN_FILE holds the production login's token"),
            "{error}"
        );
        write_login(&default, "synthetic-uat-token");
        assert_eq!(
            plan_comparing(&UAT, &standard, &same).unwrap().token_file,
            Some(default)
        );
    }

    /// A comparison that cannot be made (a production file the SDK refuses to read) refuses to start: fails closed.
    #[test]
    fn a_comparison_that_cannot_be_made_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        let fails =
            |_: &Path, _: &Path| Err("the saved login at X has unsafe permissions".to_owned());
        let error = plan_comparing(&UAT, &standard, &fails).unwrap_err();
        assert!(error.contains("cannot compare"), "{error}");
        assert!(error.contains("unsafe permissions"), "{error}");
    }

    const UAT: [(&str, &str); 4] = [
        ("TRADESMART_ENV", "UAT"),
        ("TRADESMART_ENV_BASE_URL", "https://uat.invalid/rest"),
        ("TRADESMART_ENV_WS_URL", "wss://uat.invalid/ws"),
        (
            "TRADESMART_ENV_AUTHORIZE_URL",
            "https://uat.invalid/authorize",
        ),
    ];

    #[test]
    fn the_order_rate_is_a_plain_integer_from_10_to_600() {
        for good in ["10", "60", "600", "540"] {
            assert!(order_rate(good).is_some(), "{good}");
        }
        for bad in [
            "", "9", "601", "060", "+60", "-60", "60.0", " 60", "60 ", "1e2", "６０", "0",
        ] {
            assert_eq!(order_rate(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn production_keeps_the_sdk_resolution_and_the_base_url_override() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        let planned = plan(
            &[("TRADESMART_BASE_URL", "https://x.invalid/rest")],
            &standard,
        )
        .unwrap();
        assert_eq!(planned.name, PRODUCTION);
        assert_eq!(planned.config.base_url, "https://x.invalid/rest");
        assert!(planned.token_file.is_none());
        assert_eq!(planned.config.order_rate_limit_per_minute, 600);
    }

    #[test]
    fn another_environment_uses_its_own_urls_and_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        let planned = plan(&UAT, &standard).unwrap();
        assert_eq!(planned.name, "uat");
        assert_eq!(planned.config.base_url, "https://uat.invalid/rest");
        assert_eq!(planned.config.ws_url, "wss://uat.invalid/ws");
        assert_eq!(
            planned.config.authorize_url,
            "https://uat.invalid/authorize"
        );
        assert_eq!(
            planned.token_file,
            Some(dir.path().join("tradesmart/uat-token.json"))
        );
    }

    #[test]
    fn another_environment_never_falls_back_to_production() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        let error = plan(&[("TRADESMART_ENV", "uat")], &standard).unwrap_err();
        assert!(error.contains("TRADESMART_ENV_BASE_URL"), "{error}");
        let with = |extra: (&str, &str)| {
            let mut pairs = UAT.to_vec();
            pairs.push(extra);
            plan(&pairs, &standard)
        };
        let token = standard.to_string_lossy().into_owned();
        assert!(
            with((TOKEN_FILE_VARIABLE, &token))
                .unwrap_err()
                .contains("production token file")
        );
        let named = dir
            .path()
            .join("other/Token.JSON")
            .to_string_lossy()
            .into_owned();
        assert!(
            with((TOKEN_FILE_VARIABLE, &named))
                .unwrap_err()
                .contains("named token.json")
        );
        assert!(
            with(("TRADESMART_ACCESS_TOKEN", "x"))
                .unwrap_err()
                .contains("TRADESMART_ACCESS_TOKEN")
        );
        let own = dir
            .path()
            .join("uat-token.json")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            with((TOKEN_FILE_VARIABLE, &own)).unwrap().token_file,
            Some(PathBuf::from(own))
        );
    }

    #[test]
    fn a_bad_name_or_rate_is_refused_and_a_good_rate_is_set() {
        let standard = PathBuf::from("/x/tradesmart/token.json");
        assert!(plan(&[("TRADESMART_ENV", "u a t")], &standard).is_err());
        assert!(plan(&[(ORDER_RATE_VARIABLE, "601")], &standard).is_err());
        let planned = plan(&[(ORDER_RATE_VARIABLE, "120")], &standard).unwrap();
        assert_eq!(planned.config.order_rate_limit_per_minute, 120);
        assert_eq!(
            planned.config.order_rate_limit_per_second,
            ClientConfig::default().order_rate_limit_per_second
        );
    }

    /// The token file the client is built with: production leaves it to the SDK (its default `token.json`, or the
    /// `TRADESMART_TOKEN_FILE` it honours); every other environment gets its own file beside it, never the production
    /// one.
    #[test]
    fn production_keeps_the_sdks_own_token_file_and_others_never_get_it() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        let elsewhere = dir.path().join("x.json").to_string_lossy().into_owned();
        for pairs in [vec![], vec![(TOKEN_FILE_VARIABLE, elsewhere.as_str())]] {
            assert_eq!(plan(&pairs, &standard).unwrap().token_file, None);
        }
        for name in ["uat", "dev-1", "x9"] {
            let mut pairs = UAT.to_vec();
            pairs[0] = ("TRADESMART_ENV", name);
            let file = plan(&pairs, &standard).unwrap().token_file.unwrap();
            assert_eq!(file, standard.with_file_name(format!("{name}-token.json")));
            assert!(!same_file(&file, &standard));
        }
    }

    /// A token file that resolves to the production login, by a link, is refused (fails closed).
    #[cfg(unix)]
    #[test]
    fn a_link_to_the_production_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        std::fs::create_dir_all(standard.parent().unwrap()).unwrap();
        std::fs::write(&standard, "{}").unwrap();
        let link = dir.path().join("uat-token.json");
        std::os::unix::fs::symlink(&standard, &link).unwrap();
        let mut pairs = UAT.to_vec();
        let link = link.to_string_lossy().into_owned();
        pairs.push((TOKEN_FILE_VARIABLE, &link));
        assert!(
            plan(&pairs, &standard)
                .unwrap_err()
                .contains("production token file")
        );
    }

    /// The environment's default token file (no `TRADESMART_TOKEN_FILE`) that is a link to the production login is
    /// refused too: a UAT run would otherwise send the production token to the UAT host. Refused in the plan, so the
    /// driver builds no client.
    #[cfg(unix)]
    #[test]
    fn a_default_token_file_that_links_to_production_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        std::fs::create_dir_all(standard.parent().unwrap()).unwrap();
        std::fs::write(&standard, "{}").unwrap();
        let default = standard.with_file_name("uat-token.json");
        std::os::unix::fs::symlink(&standard, &default).unwrap();
        let error = plan(&UAT, &standard).unwrap_err();
        assert!(error.contains("production token file"), "{error}");
        // A relative link to it is the same file.
        std::fs::remove_file(&default).unwrap();
        std::os::unix::fs::symlink("token.json", &default).unwrap();
        assert!(
            plan(&UAT, &standard)
                .unwrap_err()
                .contains("production token file")
        );
    }

    /// The environment's default token file that is a file of its own passes.
    #[test]
    fn a_default_token_file_of_its_own_passes() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        std::fs::create_dir_all(standard.parent().unwrap()).unwrap();
        std::fs::write(&standard, "{}").unwrap();
        let default = standard.with_file_name("uat-token.json");
        std::fs::write(&default, "{}").unwrap();
        assert_eq!(plan(&UAT, &standard).unwrap().token_file, Some(default));
    }

    /// A token file the SDK cannot resolve is refused (nothing is built).
    #[test]
    fn an_unresolvable_token_file_is_refused() {
        let map = env(&[
            ("TRADESMART_ENV", "uat"),
            ("TRADESMART_ENV_BASE_URL", "https://uat.invalid/rest"),
            ("TRADESMART_ENV_WS_URL", "wss://uat.invalid/ws"),
            (
                "TRADESMART_ENV_AUTHORIZE_URL",
                "https://uat.invalid/authorize",
            ),
            (TOKEN_FILE_VARIABLE, "bad"),
        ]);
        let lookup = move |name: &str| map.get(name).cloned();
        let resolve = |_: &str| Err("not a usable path".to_owned());
        let error = plan_environment(
            &lookup,
            &TokenPaths {
                standard: PathBuf::from("/x/tradesmart/token.json"),
                resolve: &resolve,
                same_login: &|_, _| Ok(false),
            },
        )
        .unwrap_err();
        assert!(error.contains("not a usable path"), "{error}");
    }
}
