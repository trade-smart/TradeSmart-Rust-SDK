//! Operating-system calls for the private files (the token file): the owner and mode
//! check and the effective user id on Unix, the owner-only access list on Windows (as the .NET, Java and Go SDKs
//! write it), and the terminal echo turned off for the login command's key prompts (feature `cli`: termios on Unix,
//! the console mode on Windows). The only code of the crate where `unsafe` is allowed; every `unsafe` block carries a
//! `// SAFETY:` comment.
#![allow(unsafe_code)]

pub(crate) mod access;
#[cfg(unix)]
pub(crate) mod unix;
#[cfg(windows)]
pub(crate) mod windows;
