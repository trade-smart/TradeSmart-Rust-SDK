//! Script-master parsing (contract §8.3; vector `script_master_parse.json`). Header-based only: no column name is
//! assumed. The CSV rules are those of Python's `csv` module, not strict, which the reference SDK uses: a field that
//! starts with `"` is quoted (`""` inside it is one quote; the delimiter and line breaks inside it are literal; text
//! after its closing quote up to the next delimiter is appended; an unterminated one ends with the text), a quote
//! anywhere else is literal, and `\n`, `\r` and `\r\n` end a record outside quotes. The delimiter is whichever of
//! `,` `|` TAB `;` occurs most in the first non-blank line of the first 4096 characters (a tie goes to the first in
//! that order; `,` when none occurs). Rows whose cells are all blank are skipped; the first remaining row is the
//! header; header cells and values are trimmed (Python's `str.strip()`); a short row has no key for the missing
//! columns, a long row's extra cells are dropped, and with duplicate header names the last column wins (the key keeps
//! the place of its first column, as a Python `dict` does).
//!
//! A file that is not UTF-8 text is a `ResponseParseError` that asks for the file to be deleted and downloaded again,
//! wherever the bad bytes are (Python decodes before it parses); so is a file that is not valid CSV for Python's
//! parser: a NUL character (found when the parser reaches its line, as Python's line check does) or a field longer than
//! Python's default field limit (131072 characters). The whole file is read into memory (the download caps it at
//! 512 MiB unpacked) and parsed in one pass over its bytes; the callers run this on the blocking pool.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use crate::core::fields::py_strip;
use crate::error::{Error, ResponseParseError};
use crate::models::Exchange;

/// The longest field, in characters: Python's `csv.field_size_limit()` default.
pub(crate) const FIELD_LIMIT: usize = 131_072;

/// How many characters the delimiter is chosen from.
const SAMPLE_CHARS: usize = 4096;

/// The delimiters, in tie-break order.
const DELIMITERS: &[u8; 4] = b",|\t;";

/// The endpoint name script-master errors carry.
pub(crate) const ENDPOINT: &str = "script_master";

/// Why a script-master file could not be read.
#[derive(Debug, Clone)]
pub(crate) enum LoadError {
    /// The file does not exist (a cleanup job or another process removed it after its download): the callers
    /// download it once more.
    Missing,
    /// Any other failure, as the caller's error.
    Failed(Error),
}

/// The header of a parsed file: the column names without duplicates, in the order of their first column.
#[derive(Debug)]
struct Header {
    /// The names, trimmed, each once, in the order of their first column.
    keys: Box<[Box<str>]>,
    /// The header columns of each name, ascending.
    columns: Box<[Box<[usize]>]>,
    /// `present[n]` is how many names a row of `n` cells has (`n` up to the header's width): those whose first
    /// column is below `n`, always the first `present[n]` names.
    present: Box<[usize]>,
}

impl Header {
    fn new(cells: &[&str]) -> Self {
        let mut keys: Vec<Box<str>> = Vec::new();
        let mut columns: Vec<Vec<usize>> = Vec::new();
        let mut present = Vec::with_capacity(cells.len() + 1);
        present.push(0);
        for (column, cell) in cells.iter().enumerate() {
            let name = py_strip(cell);
            match keys.iter().position(|k| &**k == name) {
                Some(k) => {
                    if let Some(list) = columns.get_mut(k) {
                        list.push(column);
                    }
                }
                None => {
                    keys.push(name.into());
                    columns.push(vec![column]);
                }
            }
            present.push(keys.len());
        }
        Self {
            keys: keys.into_boxed_slice(),
            columns: columns.into_iter().map(Vec::into_boxed_slice).collect(),
            present: present.into_boxed_slice(),
        }
    }

    /// How many names a row of `cells` cells has.
    fn present(&self, cells: usize) -> usize {
        let width = self.present.len().saturating_sub(1);
        self.present.get(cells.min(width)).copied().unwrap_or(0)
    }
}

/// One row of a script master: the file's columns in header order (the files end with an empty column, key `""`),
/// every value a trimmed string. A row shorter than the header has no key for its missing columns; with duplicate
/// header names the value is that of the last column (the key keeps the place of the first).
///
/// Rows of one file share their header, so a row costs its own text and little more. `Debug` shows the row as a map.
#[derive(Clone)]
pub struct InstrumentRow {
    header: Arc<Header>,
    /// The values, one after the other.
    text: Box<str>,
    /// The end of each value in `text`; one per key the row has.
    ends: Box<[usize]>,
}

impl InstrumentRow {
    /// Builds the row of `cells` (raw, untrimmed) under `header`; `scratch` is reused space.
    fn build(header: &Arc<Header>, cells: &[&str], scratch: &mut String) -> Self {
        scratch.clear();
        let present = header.present(cells.len());
        let mut ends = Vec::with_capacity(present);
        for k in 0..present {
            let column = header
                .columns
                .get(k)
                .and_then(|cols| cols.iter().rev().find(|&&c| c < cells.len()));
            if let Some(cell) = column.and_then(|&c| cells.get(c)) {
                scratch.push_str(py_strip(cell));
            }
            ends.push(scratch.len());
        }
        Self {
            header: Arc::clone(header),
            text: scratch.as_str().into(),
            ends: ends.into_boxed_slice(),
        }
    }

    /// The value of the `i`-th key.
    fn value(&self, i: usize) -> &str {
        let start = match i.checked_sub(1) {
            Some(prev) => self.ends.get(prev).copied().unwrap_or(0),
            None => 0,
        };
        let end = self.ends.get(i).copied().unwrap_or(start);
        self.text.get(start..end).unwrap_or("")
    }

    /// The value of the column `key` (a header cell as written, trimmed), or `None` when the file has no such column
    /// or this row is too short to reach it.
    pub fn get(&self, key: &str) -> Option<&str> {
        let i = self.header.keys.iter().position(|k| &**k == key)?;
        (i < self.ends.len()).then(|| self.value(i))
    }

    /// How many columns the row has.
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    /// Whether the row has no column.
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// The column names of the row, in header order.
    pub fn keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.header.keys.iter().take(self.ends.len()).map(|k| &**k)
    }

    /// The (name, value) pairs of the row, in header order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.keys().enumerate().map(|(i, k)| (k, self.value(i)))
    }
}

impl PartialEq for InstrumentRow {
    /// Equal when they have the same names and values in the same order.
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Eq for InstrumentRow {}

impl fmt::Debug for InstrumentRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// `<EXCH>_symbols.txt`, the file name errors name.
pub(crate) fn file_name(exchange: &Exchange) -> String {
    format!("{}_symbols.txt", exchange.as_str())
}

/// A script-master `ResponseParseError` (no body). `status` is the HTTP status the error carries (200 for a file).
pub(crate) fn parse_error(message: &str, status: u16) -> Error {
    Error::response_parse(ResponseParseError::new(message, ENDPOINT, Some(status), ""))
}

/// The error of a file that is not UTF-8 text.
fn not_utf8(name: &str) -> Error {
    parse_error(
        &format!(
            "script master file {name} is not valid UTF-8 text; delete it and download the instruments again"
        ),
        200,
    )
}

/// The error of a file that is not valid CSV for Python's parser.
fn not_valid(name: &str, reason: &str) -> Error {
    parse_error(
        &format!(
            "script master file {name} is not a valid script master ({reason}); delete it and download the \
             instruments again"
        ),
        200,
    )
}

/// The error of a file removed again between its download and its read.
pub(crate) fn vanished(exchange: &Exchange) -> Error {
    parse_error(
        &format!(
            "script master file {} was removed before it could be read; download the instruments again",
            file_name(exchange)
        ),
        200,
    )
}

/// Parses a script master read from `reader` into header-keyed rows, in file order. Errors name the file
/// `<EXCH>_symbols.txt`.
///
/// # Errors
///
/// `Error::ResponseParse` for a file that is not UTF-8 text or not valid CSV; `Error::TradeSmart` naming the file
/// for a read failure.
pub(crate) fn parse_script_master(
    mut reader: impl Read,
    exchange: &Exchange,
) -> Result<Vec<InstrumentRow>, Error> {
    let name = file_name(exchange);
    let mut data = Vec::new();
    reader.read_to_end(&mut data).map_err(|e| {
        Error::tradesmart(&format!("cannot read the script master file {name}: {e}"))
    })?;
    parse_bytes(&data, &name)
}

/// Reads and parses the script-master file at `path` (opened with [`open_shared`]).
pub(crate) fn load_script_master(
    path: &Path,
    exchange: &Exchange,
) -> Result<Vec<InstrumentRow>, LoadError> {
    let file = match open_shared(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(LoadError::Missing),
        Err(e) => {
            return Err(LoadError::Failed(Error::tradesmart(&format!(
                "cannot read the script master file {}: {e}",
                file_name(exchange)
            ))));
        }
    };
    parse_script_master(file, exchange).map_err(LoadError::Failed)
}

/// Opens the SDK's own script master (or its sidecar) for reading. On Windows it shares read, write **and delete**,
/// so another client or process can replace the file while this reader holds it (the reader keeps its old copy); a
/// replace over a reader without delete sharing is a sharing violation. On Unix a replace by rename never conflicts
/// with an open reader.
pub(crate) fn open_shared(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

/// Parses a whole file's bytes.
fn parse_bytes(data: &[u8], name: &str) -> Result<Vec<InstrumentRow>, Error> {
    let text = std::str::from_utf8(data).map_err(|_| not_utf8(name))?;
    // One byte-order mark never becomes part of the first header (Python's utf-8-sig).
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let delimiter = choose_delimiter(text);
    // Python checks each line for a NUL before its parser reads it: the parse stops at the start of the first line
    // holding one, and an error in the text before it comes first.
    let nul_line = nul_line_start(text);
    let parsed = text.get(..nul_line.unwrap_or(text.len())).unwrap_or(text);
    let rows = parse_rows(parsed, delimiter).map_err(|reason| not_valid(name, &reason))?;
    if nul_line.is_some() {
        return Err(not_valid(name, "line contains NUL"));
    }
    Ok(rows)
}

/// Where the line holding the first NUL starts (lines end at `\n`, `\r` or `\r\n`, as Python reads them), or `None`.
fn nul_line_start(text: &str) -> Option<usize> {
    let nul = text.bytes().position(|b| b == 0)?;
    let before = text.as_bytes().get(..nul).unwrap_or_default();
    Some(
        before
            .iter()
            .rposition(|&b| b == b'\n' || b == b'\r')
            .map_or(0, |i| i + 1),
    )
}

/// The delimiter of `text`, chosen from the first non-blank line of its first 4096 characters.
fn choose_delimiter(text: &str) -> u8 {
    let end = text
        .char_indices()
        .nth(SAMPLE_CHARS)
        .map_or(text.len(), |(i, _)| i);
    let line = first_non_blank_line(text.get(..end).unwrap_or(text));
    let mut best = (b',', 0usize);
    for &d in DELIMITERS {
        let count = line.bytes().filter(|&b| b == d).count();
        if count > best.1 {
            best = (d, count);
        }
    }
    best.0
}

/// Whether `c` ends a line for Python's `str.splitlines()`.
fn is_py_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{b}'
            | '\u{c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// The first line of `sample` (split where `str.splitlines()` splits) that is not blank, or `""`.
fn first_non_blank_line(sample: &str) -> &str {
    let mut rest = sample;
    loop {
        let (line, next) = match rest.char_indices().find(|&(_, c)| is_py_line_break(c)) {
            Some((i, c)) => {
                let mut j = i + c.len_utf8();
                if c == '\r' && rest.as_bytes().get(j) == Some(&b'\n') {
                    j += 1;
                }
                (rest.get(..i).unwrap_or(""), rest.get(j..).unwrap_or(""))
            }
            None => (rest, ""),
        };
        if !py_strip(line).is_empty() {
            return line;
        }
        if next.is_empty() {
            return "";
        }
        rest = next;
    }
}

/// Every row of `text` (no NUL in it).
fn parse_rows(text: &str, delimiter: u8) -> Result<Vec<InstrumentRow>, String> {
    let mut rows = Vec::new();
    let mut header: Option<Arc<Header>> = None;
    let mut record = String::new();
    let mut ends: Vec<usize> = Vec::new();
    let mut scratch = String::new();
    let mut pos = 0;
    while pos < text.len() {
        pos = read_record(text, pos, delimiter, &mut record, &mut ends)?;
        let mut cells = Vec::with_capacity(ends.len());
        let mut start = 0;
        for &end in &ends {
            cells.push(record.get(start..end).unwrap_or(""));
            start = end;
        }
        if cells.iter().all(|c| py_strip(c).is_empty()) {
            continue;
        }
        match &header {
            None => header = Some(Arc::new(Header::new(&cells))),
            Some(h) => rows.push(InstrumentRow::build(h, &cells, &mut scratch)),
        }
    }
    Ok(rows)
}

/// The end of the unquoted text starting at `pos`: the next delimiter, line break or the end.
fn unquoted_end(bytes: &[u8], pos: usize, delimiter: u8) -> usize {
    bytes
        .get(pos..)
        .and_then(|rest| {
            rest.iter()
                .position(|&b| b == delimiter || b == b'\n' || b == b'\r')
        })
        .map_or(bytes.len(), |i| pos + i)
}

/// Appends `text[from..to]` to the field (which started at `field_start` in `record`), refusing a field past the
/// limit. Delimiters, quotes and line breaks are ASCII, so every cut falls on a character boundary.
fn push_part(
    record: &mut String,
    field_start: usize,
    text: &str,
    from: usize,
    to: usize,
) -> Result<(), String> {
    record.push_str(text.get(from..to).unwrap_or(""));
    let field = record.get(field_start..).unwrap_or("");
    if field.len() > FIELD_LIMIT && field.chars().count() > FIELD_LIMIT {
        return Err(format!("field larger than field limit ({FIELD_LIMIT})"));
    }
    Ok(())
}

/// Reads the record starting at `pos` (not at the end) into `record` (the fields one after the other) and `ends`
/// (where each field ends); returns where the next record starts.
fn read_record(
    text: &str,
    mut pos: usize,
    delimiter: u8,
    record: &mut String,
    ends: &mut Vec<usize>,
) -> Result<usize, String> {
    let bytes = text.as_bytes();
    record.clear();
    ends.clear();
    // A line break at the start of a record: an empty record (skipped as blank).
    match bytes.get(pos) {
        Some(b'\n') => return Ok(pos + 1),
        Some(b'\r') => return Ok(after_cr(bytes, pos)),
        _ => {}
    }
    loop {
        let field_start = record.len();
        if bytes.get(pos) == Some(&b'"') {
            pos += 1;
            loop {
                let quote = bytes
                    .get(pos..)
                    .and_then(|rest| rest.iter().position(|&b| b == b'"'))
                    .map(|i| pos + i);
                let Some(quote) = quote else {
                    // An unterminated quoted field ends with the text (not strict).
                    push_part(record, field_start, text, pos, bytes.len())?;
                    ends.push(record.len());
                    return Ok(bytes.len());
                };
                push_part(record, field_start, text, pos, quote)?;
                if bytes.get(quote + 1) == Some(&b'"') {
                    push_part(record, field_start, text, quote, quote + 1)?;
                    pos = quote + 2;
                } else {
                    pos = quote + 1;
                    break;
                }
            }
        }
        // Unquoted text, or what follows a closing quote (appended literally up to the field's end).
        let end = unquoted_end(bytes, pos, delimiter);
        push_part(record, field_start, text, pos, end)?;
        pos = end;
        ends.push(record.len());
        match bytes.get(pos) {
            None => return Ok(pos),
            Some(&b) if b == delimiter => {
                pos += 1;
                if pos >= bytes.len() {
                    // A delimiter at the very end opens one more (empty) field.
                    ends.push(record.len());
                    return Ok(pos);
                }
            }
            Some(b'\r') => return Ok(after_cr(bytes, pos)),
            Some(_) => return Ok(pos + 1),
        }
    }
}

/// The position after the `\r` at `pos` and a `\n` right after it.
fn after_cr(bytes: &[u8], pos: usize) -> usize {
    if bytes.get(pos + 1) == Some(&b'\n') {
        pos + 2
    } else {
        pos + 1
    }
}
