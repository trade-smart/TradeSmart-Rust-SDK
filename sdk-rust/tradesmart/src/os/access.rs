//! The check of a new private file's access list as read back from the file (Windows), kept free of system calls so
//! that it runs, and is tested, on every platform: a drive without access lists (FAT32, exFAT: a USB stick, an SD
//! card) ignores the owner-only list given at creation without an error, so the save reads the list back and refuses
//! a file that is not owner-only.
#![cfg_attr(
    not(all(windows, any(test, feature = "cli"))),
    allow(
        dead_code,
        reason = "used by the Windows save of the login command (feature `cli`); tested everywhere"
    )
)]

use std::io;
use std::path::Path;

/// `ACCESS_ALLOWED_ACE_TYPE`.
pub(crate) const ACCESS_ALLOWED: u8 = 0;

/// One entry of an access list: its type ([`ACCESS_ALLOWED`] for an allow entry), its flags, the rights it grants and
/// the SID it names as text (empty for an entry that is not an allow entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccessEntry {
    pub(crate) kind: u8,
    pub(crate) flags: u8,
    pub(crate) mask: u32,
    pub(crate) sid: String,
}

/// An access list as read from a file: whether it is protected (inherits nothing) and its entries; `None` for a file
/// with no list at all (which grants everyone full access).
pub(crate) type AccessList = Option<(bool, Vec<AccessEntry>)>;

/// Accepts the access list read back from the new private file `file` only when it is the owner-only list the save
/// asked for: protected, allow entries only, each naming one of `expected` (this process's user and, when it differs,
/// the default owner of new files), and every one of them present. A list that could not be read, no list, an
/// unprotected list or any other entry is refused with an error naming the file's folder (never its content).
pub(crate) fn require_owner_only(
    list: io::Result<AccessList>,
    expected: &[String],
    file: &Path,
) -> io::Result<()> {
    let owner_only = match list {
        Ok(Some((true, entries))) => {
            !entries.is_empty()
                && entries
                    .iter()
                    .all(|e| e.kind == ACCESS_ALLOWED && expected.contains(&e.sid))
                && expected
                    .iter()
                    .all(|sid| entries.iter().any(|e| &e.sid == sid))
        }
        _ => false,
    };
    if owner_only {
        return Ok(());
    }
    let folder = match file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    Err(io::Error::other(format!(
        "{}: this folder's drive cannot restrict access to the file to you; choose another location",
        folder.display()
    )))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    const USER: &str = "S-1-5-21-1-2-3-1001";
    const ADMINS: &str = "S-1-5-32-544";
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;

    fn allow(sid: &str) -> AccessEntry {
        AccessEntry {
            kind: ACCESS_ALLOWED,
            flags: 0,
            mask: FILE_ALL_ACCESS,
            sid: sid.to_owned(),
        }
    }

    fn expected(sids: &[&str]) -> Vec<String> {
        sids.iter().map(|s| (*s).to_owned()).collect()
    }

    fn file() -> std::path::PathBuf {
        Path::new("E:\\ts").join(".token.json.0123456789abcdef.tmp")
    }

    #[test]
    fn the_owner_only_list_is_accepted() {
        let one = Ok(Some((true, vec![allow(USER)])));
        require_owner_only(one, &expected(&[USER]), &file()).unwrap();
        // An elevated process: the user and the Administrators group (the default owner), in either order.
        let two = Ok(Some((true, vec![allow(ADMINS), allow(USER)])));
        require_owner_only(two, &expected(&[USER, ADMINS]), &file()).unwrap();
    }

    #[test]
    fn a_list_that_is_not_owner_only_is_refused_naming_the_folder() {
        let everyone = AccessEntry {
            sid: "S-1-1-0".to_owned(),
            ..allow(USER)
        };
        let deny = AccessEntry {
            kind: 1,
            flags: 0,
            mask: 0,
            sid: String::new(),
        };
        let cases: Vec<(&str, io::Result<AccessList>, Vec<String>)> = vec![
            // A FAT32 or exFAT drive: no list at all.
            ("no list", Ok(None), expected(&[USER])),
            (
                "unreadable",
                Err(io::Error::other("access denied")),
                expected(&[USER]),
            ),
            (
                "inherited",
                Ok(Some((false, vec![allow(USER)]))),
                expected(&[USER]),
            ),
            ("empty", Ok(Some((true, Vec::new()))), expected(&[USER])),
            (
                "another user",
                Ok(Some((true, vec![allow(USER), everyone]))),
                expected(&[USER]),
            ),
            (
                "not an allow entry",
                Ok(Some((true, vec![allow(USER), deny]))),
                expected(&[USER]),
            ),
            (
                "the owner missing",
                Ok(Some((true, vec![allow(USER)]))),
                expected(&[USER, ADMINS]),
            ),
        ];
        for (name, list, want) in cases {
            let err = require_owner_only(list, &want, &file()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other, "{name}");
            assert_eq!(
                err.to_string(),
                "E:\\ts: this folder's drive cannot restrict access to the file to you; choose another location",
                "{name}"
            );
        }
    }
}
