//! Tests of the saved-keys file (contract §6.7), shared with the other SDKs' login commands.

#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};

use super::*;
use crate::testsupport::cannot_run;

// Synthetic values only: short enough that no scanner takes them for real keys.
const APP: &str = "synth-app-1";
const SECRET: &str = "synth-sec-1";
const OTHER_APP: &str = "synth-app-2";
const OTHER_SECRET: &str = "synth-sec-2";
const CLIENT: &str = "SYNTH01";

fn host() -> Platform {
    Platform::host()
}

fn app(text: &str) -> SavedKeys {
    SavedKeys {
        app_key: Some(text.to_owned()),
        secret_key: None,
    }
}

fn both(app_key: &str, secret_key: &str) -> SavedKeys {
    SavedKeys {
        app_key: Some(app_key.to_owned()),
        secret_key: Some(Secret::new(secret_key)),
    }
}

fn secret(text: &str) -> SavedKeys {
    SavedKeys {
        app_key: None,
        secret_key: Some(Secret::new(text)),
    }
}

/// Writes `content` with mode 0600 (on Unix), as another SDK would; the folder is created.
fn write_raw(path: &Path, content: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn read(path: &Path) -> String {
    String::from_utf8(std::fs::read(path).unwrap()).unwrap()
}

/// Fails unless `dir` holds exactly `names`.
fn assert_only_files(dir: &Path, names: &[&str]) {
    let mut got: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    got.sort();
    assert_eq!(got, names, "{}", dir.display());
}

/// The keys read for `client_id`, which must exist.
fn keys_of(path: &Path, client_id: &str, platform: Platform) -> SavedKeys {
    read_saved_keys(path, client_id, platform)
        .unwrap()
        .unwrap_or_else(|| panic!("no keys for {client_id}"))
}

fn app_of(keys: &SavedKeys) -> Option<&str> {
    keys.app_key.as_deref()
}

fn secret_of(keys: &SavedKeys) -> Option<&str> {
    keys.secret_key.as_ref().map(Secret::expose)
}

/// An entry as the file holds it after a read (app key first).
fn key_entry(id: &str, app_key: Option<&str>, secret_key: Option<&str>) -> KeyEntry {
    KeyEntry {
        id: id.to_owned(),
        app: app_key.map(str::to_owned),
        secret: secret_key.map(Secret::new),
        secret_first: false,
    }
}

/// Creates a symbolic link `link` to `target`; `false` where the host cannot create one.
fn try_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}

// ---- location and absence ----

#[test]
fn the_file_is_beside_the_token_file() {
    let token = Path::new("some").join("folder").join("token.json");
    assert_eq!(
        key_file_path(&token, Environment::Production),
        Path::new("some").join("folder").join("credentials.json")
    );
    assert_eq!(KEY_FILE_NAME, "credentials.json");
}

#[test]
fn a_missing_file_folder_or_entry_is_none() {
    let dir = tempfile::tempdir().unwrap();
    for path in [
        dir.path().join(KEY_FILE_NAME),
        dir.path().join("no").join("such").join(KEY_FILE_NAME),
    ] {
        assert!(read_saved_keys(&path, CLIENT, host()).unwrap().is_none());
        assert!(saved_client_ids(&path, host()).unwrap().is_empty());
        assert!(!forget_keys(&path, CLIENT, host()).unwrap());
    }
    let path = dir.path().join(KEY_FILE_NAME);
    save_keys(&path, "OTHER9", &app(APP), host()).unwrap();
    assert!(read_saved_keys(&path, CLIENT, host()).unwrap().is_none());
}

// ---- the format ----

#[test]
fn the_file_is_written_as_python_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("made").join(KEY_FILE_NAME);
    let first = SavedKeys {
        app_key: Some(format!(" {APP}\n")),
        secret_key: Some(Secret::new(SECRET)),
    };
    save_keys(&path, &format!(" {CLIENT} "), &first, host()).unwrap();
    save_keys(&path, "OTHER9", &secret("s\u{e9}c\u{1F600}\"\\"), host()).unwrap();
    // json.dumps(..., indent=2): ASCII only, lower-case escapes, no trailing newline. U+1F600 as its UTF-16
    // surrogate pair (built in parts, so the source holds no escape sequence of it).
    let want = [
        "{\n  \"version\": 1,\n  \"clients\": {\n",
        &format!("    \"{CLIENT}\": {{\n      \"app_key\": \"{APP}\",\n      \"secret_key\": \"{SECRET}\"\n    }},\n"),
        "    \"OTHER9\": {\n      \"secret_key\": \"s\\u00e9c\\u",
        "d83d\\u",
        "de00\\\"\\\\\"\n    }\n  }\n}",
    ]
    .concat();
    assert_eq!(read(&path), want);
    let keys = keys_of(&path, &CLIENT.to_lowercase(), host());
    assert_eq!((app_of(&keys), secret_of(&keys)), (Some(APP), Some(SECRET)));
    let other = keys_of(&path, "other9", host());
    assert_eq!(app_of(&other), None);
    assert_eq!(secret_of(&other), Some("s\u{e9}c\u{1F600}\"\\"));
    assert_eq!(saved_client_ids(&path, host()).unwrap(), ["OTHER9", CLIENT]);
}

/// A file as the Python login command writes it on Windows (CRLF line ends), with an entry spelt
/// in upper case and an entry holding only an app key, read and rewritten.
#[test]
fn a_file_of_another_sdk_is_read_and_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    let foreign = format!(
        "{{\n  \"version\": 1,\n  \"clients\": {{\n    \"ABC123\": {{\n      \"app_key\": \"{APP}\",\n      \
         \"secret_key\": \"{SECRET}\"\n    }},\n    \"XYZ9\": {{\n      \"app_key\": \"{OTHER_APP}\"\n    }}\n  }}\n}}\n"
    )
    .replace('\n', "\r\n");
    write_raw(&path, foreign.as_bytes());
    let keys = keys_of(&path, "abc123", Platform::Posix);
    assert_eq!((app_of(&keys), secret_of(&keys)), (Some(APP), Some(SECRET)));
    save_keys(&path, "abc123", &app("synth-app-new"), Platform::Posix).unwrap();
    let want = format!(
        "{{\n  \"version\": 1,\n  \"clients\": {{\n    \"XYZ9\": {{\n      \"app_key\": \"{OTHER_APP}\"\n    }},\n    \
         \"abc123\": {{\n      \"app_key\": \"synth-app-new\",\n      \"secret_key\": \"{SECRET}\"\n    }}\n  }}\n}}"
    );
    assert_eq!(read(&path), want);
    assert_eq!(
        saved_client_ids(&path, Platform::Posix).unwrap(),
        ["XYZ9", "abc123"]
    );
    let only = keys_of(&path, "xyz9", Platform::Posix);
    assert_eq!((app_of(&only), secret_of(&only)), (Some(OTHER_APP), None));
    assert_only_files(dir.path(), &[KEY_FILE_NAME]);
}

#[test]
fn debug_never_shows_a_key() {
    let keys = both(APP, SECRET);
    for text in [
        format!("{keys:?}"),
        format!("{keys:#?}"),
        format!("{:?}", Some(&keys)),
        format!("{:?}", vec![keys.clone()]),
    ] {
        assert!(!text.contains(APP) && !text.contains(SECRET), "{text}");
        assert!(text.contains("***"), "{text}");
    }
    let empty = format!("{:?}", SavedKeys::default());
    assert!(!empty.contains("***"), "{empty}");
}

// ---- saving ----

#[test]
fn a_save_merges_and_keeps_other_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    save_keys(&path, CLIENT, &app(APP), host()).unwrap();
    save_keys(&path, "OTHER9", &both(OTHER_APP, OTHER_SECRET), host()).unwrap();
    // A blank key counts as not given: the saved one is kept.
    let blank_app = SavedKeys {
        app_key: Some("  ".to_owned()),
        secret_key: Some(Secret::new(SECRET)),
    };
    save_keys(&path, CLIENT, &blank_app, host()).unwrap();
    let keys = keys_of(&path, CLIENT, host());
    assert_eq!((app_of(&keys), secret_of(&keys)), (Some(APP), Some(SECRET)));
    let other = keys_of(&path, "OTHER9", host());
    assert_eq!(
        (app_of(&other), secret_of(&other)),
        (Some(OTHER_APP), Some(OTHER_SECRET))
    );
}

#[test]
fn a_key_added_to_an_entry_comes_after_the_saved_one_as_in_python() {
    // Python's dict.update keeps the saved key first and appends the new one.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    save_keys(&path, CLIENT, &secret(SECRET), host()).unwrap();
    save_keys(&path, CLIENT, &app(APP), host()).unwrap();
    let want = format!(
        "{{\n  \"version\": 1,\n  \"clients\": {{\n    \"{CLIENT}\": {{\n      \"secret_key\": \"{SECRET}\",\n      \
         \"app_key\": \"{APP}\"\n    }}\n  }}\n}}"
    );
    assert_eq!(read(&path), want);
    // Read back and written again, an entry lists the app key first (Python builds a read entry in that order).
    save_keys(&path, "OTHER9", &app(OTHER_APP), host()).unwrap();
    assert!(
        read(&path).contains(&format!(
            "\"{CLIENT}\": {{\n      \"app_key\": \"{APP}\",\n      \"secret_key\": \"{SECRET}\"\n    }}"
        )),
        "{}",
        read(&path)
    );
}

#[test]
fn every_entry_spelt_differently_merges_into_the_new_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    write_raw(
        &path,
        br#"{"version": 1, "clients": {"ab1": {"app_key": "a"}, "Z": {"app_key": "c"}, "AB1": {"secret_key": "b"}}}"#,
    );
    save_keys(&path, " Ab1 ", &app("n"), Platform::Posix).unwrap();
    let want = "{\n  \"version\": 1,\n  \"clients\": {\n    \"Z\": {\n      \"app_key\": \"c\"\n    },\n    \"Ab1\": {\n      \
                \"app_key\": \"n\",\n      \"secret_key\": \"b\"\n    }\n  }\n}";
    assert_eq!(read(&path), want);
}

#[test]
fn ids_equal_once_trimmed_keep_the_later_entry_at_the_first_place() {
    // As Python's dict: the later entry wins, at the first one's place.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    write_raw(
        &path,
        br#"{"version": 1, "clients": {"A1": {"app_key": "x"}, "B2": {"app_key": "y"}, " A1 ": {"secret_key": "z"}}}"#,
    );
    let keys = keys_of(&path, "a1", Platform::Posix);
    assert_eq!((app_of(&keys), secret_of(&keys)), (None, Some("z")));
    save_keys(&path, "B2", &app("w"), Platform::Posix).unwrap();
    assert!(read(&path).starts_with(
        "{\n  \"version\": 1,\n  \"clients\": {\n    \"A1\": {\n      \"secret_key\": \"z\"\n"
    ));
}

#[test]
fn nothing_to_save_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    let blank = SavedKeys {
        app_key: Some(" ".to_owned()),
        secret_key: Some(Secret::new("\t")),
    };
    for (client_id, keys) in [
        (CLIENT, SavedKeys::default()),
        (CLIENT, blank),
        (" ", app(APP)),
    ] {
        let err = save_keys(&path, client_id, &keys, host()).unwrap_err();
        let text = err.to_string();
        assert!(text.starts_with(&format!("{}: ", path.display())), "{text}");
        assert!(text.contains("nothing to save"), "{text}");
    }
    assert_only_files(dir.path(), &[]);
}

// ---- refusals ----

#[test]
fn unusable_files_are_refused_and_never_overwritten() {
    let deep = format!(
        r#"{{"version": 1, "clients": {{}}, "x": {}{}}}"#,
        "[".repeat(512),
        "]".repeat(512)
    );
    let entry = |body: &str| format!(r#"{{"version": 1, "clients": {{"SYNTH01": {body}}}}}"#);
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "not JSON",
            br#"{"version": 1, "clients": {"A": {"app_key": "synth-leak-1""#.to_vec(),
            "not valid JSON",
        ),
        ("nesting depth 513", deep.into_bytes(), "not valid JSON"),
        (
            "not an object",
            br#"["synth-leak-1"]"#.to_vec(),
            "not a saved-keys file",
        ),
        (
            "no version",
            br#"{"clients": {"A": {"app_key": "synth-leak-1"}}}"#.to_vec(),
            "not a saved-keys file",
        ),
        (
            "version 2",
            br#"{"version": 2, "clients": {"A": {"app_key": "synth-leak-1"}}}"#.to_vec(),
            "a format this version of the SDK does not know",
        ),
        (
            "version true",
            br#"{"version": true, "clients": {"A": {"app_key": "synth-leak-1"}}}"#.to_vec(),
            "a format this version of the SDK does not know",
        ),
        (
            "version text",
            br#"{"version": "1", "clients": {"A": {"app_key": "synth-leak-1"}}}"#.to_vec(),
            "a format this version of the SDK does not know",
        ),
        (
            "no clients",
            br#"{"version": 1}"#.to_vec(),
            "not in the expected format",
        ),
        (
            "clients not an object",
            br#"{"version": 1, "clients": ["synth-leak-1"]}"#.to_vec(),
            "not in the expected format",
        ),
        (
            "entry not an object",
            entry(r#""synth-leak-1""#).into_bytes(),
            "not in the expected format",
        ),
        (
            "app key a number",
            entry(r#"{"app_key": 12345, "secret_key": "synth-leak-1"}"#).into_bytes(),
            "not in the expected format",
        ),
        (
            "secret key blank",
            entry(r#"{"app_key": "synth-leak-1", "secret_key": "  "}"#).into_bytes(),
            "not in the expected format",
        ),
        (
            "secret key an object",
            entry(r#"{"app_key": "synth-leak-1", "secret_key": {}}"#).into_bytes(),
            "not in the expected format",
        ),
        (
            "empty entry",
            entry("{}").into_bytes(),
            "not in the expected format",
        ),
        (
            "only nulls",
            entry(r#"{"app_key": null, "secret_key": null, "x": "synth-leak-1"}"#).into_bytes(),
            "not in the expected format",
        ),
        (
            "blank client id",
            br#"{"version": 1, "clients": {" ": {"app_key": "synth-leak-1"}}}"#.to_vec(),
            "not in the expected format",
        ),
        (
            "not UTF-8",
            b"{\"version\": 1, \"clients\": {\"A\": {\"app_key\": \"synth-leak-1\xff\"}}}".to_vec(),
            "cannot be read",
        ),
        ("empty", Vec::new(), "is empty or not a regular file"),
        (
            "too large",
            format!(
                r#"{{"version": 1, "x": "synth-leak-1{}"}}"#,
                "a".repeat(70_000)
            )
            .into_bytes(),
            "is too large",
        ),
    ];
    for (name, content, why) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEY_FILE_NAME);
        write_raw(&path, &content);
        let check = |op: &str, err: KeyFileError| {
            let text = err.to_string();
            let all = format!("{err} {err:?} {err:#?}");
            assert!(
                text.starts_with(&format!("{}: ", path.display())),
                "{name}, {op}: {text}"
            );
            assert!(text.contains(why), "{name}, {op}: {text}\nwant {why}");
            assert!(!all.contains("synth-leak"), "{name}, {op}: {all}");
        };
        check(
            "read_saved_keys",
            read_saved_keys(&path, CLIENT, Platform::Posix).unwrap_err(),
        );
        check(
            "saved_client_ids",
            saved_client_ids(&path, Platform::Posix).unwrap_err(),
        );
        check(
            "save_keys",
            save_keys(&path, CLIENT, &app(APP), Platform::Posix).unwrap_err(),
        );
        check(
            "forget_keys",
            forget_keys(&path, CLIENT, Platform::Posix).unwrap_err(),
        );
        assert_eq!(std::fs::read(&path).unwrap(), content, "{name}: changed");
        assert_only_files(dir.path(), &[KEY_FILE_NAME]);
    }
}

#[test]
fn version_one_may_be_spelt_as_any_number_equal_to_one() {
    for version in ["1", "1.0", "1e0", "10E-1", "0.1e1"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEY_FILE_NAME);
        write_raw(
            &path,
            format!(
                r#"{{"version": {version}, "clients": {{"A": {{"app_key": "{APP}", "x": 1}}}}}}"#
            )
            .as_bytes(),
        );
        let keys = keys_of(&path, "a", Platform::Posix);
        assert_eq!(app_of(&keys), Some(APP), "version {version}");
    }
    for version in ["1.5", "-1", "0"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEY_FILE_NAME);
        write_raw(
            &path,
            format!(r#"{{"version": {version}, "clients": {{"A": {{"app_key": "{APP}"}}}}}}"#)
                .as_bytes(),
        );
        let err = read_saved_keys(&path, "a", Platform::Posix).unwrap_err();
        assert!(
            err.to_string().contains("does not know"),
            "{version}: {err}"
        );
    }
}

#[test]
fn a_folder_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    std::fs::create_dir(&path).unwrap();
    let err = read_saved_keys(&path, CLIENT, host()).unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");
    assert!(save_keys(&path, CLIENT, &app(APP), host()).is_err());
    assert!(path.is_dir());
}

#[test]
fn a_link_to_another_environments_keys_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("x-credentials.json");
    save_keys(&other, CLIENT, &both(OTHER_APP, OTHER_SECRET), host()).unwrap();
    let before = std::fs::read(&other).unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    if !try_symlink(Path::new("x-credentials.json"), &path) {
        return cannot_run("the host cannot create symbolic links (Windows without the privilege)");
    }
    let check = |op: &str, at: &Path, err: KeyFileError| {
        let text = err.to_string();
        assert!(
            text.starts_with(&format!("{}: ", at.display()))
                && text.contains("another environment"),
            "{op}: {text}"
        );
        assert!(!text.contains(OTHER_APP), "{op}: {text}");
    };
    check(
        "read_saved_keys",
        &path,
        read_saved_keys(&path, CLIENT, host()).unwrap_err(),
    );
    check(
        "saved_client_ids",
        &path,
        saved_client_ids(&path, host()).unwrap_err(),
    );
    check(
        "save_keys",
        &path,
        save_keys(&path, CLIENT, &app(APP), host()).unwrap_err(),
    );
    check(
        "forget_keys",
        &path,
        forget_keys(&path, CLIENT, host()).unwrap_err(),
    );
    assert_eq!(std::fs::read(&other).unwrap(), before);
    assert!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link was replaced"
    );
    // A name in other letter case at the end of a chain of links is seen through.
    let chain = tempfile::tempdir().unwrap();
    let upper = chain.path().join("UAT-Credentials.JSON");
    write_raw(&upper, &before);
    let middle = chain.path().join("middle.json");
    assert!(try_symlink(&upper, &middle));
    let linked = chain.path().join(KEY_FILE_NAME);
    assert!(try_symlink(&middle, &linked));
    check(
        "read through a chain",
        &linked,
        read_saved_keys(&linked, CLIENT, host()).unwrap_err(),
    );
    // A dangling link to another environment's name is refused too: a save would otherwise replace the link.
    let dangling_dir = tempfile::tempdir().unwrap();
    let dangling = dangling_dir.path().join(KEY_FILE_NAME);
    assert!(try_symlink(
        &dir.path().join("missing").join("uat-credentials.json"),
        &dangling
    ));
    check(
        "save_keys (dangling)",
        &dangling,
        save_keys(&dangling, CLIENT, &app(APP), host()).unwrap_err(),
    );
    // A link to a file of any other name is followed as usual.
    let shared = dir.path().join("shared.json");
    save_keys(&shared, CLIENT, &app(APP), host()).unwrap();
    let plain_dir = tempfile::tempdir().unwrap();
    let plain = plain_dir.path().join(KEY_FILE_NAME);
    assert!(try_symlink(&shared, &plain));
    assert_eq!(app_of(&keys_of(&plain, CLIENT, host())), Some(APP));
    // A link to a `credentials.json` elsewhere is followed too.
    let real_dir = tempfile::tempdir().unwrap();
    let real = real_dir.path().join(KEY_FILE_NAME);
    save_keys(&real, CLIENT, &app(APP), host()).unwrap();
    let same_dir = tempfile::tempdir().unwrap();
    let same = same_dir.path().join(KEY_FILE_NAME);
    assert!(try_symlink(&real, &same));
    assert_eq!(app_of(&keys_of(&same, CLIENT, host())), Some(APP));
    // delete_key_file removes the link itself, never its target.
    assert!(delete_key_file(&path).unwrap());
    assert!(std::fs::symlink_metadata(&path).is_err());
    assert_eq!(std::fs::read(&other).unwrap(), before);
}

/// The link check on its own (the login command runs it before anything else): the same rule as every read and
/// write, nothing read or written.
#[test]
fn the_other_environment_link_check_stands_on_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    assert_eq!(
        other_environment_link(&path, Environment::Production),
        None,
        "no file"
    );
    save_keys(&path, CLIENT, &app(APP), host()).unwrap();
    assert_eq!(
        other_environment_link(&path, Environment::Production),
        None,
        "a plain file"
    );

    let links = tempfile::tempdir().unwrap();
    let other = links.path().join("uat-credentials.json");
    write_raw(&other, b"not even JSON");
    let linked = links.path().join(KEY_FILE_NAME);
    if !try_symlink(&other, &linked) {
        return cannot_run("the host cannot create symbolic links (Windows without the privilege)");
    }
    let err = other_environment_link(&linked, Environment::Production).unwrap();
    assert_eq!(err.path, linked);
    assert_eq!(
        err.why,
        "the file is a link to another environment's saved keys (uat-credentials.json); remove the link (each \
         environment keeps its own keys)"
    );
    assert_eq!(read(&other), "not even JSON");
    // Through a chain, and dangling.
    let middle = links.path().join("middle.json");
    assert!(try_symlink(&other, &middle));
    let chained_dir = tempfile::tempdir().unwrap();
    let chained = chained_dir.path().join(KEY_FILE_NAME);
    assert!(try_symlink(&middle, &chained));
    assert!(other_environment_link(&chained, Environment::Production).is_some());
    let dangling_dir = tempfile::tempdir().unwrap();
    let dangling = dangling_dir.path().join(KEY_FILE_NAME);
    assert!(try_symlink(
        &links.path().join("gone-credentials.json"),
        &dangling
    ));
    assert!(other_environment_link(&dangling, Environment::Production).is_some());
    // A link to any other name, or to a `credentials.json` elsewhere, is followed.
    let plain_dir = tempfile::tempdir().unwrap();
    let plain = plain_dir.path().join(KEY_FILE_NAME);
    assert!(try_symlink(&middle.with_file_name("shared.json"), &plain));
    assert_eq!(
        other_environment_link(&plain, Environment::Production),
        None
    );
    let same_dir = tempfile::tempdir().unwrap();
    let same = same_dir.path().join(KEY_FILE_NAME);
    assert!(try_symlink(&path, &same));
    assert_eq!(other_environment_link(&same, Environment::Production), None);
}

// ---- forget and delete ----

#[test]
fn forget_removes_one_client_and_the_file_with_the_last() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    for id in [CLIENT, "OTHER9"] {
        save_keys(&path, id, &app(APP), host()).unwrap();
    }
    assert!(!forget_keys(&path, "nobody", host()).unwrap());
    assert!(forget_keys(&path, &CLIENT.to_lowercase(), host()).unwrap());
    assert_eq!(saved_client_ids(&path, host()).unwrap(), ["OTHER9"]);
    assert!(forget_keys(&path, " other9 ", host()).unwrap());
    assert_only_files(dir.path(), &[]);
}

#[test]
fn forget_removes_every_case_variant() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    write_raw(
        &path,
        br#"{"version": 1, "clients": {"ab1": {"app_key": "a"}, "AB1": {"secret_key": "b"}, "Z": {"app_key": "c"}}}"#,
    );
    assert!(forget_keys(&path, "Ab1", Platform::Posix).unwrap());
    assert_eq!(saved_client_ids(&path, Platform::Posix).unwrap(), ["Z"]);
}

#[test]
fn delete_removes_the_whole_file_whatever_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    assert!(!delete_key_file(&path).unwrap());
    write_raw(&path, b"not even JSON");
    assert!(delete_key_file(&path).unwrap());
    assert_only_files(dir.path(), &[]);
    std::fs::create_dir(&path).unwrap();
    let err = delete_key_file(&path).unwrap_err();
    assert!(
        err.to_string()
            .starts_with(&format!("{}: ", path.display())),
        "{err}"
    );
    assert!(err.to_string().contains("a folder"), "{err}");
    assert_only_files(dir.path(), &[KEY_FILE_NAME]);
}

// ---- Posix rules ----

#[cfg(unix)]
#[test]
fn the_file_and_folder_are_owner_only_and_an_open_file_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("made").join(KEY_FILE_NAME);
    save_keys(&path, CLIENT, &app(APP), Platform::Posix).unwrap();
    for (p, want) in [(path.as_path(), 0o600), (path.parent().unwrap(), 0o700)] {
        let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, want, "{}: mode {mode:o}", p.display());
    }
    // Group or other bits refuse the file under Posix rules (never overwritten), not under Windows rules.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = std::fs::read(&path).unwrap();
    let err = read_saved_keys(&path, CLIENT, Platform::Posix).unwrap_err();
    assert!(err.to_string().contains("unsafe permissions"), "{err}");
    assert!(
        err.to_string()
            .starts_with(&format!("{}: ", path.display())),
        "{err}"
    );
    let err = save_keys(&path, CLIENT, &secret(SECRET), Platform::Posix).unwrap_err();
    assert!(err.to_string().contains("unsafe permissions"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(
        read_saved_keys(&path, CLIENT, Platform::Windows)
            .unwrap()
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn a_file_of_another_user_is_refused() {
    use std::os::unix::fs::chown;
    if crate::os::unix::effective_uid() != 0 {
        return cannot_run("only root can give a file away (the Docker gate runs as root)");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    save_keys(&path, CLIENT, &app(APP), Platform::Posix).unwrap();
    chown(&path, Some(4242), None).unwrap();
    let err = read_saved_keys(&path, CLIENT, Platform::Posix).unwrap_err();
    assert!(err.to_string().contains("owned by another user"), "{err}");
    let before = std::fs::read(&path).unwrap();
    assert!(save_keys(&path, CLIENT, &secret(SECRET), Platform::Posix).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn a_write_uses_the_host_rules_whatever_the_platform_named() {
    // A save under Windows rules on a Unix host still writes 0600 / 0700 (and on Windows the owner-only list).
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("made").join(KEY_FILE_NAME);
    save_keys(&path, CLIENT, &app(APP), Platform::Windows).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (p, want) in [(path.as_path(), 0o600), (path.parent().unwrap(), 0o700)] {
            let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, want, "{}: mode {mode:o}", p.display());
        }
    }
    assert!(read_saved_keys(&path, CLIENT, host()).unwrap().is_some());
}

// ---- atomic write ----

#[test]
fn a_failure_after_the_temp_file_leaves_no_partial_or_temp_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(KEY_FILE_NAME);
    let seen = RefCell::new(PathBuf::new());
    let hook = |temp: &Path| -> io::Result<()> {
        *seen.borrow_mut() = temp.to_path_buf();
        assert!(std::fs::metadata(temp).unwrap().is_file());
        Err(io::Error::other("injected failure"))
    };
    let entries = [key_entry(CLIENT, Some(APP), None)];
    let err = write_key_file(&path, &entries, Some(&hook)).unwrap_err();
    assert!(err.to_string().contains("injected failure"), "{err}");
    assert!(
        err.to_string()
            .starts_with(&format!("{}: ", path.display())),
        "{err}"
    );
    let temp = seen.into_inner();
    let name = temp.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with(".credentials.json.") && name.ends_with(".tmp"),
        "{name}"
    );
    assert_only_files(dir.path(), &[]);
    // An existing file is left as it was.
    save_keys(&path, CLIENT, &app(APP), host()).unwrap();
    let before = std::fs::read(&path).unwrap();
    let fail = |_: &Path| -> io::Result<()> { Err(io::Error::other("injected")) };
    let entries = [key_entry("OTHER9", Some(OTHER_APP), None)];
    assert!(write_key_file(&path, &entries, Some(&fail)).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_only_files(dir.path(), &[KEY_FILE_NAME]);
}

#[test]
fn the_encoder_never_grows_its_buffer_with_a_key_inside() {
    for (id, app_key, secret_key) in [
        (
            "\u{1}".repeat(50),
            "\u{1}".repeat(300),
            "\u{1F600}".repeat(100),
        ),
        (
            "\u{e9}".repeat(20),
            "\"\\".repeat(200),
            "\u{e9}".repeat(200),
        ),
        (CLIENT.to_owned(), APP.to_owned(), SECRET.to_owned()),
    ] {
        let entries = [
            key_entry(&id, Some(&app_key), Some(&secret_key)),
            key_entry("B", None, Some(&secret_key)),
        ];
        let data = encode_key_file(&entries);
        assert!(
            data.len() <= key_file_capacity(&entries),
            "{} bytes in a buffer of {}",
            data.len(),
            key_file_capacity(&entries)
        );
    }
}
