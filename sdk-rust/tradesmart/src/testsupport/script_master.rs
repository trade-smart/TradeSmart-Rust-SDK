//! Script-master fixtures: zips and cached files with a given modification time.

use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

/// A zip (deflated) holding one member per (name, content) pair, in order.
pub(crate) fn zip_of(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, content) in members {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        w.start_file(*name, options).unwrap();
        w.write_all(content).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// Writes a cached script master with its modification time.
pub(crate) fn write_cached(path: &Path, content: &str, mtime: SystemTime) {
    std::fs::write(path, content).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}
