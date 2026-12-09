//! `genmodels`: writes the generated models, enums, stream messages and result records of the `tradesmart` crate.
//!
//! ```text
//! cargo run -p genmodels                                   # from sdk-rust/
//! cargo run -p genmodels -- --models <models.json> --out <tradesmart crate folder>
//! ```
//!
//! Without `--models` it reads `specifications/models.json` from the current folder's parent (the repository, where
//! `specifications/` sits beside `sdk-rust/`) or else from the current folder; without `--out` it writes into
//! `tradesmart/` below the current folder.
// A development tool: it reports on the terminal and stops on an error.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::print_stderr
)]

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut models: Option<PathBuf> = None;
    let mut out = PathBuf::from("tradesmart");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--models", Some(path)) => models = Some(PathBuf::from(path)),
            ("--out", Some(path)) => out = PathBuf::from(path),
            _ => {
                eprintln!(
                    "usage: genmodels [--models <models.json>] [--out <tradesmart crate folder>]"
                );
                return ExitCode::FAILURE;
            }
        }
    }
    let models = models.unwrap_or_else(|| {
        [
            PathBuf::from("../specifications/models.json"),
            PathBuf::from("specifications/models.json"),
        ]
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| {
            panic!("models.json not found in ../specifications or ./specifications; pass --models")
        })
    });
    let spec =
        std::fs::read_to_string(&models).unwrap_or_else(|e| panic!("{}: {e}", models.display()));
    for (rel, text) in genmodels::generate(&spec) {
        let path = out.join(&rel);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
        }
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        println!("wrote {}", path.display());
    }
    ExitCode::SUCCESS
}
