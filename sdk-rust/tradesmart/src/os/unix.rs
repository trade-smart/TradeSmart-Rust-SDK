//! Unix: the effective user id, the owner-only check of an opened private file, and an open that never waits.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// The process's effective user id.
pub(crate) fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments, always succeeds (POSIX: "shall not fail") and reads no memory of this
    // process; it only returns a number.
    unsafe { libc::geteuid() }
}

/// Why an opened private file is refused, like ssh: owned by another user, or open to group or others; `None` when it
/// is private.
pub(crate) fn check_owner_only(meta: &Metadata) -> Option<&'static str> {
    if meta.uid() != effective_uid() {
        return Some("is owned by another user; delete it and log in again");
    }
    if meta.mode() & 0o077 != 0 {
        return Some(
            "has unsafe permissions (group or others can access it); delete it and log in again, or restrict it \
             with chmod 600",
        );
    }
    None
}

/// Opens `path` for reading without waiting: a FIFO swapped in after the path check does not block the open
/// (`O_NONBLOCK` has no effect on a regular file).
pub(crate) fn open_no_wait(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// Turns off the echo of the terminal on standard input (canonical line input and the interrupt key stay on) and
/// returns the restore of its settings as they were; `None` when standard input is not a terminal.
#[cfg(feature = "cli")]
pub(crate) fn echo_off() -> Option<impl FnOnce() + Send + 'static> {
    echo_off_on(libc::STDIN_FILENO)
}

/// [`echo_off`] on the descriptor `fd`.
#[cfg(feature = "cli")]
fn echo_off_on(fd: libc::c_int) -> Option<impl FnOnce() + Send + 'static> {
    let mut saved = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `saved` is a valid, writable termios structure for tcgetattr to fill; an invalid descriptor or one that
    // is not a terminal makes the call fail (non-zero) without writing anything we read.
    if unsafe { libc::tcgetattr(fd, saved.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: tcgetattr returned 0, so it filled every field of `saved`.
    let saved = unsafe { saved.assume_init() };
    let mut quiet = saved;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ICANON | libc::ISIG;
    // SAFETY: `quiet` is a fully initialised termios structure read from this terminal; tcsetattr only reads it.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) } != 0 {
        return None;
    }
    Some(move || {
        // SAFETY: `saved` is the terminal's own earlier settings, fully initialised; tcsetattr only reads it. A failure
        // (the terminal has gone) leaves nothing to restore.
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &saved);
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::*;

    #[test]
    fn effective_uid_owns_the_files_this_process_creates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().uid(), effective_uid());
    }

    #[test]
    fn owner_only_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        for (mode, problem) in [
            (0o600, None),
            (0o400, None),
            (0o700, None),
            (0o640, Some("unsafe permissions")),
            (0o604, Some("unsafe permissions")),
            (0o610, Some("unsafe permissions")),
            (0o601, Some("unsafe permissions")),
        ] {
            std::fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            let got = check_owner_only(&open_no_wait(&path).unwrap().metadata().unwrap());
            match problem {
                None => assert_eq!(got, None, "{mode:o}"),
                Some(p) => assert!(got.unwrap().contains(p), "{mode:o}: {got:?}"),
            }
        }
    }

    /// A descriptor that is not a terminal (a regular file) cannot have its echo turned off.
    #[cfg(feature = "cli")]
    #[test]
    fn echo_off_needs_a_terminal() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("f")).unwrap();
        assert!(echo_off_on(file.as_raw_fd()).is_none());
        assert!(echo_off_on(-1).is_none());
    }

    #[test]
    fn open_no_wait_reads_a_regular_file() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"content").unwrap();
        let mut text = String::new();
        open_no_wait(&path)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "content");
    }
}
