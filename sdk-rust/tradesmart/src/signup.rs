//! The account sign-up link that the documentation and the login command carry: one constant, so the crate page, the
//! getting-started page, the crate's `homepage` and the login command's first-login line cannot drift apart. The SDK
//! itself never opens, sends or logs it (the login command prints it once, on a first login); the tests here read the
//! documents and the sources to prove it.

/// The sign-up page and the campaign this SDK reports itself as (the documentation's own link, never the SDK's).
const BASE: &str = "https://signup.tradesmartonline.in/?utm_source=RustSDK&utm_medium=Organic&utm_campaign=SDK_Open_Demat";

/// The closing parameters of every link.
const TAIL: &str = "&channel=Organic&platform=web";

/// The sign-up link for the place that carries it: `registry` (the crate page), `getting_started` (the first guide
/// page), `registry_sidebar` (the crate's `homepage`) or `cli` (the login command, on a first login).
#[cfg(any(test, feature = "cli"))]
pub(crate) fn signup_url(content: &str) -> String {
    format!("{BASE}&utm_content={content}{TAIL}")
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::signup_url;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn crate_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[test]
    fn the_link_names_the_rust_sdk_as_its_source() {
        let url = signup_url("registry");
        assert!(
            url.starts_with("https://signup.tradesmartonline.in/?"),
            "{url}"
        );
        assert!(url.contains("utm_source=RustSDK"), "{url}");
        assert!(url.contains("utm_content=registry&"), "{url}");
        assert!(url.ends_with("&channel=Organic&platform=web"), "{url}");
    }

    #[test]
    fn each_place_carries_its_own_content_tag() {
        assert_ne!(signup_url("registry"), signup_url("getting_started"));
        assert!(signup_url("registry_sidebar").contains("utm_content=registry_sidebar&"));
    }

    #[test]
    fn the_crate_page_carries_the_registry_link() {
        let readme = read(&crate_dir().join("README.md"));
        assert!(
            readme.contains(&signup_url("registry")),
            "README.md lacks the registry link"
        );
    }

    #[test]
    fn the_getting_started_page_carries_its_link() {
        let page = read(&crate_dir().join("../docs/guide/getting-started.md"));
        assert!(
            page.contains(&signup_url("getting_started")),
            "getting-started.md lacks its link"
        );
    }

    #[test]
    fn the_crates_homepage_is_the_sidebar_link() {
        let manifest: toml::Table = read(&crate_dir().join("Cargo.toml")).parse().unwrap();
        let homepage = manifest["package"]["homepage"].as_str().unwrap();
        assert_eq!(homepage, signup_url("registry_sidebar"));
    }

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn no_source_file_but_this_one_names_the_link_so_no_error_or_log_can_carry_it() {
        let mut files = Vec::new();
        rust_files(&crate_dir().join("src"), &mut files);
        let marker = ["signup.", "tradesmart", "online"].concat();
        let tag = ["utm_", "source"].concat();
        let offenders: Vec<_> = files
            .into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n != "signup.rs"))
            .filter(|p| {
                let text = read(p);
                text.contains(&marker) || text.contains(&tag)
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "sources naming the sign-up link: {offenders:?}"
        );
    }
}
