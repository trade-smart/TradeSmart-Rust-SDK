//! Windows: private files created with an owner-only access list, as the .NET, Java and Go SDKs create them; the read
//! side's check of a file's access list; the login command's exclusive redirect port.

use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
    GetTokenInformation, INHERIT_ONLY_ACE, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_READ_DATA,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(crate) use super::access::{ACCESS_ALLOWED, AccessEntry, AccessList};

/// The groups that stand for other users of the computer: Everyone, Users (`BUILTIN\Users`) and Authenticated Users.
const OTHERS: [&str; 3] = ["S-1-1-0", "S-1-5-32-545", "S-1-5-11"];

/// Creates `path` exclusively (it must not exist), open for reading and writing without sharing, with an access list
/// of its own given in the create call itself, so the file never exists with the folder's access: full control for
/// this process's user and, when it differs, for the default owner of new files (an elevated process creates files
/// owned by the Administrators group), nothing for anyone else, nothing inherited. A rename on the same volume keeps
/// the list. A descriptor that cannot be built fails the create; a drive that ignores it (no access lists) is caught
/// by [`verify_owner_only`], which the save runs on the new file.
pub(crate) fn create_owner_only(path: &Path) -> io::Result<File> {
    create_with_access(path, &owner_only_sddl()?)
}

/// Creates `path` exclusively, open for reading and writing without sharing, with the access list of the security
/// descriptor `sddl` (SDDL text) given in the create call itself.
pub(crate) fn create_with_access(path: &Path, sddl: &str) -> io::Result<File> {
    let descriptor = descriptor_from_sddl(sddl)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let wide = wide_text(path.as_os_str())?;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call; `attributes` points to a valid
    // self-relative security descriptor (`descriptor`, freed only after the call); no template handle is passed.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `handle` is a valid file handle just returned by CreateFileW and owned by nobody else; the File takes
    // it over and closes it once.
    Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
}

/// A buffer that Windows allocated with `LocalAlloc` (a security descriptor or SID text), freed on drop.
struct LocalBox(*mut c_void);

impl Drop for LocalBox {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer was allocated by Windows with LocalAlloc (the API that returned it says so) and is
            // freed exactly once, here.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

/// The protected access list of the private files as SDDL text: full control for this process's user and, when it
/// differs, for the default owner of new files. `D:P` is a protected list (nothing inherited); `A;;FA` allows
/// `FILE_ALL_ACCESS`.
fn owner_only_sddl() -> io::Result<String> {
    let (user, owner) = process_user_and_owner()?;
    let mut sddl = format!("D:P(A;;FA;;;{user})");
    if let Some(owner) = owner {
        sddl.push_str(&format!("(A;;FA;;;{owner})"));
    }
    Ok(sddl)
}

/// The security descriptor of the SDDL text `sddl`, self-relative.
fn descriptor_from_sddl(sddl: &str) -> io::Result<LocalBox> {
    let wide = wide_text(OsStr::new(sddl))?;
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call; `descriptor` is a valid out pointer;
    // the size out pointer may be null.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalBox(descriptor))
}

/// This process's user and, when it differs, the default owner of the objects it creates, as SID strings.
pub(crate) fn process_user_and_owner() -> io::Result<(String, Option<String>)> {
    let mut raw: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess takes no arguments and returns a pseudo handle that needs no closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `process` is this process's pseudo handle; `raw` is a valid out pointer.
    let ok = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a token handle just opened for this process and owned by nobody else; OwnedHandle closes it.
    let token = unsafe { OwnedHandle::from_raw_handle(raw as RawHandle) };
    let user_info = token_information(&token, TokenUser)?;
    let owner_info = token_information(&token, TokenOwner)?;
    // SAFETY: GetTokenInformation(TokenUser) filled the buffer (8-byte aligned, at least the reported size) with a
    // TOKEN_USER whose SID points inside the same buffer, which lives until the end of this function.
    let user_sid: PSID = unsafe { (*(user_info.as_ptr() as *const TOKEN_USER)).User.Sid };
    // SAFETY: as above, with a TOKEN_OWNER.
    let owner_sid: PSID = unsafe { (*(owner_info.as_ptr() as *const TOKEN_OWNER)).Owner };
    let user = sid_text(user_sid)?;
    // SAFETY: both SIDs are valid (filled by GetTokenInformation) and live in buffers kept until the end.
    let same = !owner_sid.is_null() && unsafe { EqualSid(user_sid, owner_sid) } != 0;
    let owner = if owner_sid.is_null() || same {
        None
    } else {
        Some(sid_text(owner_sid)?)
    };
    Ok((user, owner))
}

/// One class of the token's information, in a buffer of 8-byte words (aligned for the structures it holds).
fn token_information(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut needed: u32 = 0;
    let mut words: Vec<u64> = vec![0; 16];
    loop {
        let bytes = u32::try_from(words.len() * 8).unwrap_or(u32::MAX);
        // SAFETY: the handle is an open token; the buffer is writable for `bytes` bytes; `needed` is a valid out
        // pointer.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle() as HANDLE,
                class,
                words.as_mut_ptr().cast(),
                bytes,
                &mut needed,
            )
        };
        if ok != 0 {
            return Ok(words);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || needed <= bytes {
            return Err(err);
        }
        words = vec![0; (needed as usize).div_ceil(8)];
    }
}

/// The SID as text (`S-1-5-21-...`).
pub(crate) fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text: *mut u16 = ptr::null_mut();
    // SAFETY: `sid` is a valid SID; `text` is a valid out pointer for a LocalAlloc'd NUL-terminated string.
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut text) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = LocalBox(text.cast());
    let mut len = 0usize;
    loop {
        // SAFETY: Windows returned a NUL-terminated UTF-16 string and the units before `len` were not the terminator,
        // so `len` is at most the terminator's index: the pointer stays inside the string.
        let unit = unsafe { text.add(len) };
        // SAFETY: `unit` points inside the string (above), which lives until `owned` is dropped below.
        if unsafe { *unit } == 0 {
            break;
        }
        len += 1;
    }
    // SAFETY: `len` units before the terminator were just read; the buffer lives until `owned` is dropped below.
    let units = unsafe { std::slice::from_raw_parts(text, len) };
    let out = String::from_utf16_lossy(units);
    drop(owned);
    Ok(out)
}

/// Reads back the access list of `file`, just created by [`create_owner_only`] at `path`, and refuses it unless it is
/// the owner-only list asked for ([`super::access::require_owner_only`]): a drive without access lists (FAT32,
/// exFAT) ignores the list given at creation without an error. The error names the folder.
pub(crate) fn verify_owner_only(file: &File, path: &Path) -> io::Result<()> {
    let mut expected = Vec::with_capacity(2);
    let list = process_user_and_owner().and_then(|(user, owner)| {
        expected.push(user);
        expected.extend(owner);
        access_list(file)
    });
    super::access::require_owner_only(list, &expected, path)
}

/// The open file's access list: whether it is protected (inherits nothing) and its entries; `None` for a file with no
/// list at all (which grants everyone full access).
pub(crate) fn access_list(file: &File) -> io::Result<AccessList> {
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: the handle is an open file whose handle grants `READ_CONTROL` (any handle opened for reading does); the
    // out pointers are valid; the owner, group and system-list pointers may be null as they are not asked for.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(
            i32::try_from(status).unwrap_or(i32::MAX),
        ));
    }
    let _owned = LocalBox(descriptor);
    if dacl.is_null() {
        return Ok(None);
    }
    let mut control: u16 = 0;
    let mut revision: u32 = 0;
    // SAFETY: `descriptor` is the valid descriptor just returned (kept until `_owned` drops); the out pointers are
    // valid.
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut info = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    // SAFETY: `dacl` points into the descriptor, alive until `_owned` drops; `info` is writable for its whole size.
    let ok = unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            u32::try_from(size_of::<ACL_SIZE_INFORMATION>()).unwrap_or(u32::MAX),
            AclSizeInformation,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut entries = Vec::new();
    for i in 0..info.AceCount {
        let mut ace: *mut c_void = ptr::null_mut();
        // SAFETY: `i` is below the list's entry count; `ace` is a valid out pointer; the list is alive (above).
        if unsafe { GetAce(dacl, i, &mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetAce returned a pointer to an entry of the list, and every entry starts with an ACE_HEADER.
        let header = unsafe { *(ace as *const ACE_HEADER) };
        if header.AceType != ACCESS_ALLOWED {
            entries.push(AccessEntry {
                kind: header.AceType,
                flags: header.AceFlags,
                mask: 0,
                sid: String::new(),
            });
            continue;
        }
        let allowed = ace as *const ACCESS_ALLOWED_ACE;
        // SAFETY: an ACCESS_ALLOWED entry is an ACCESS_ALLOWED_ACE: the header, the mask, then the SID.
        let mask = unsafe { (*allowed).Mask };
        // SAFETY: as above; the SID starts at `SidStart`, inside the entry, and only its address is taken.
        let sid = unsafe { ptr::addr_of!((*allowed).SidStart) } as PSID;
        entries.push(AccessEntry {
            kind: header.AceType,
            flags: header.AceFlags,
            mask,
            sid: sid_text(sid)?,
        });
    }
    Ok(Some((control & SE_DACL_PROTECTED != 0, entries)))
}

/// Whether the open file's access list lets other users of the computer read it: an allow entry that applies to the
/// file itself and grants a read right (`FILE_READ_DATA`, `GENERIC_READ`, `GENERIC_ALL`) to Everyone, Users or
/// Authenticated Users, or no list at all.
pub(crate) fn readable_by_others(file: &File) -> io::Result<bool> {
    let Some((_, entries)) = access_list(file)? else {
        return Ok(true);
    };
    let reads = FILE_READ_DATA | GENERIC_READ | GENERIC_ALL;
    Ok(entries.iter().any(|e| {
        e.kind == ACCESS_ALLOWED
            && u32::from(e.flags) & INHERIT_ONLY_ACE == 0
            && e.mask & reads != 0
            && OTHERS.contains(&e.sid.as_str())
    }))
}

/// Gives the socket `socket` (not yet bound) exclusive use of the address it binds, so no other socket, of this user
/// or another, can bind the same port, even with `SO_REUSEADDR` (`SO_EXCLUSIVEADDRUSE`).
#[cfg(feature = "cli")]
pub(crate) fn exclusive_address_use(socket: std::os::windows::io::RawSocket) -> io::Result<()> {
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOCKET, SOCKET_ERROR, SOL_SOCKET, setsockopt,
    };
    let on: i32 = 1;
    let socket = SOCKET::try_from(socket)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "not a socket handle"))?;
    // SAFETY: `socket` is an open socket owned by the caller; `on` is a readable 4-byte BOOL that outlives the call,
    // and its exact size is passed.
    let status = unsafe {
        setsockopt(
            socket,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&on as *const i32).cast(),
            i32::try_from(size_of::<i32>()).unwrap_or(4),
        )
    };
    if status == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `text` as NUL-terminated UTF-16; an embedded NUL is refused.
fn wide_text(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path holds a NUL character",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// Turns off the echo of the console on standard input (line input and Ctrl+C handling stay on) and returns the
/// restore of its mode as it was; `None` when standard input is not a console.
#[cfg(feature = "cli")]
pub(crate) fn echo_off() -> Option<impl FnOnce() + Send + 'static> {
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    // SAFETY: GetStdHandle takes a constant and only returns a handle (possibly null or INVALID_HANDLE_VALUE).
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if input.is_null() || input == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut mode = 0;
    // SAFETY: `input` is this process's standard input handle; `mode` is a valid out pointer. A handle that is not a
    // console makes the call fail (zero).
    if unsafe { GetConsoleMode(input, &mut mode) } == 0 {
        return None;
    }
    // SAFETY: `input` is a console input handle (GetConsoleMode succeeded on it); the mode is its own without echo.
    if unsafe { SetConsoleMode(input, mode & !ENABLE_ECHO_INPUT) } == 0 {
        return None;
    }
    // The handle is looked up again on restore (a handle is not `Send`); it is the same standard input.
    Some(move || {
        // SAFETY: as above.
        let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if !input.is_null() && input != INVALID_HANDLE_VALUE {
            // SAFETY: `input` is the console input handle whose mode was read above; a failure leaves nothing to do.
            unsafe {
                SetConsoleMode(input, mode);
            }
        }
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use chrono::{DateTime, Utc};
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

    use super::*;
    use crate::auth::next_expiry;
    use crate::env::Platform;
    use crate::environments::Environment;
    use crate::secret::Secret;
    use crate::time_input::IST;
    use crate::token::StoredLogin;
    use crate::token::store::write_token_file;

    fn assert_owner_only(file: &File) {
        let (user, owner) = process_user_and_owner().unwrap();
        let (protected, entries) = access_list(file).unwrap().expect("no access list");
        assert!(protected, "the list inherits from the folder");
        let mut want = vec![user];
        want.extend(owner);
        assert_eq!(entries.len(), want.len(), "{entries:?}");
        for entry in &entries {
            assert_eq!(entry.kind, ACCESS_ALLOWED, "{entries:?}");
            assert_eq!(entry.mask, FILE_ALL_ACCESS, "{entries:?}");
            assert!(
                want.contains(&entry.sid),
                "{} is not this user or the default owner",
                entry.sid
            );
        }
    }

    #[test]
    fn the_token_file_grants_only_the_current_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let issued = DateTime::<Utc>::from(std::time::SystemTime::now()).with_timezone(&IST);
        let login = StoredLogin {
            client_id: "SYNTH01".to_owned(),
            access_token: Secret::new("synthetic-token-0001"),
            issued_at: issued,
            expires_at: next_expiry(&issued).unwrap(),
        };
        // Whatever platform is named, the host's rules apply.
        for platform in [Platform::Windows, Platform::Posix] {
            write_token_file(&path, &login, platform, Environment::Production).unwrap();
            assert_owner_only(&File::open(&path).unwrap());
        }
    }

    #[test]
    fn a_temp_file_is_owner_only_from_its_creation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".token.json.0123456789abcdef.tmp");
        // Checked through the creating handle: the file is open without sharing.
        let file = create_owner_only(&path).unwrap();
        assert_owner_only(&file);
        // The save's read-back check accepts it (an NTFS folder keeps the list).
        verify_owner_only(&file, &path).unwrap();
    }

    /// A file whose access list lets Everyone, Users or Authenticated Users read it is told apart from an owner-only
    /// one (the read side of a file another program wrote, or one in a shared folder).
    #[test]
    fn a_file_others_can_read_is_told_apart_from_an_owner_only_one() {
        let dir = tempfile::tempdir().unwrap();
        let (user, _) = process_user_and_owner().unwrap();
        let own = dir.path().join("own.json");
        drop(create_owner_only(&own).unwrap());
        assert!(!readable_by_others(&File::open(&own).unwrap()).unwrap());
        for (name, other) in [("everyone", "WD"), ("users", "BU"), ("authenticated", "AU")] {
            let path = dir.path().join(format!("{name}.json"));
            let sddl = format!("D:P(A;;FA;;;{user})(A;;FR;;;{other})");
            drop(create_with_access(&path, &sddl).unwrap());
            assert!(
                readable_by_others(&File::open(&path).unwrap()).unwrap(),
                "{name}"
            );
        }
        // Write access alone for others reveals nothing; an entry that only passes to children does not apply.
        let path = dir.path().join("write-only.json");
        let sddl = format!("D:P(A;;FA;;;{user})(A;;FW;;;WD)");
        drop(create_with_access(&path, &sddl).unwrap());
        assert!(!readable_by_others(&File::open(&path).unwrap()).unwrap());
    }

    /// The token file's reader warns (it does not refuse: other SDKs may have written the file) when others can read
    /// the file, naming the file and never its content.
    #[test]
    fn reading_a_file_others_can_read_warns_once() {
        use crate::testsupport::{capture_logs, logged};
        use crate::token::store::read_token_file;
        let dir = tempfile::tempdir().unwrap();
        let (user, _) = process_user_and_owner().unwrap();
        let path = dir.path().join("token.json");
        let issued = DateTime::<Utc>::from(std::time::SystemTime::now()).with_timezone(&IST);
        let login = StoredLogin {
            client_id: "SYNTH01".to_owned(),
            access_token: Secret::new("synthetic-token-0001"),
            issued_at: issued,
            expires_at: next_expiry(&issued).unwrap(),
        };
        write_token_file(&path, &login, Platform::Windows, Environment::Production).unwrap();
        let (logs, guard) = capture_logs();
        read_token_file(
            &path,
            DateTime::<Utc>::from(std::time::SystemTime::now()),
            Platform::Windows,
            Environment::Production,
        )
        .unwrap()
        .unwrap();
        assert!(
            logged(&logs.text(), "WARN", "tradesmart").is_empty(),
            "{}",
            logs.text()
        );
        let shared = dir.path().join("shared.json");
        let sddl = format!("D:P(A;;FA;;;{user})(A;;FR;;;WD)");
        let mut file = create_with_access(&shared, &sddl).unwrap();
        std::io::Write::write_all(&mut file, &std::fs::read(&path).unwrap()).unwrap();
        drop(file);
        read_token_file(
            &shared,
            DateTime::<Utc>::from(std::time::SystemTime::now()),
            Platform::Windows,
            Environment::Production,
        )
        .unwrap()
        .unwrap();
        drop(guard);
        let warned = logged(&logs.text(), "WARN", "tradesmart");
        assert_eq!(warned.len(), 1, "{}", logs.text());
        assert!(
            warned[0].contains(&shared.display().to_string()),
            "{}",
            warned[0]
        );
        assert!(
            warned[0].contains("other users of this computer can read it"),
            "{}",
            warned[0]
        );
        assert!(!logs.text().contains("synthetic-token-0001"));
    }

    /// The login command's redirect listener holds its port exclusively: another socket of this user cannot bind the
    /// same port, even with `SO_REUSEADDR`.
    #[cfg(feature = "cli")]
    #[test]
    fn a_second_bind_of_an_exclusive_port_fails() {
        use std::os::windows::io::AsRawSocket;
        let first = tokio::net::TcpSocket::new_v4().unwrap();
        exclusive_address_use(first.as_raw_socket()).unwrap();
        first.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = first.local_addr().unwrap();
        let second = tokio::net::TcpSocket::new_v4().unwrap();
        second.set_reuseaddr(true).unwrap();
        assert!(second.bind(addr).is_err(), "a second socket bound {addr}");
    }

    #[test]
    fn create_owner_only_refuses_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        let err = create_owner_only(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
    }
}
