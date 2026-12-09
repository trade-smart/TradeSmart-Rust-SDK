//! No `f32` or `f64` where a price, money or volume travels: none in a `pub`
//! struct field, function parameter or return type, except `Price::from_f64`'s parameter, `ConfigValue::Float` and the
//! Greeks inputs `OptionGreeksOptions::rate` and `::dividend_yield` (the fields and their setters' parameter); none
//! at all in `src/core/jdata.rs`, `src/price.rs` (except `from_f64`), `src/core/fields.rs`, `src/net/` and the
//! generated `*_gen.rs` files. The option Greeks (`src/greeks/`) are exempt from both checks by path: floating-point
//! maths on purpose. Also pins the public API file: no item from the benchmark seam and no `cfg` seam.
//!
//! The library sources are read with `syn` (a dev-dependency); `#[cfg(test)]` items and the test-only files are left
//! out.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};
use syn::{Attribute, File, ImplItem, Item, Signature, Type, Visibility};

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// Every `.rs` file under `dir`, as a path relative to `src/` with `/` separators.
fn rust_files(dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let rel = path.strip_prefix(src_dir()).unwrap();
            out.push(
                rel.components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }
}

/// The one folder exempt from both checks, by path: the option Greeks (`tradesmart::greeks`) are floating-point maths
/// on purpose (contract §10.8: the models take and return floats, and their records hold `f64`); no price, money or
/// volume of the wire path goes through them.
const FLOAT_EXEMPT_DIR: &str = "greeks/";

/// Every library file: everything under `src/` except the test-only ones (`conformance/`, `testsupport/`,
/// `*_tests.rs`) and the benchmark seam (`bench_api.rs`, built only with `--cfg tradesmart_bench`, not part of the API).
fn all_library_files() -> Vec<String> {
    let mut all = Vec::new();
    rust_files(&src_dir(), &mut all);
    all.retain(|f| {
        !f.starts_with("conformance/")
            && !f.starts_with("testsupport/")
            && !f.ends_with("_tests.rs")
            && f != "bench_api.rs"
    });
    all.sort();
    all
}

/// The library files the checks scan: every library file outside [`FLOAT_EXEMPT_DIR`].
fn library_files() -> Vec<String> {
    let mut files = all_library_files();
    files.retain(|f| !f.starts_with(FLOAT_EXEMPT_DIR));
    files
}

/// The exemption is the Greeks folder alone: it exists, holds floats (so the exemption is still needed), and every
/// other library file is scanned, the analytics records (`Decimal` only) included.
#[test]
fn only_the_greeks_folder_is_exempt() {
    let all = all_library_files();
    let exempt: Vec<&String> = all
        .iter()
        .filter(|f| f.starts_with(FLOAT_EXEMPT_DIR))
        .collect();
    assert!(
        exempt.iter().any(|f| *f == "greeks/records_gen.rs"),
        "{exempt:?}"
    );
    // The carry forward is float maths (it feeds the Greeks); the contract selection beside it is not: its strike,
    // tick size and lot size are exact, so no public float may appear in it.
    assert!(exempt.iter().any(|f| *f == "greeks/carry.rs"), "{exempt:?}");
    let mut in_contracts = Vec::new();
    public_floats(
        &parse("greeks/contracts.rs", false).items,
        "greeks/contracts.rs",
        &mut in_contracts,
    );
    assert!(in_contracts.is_empty(), "{in_contracts:?}");
    let scanned = library_files();
    assert_eq!(scanned.len() + exempt.len(), all.len());
    assert!(scanned.iter().any(|f| f == "analytics/records_gen.rs"));
    let mut found = Vec::new();
    for rel in &exempt {
        public_floats(&parse(rel, false).items, rel, &mut found);
    }
    assert!(
        !found.is_empty(),
        "no float left in greeks/: drop the exemption"
    );
}

/// Whether a `cfg` predicate holds only in test builds: `test`, or `any(..)` / `all(..)` with such a part (the review's
/// rule: `cfg(any(test, ..))` is dropped too). `not(..)` never is: `cfg(not(test))` is the production build.
fn test_only(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(p) => p.is_ident("test"),
        syn::Meta::List(l) if l.path.is_ident("any") || l.path.is_ident("all") => l
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|parts| parts.iter().any(test_only)),
        _ => false,
    }
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg") && a.parse_args::<syn::Meta>().is_ok_and(|m| test_only(&m))
    })
}

fn strip_tests(items: &mut Vec<Item>, drop_from_f64: bool) {
    items.retain(|i| match i {
        Item::Mod(m) => !is_cfg_test(&m.attrs),
        Item::Fn(f) => !is_cfg_test(&f.attrs),
        Item::Impl(i) => !is_cfg_test(&i.attrs),
        Item::Use(u) => !is_cfg_test(&u.attrs),
        Item::Const(c) => !is_cfg_test(&c.attrs),
        Item::Struct(s) => !is_cfg_test(&s.attrs),
        Item::Enum(e) => !is_cfg_test(&e.attrs),
        Item::Trait(t) => !is_cfg_test(&t.attrs),
        _ => true,
    });
    for item in items.iter_mut() {
        match item {
            Item::Mod(m) => {
                if let Some((_, inner)) = &mut m.content {
                    strip_tests(inner, drop_from_f64);
                }
            }
            Item::Impl(i) => {
                i.items.retain(|ii| match ii {
                    ImplItem::Fn(f) => {
                        !is_cfg_test(&f.attrs) && !(drop_from_f64 && f.sig.ident == "from_f64")
                    }
                    ImplItem::Const(c) => !is_cfg_test(&c.attrs),
                    _ => true,
                });
            }
            _ => {}
        }
    }
}

fn parse(rel: &str, drop_from_f64: bool) -> File {
    let text = fs::read_to_string(src_dir().join(rel)).unwrap();
    let mut file = syn::parse_file(&text).unwrap_or_else(|e| panic!("{rel}: {e}"));
    strip_tests(&mut file.items, drop_from_f64);
    file
}

fn is_float(name: &syn::Ident) -> bool {
    name == "f32" || name == "f64"
}

/// Finds a float type anywhere in a type.
#[derive(Default)]
struct FloatType(bool);

impl<'ast> Visit<'ast> for FloatType {
    fn visit_type_path(&mut self, t: &'ast syn::TypePath) {
        if t.path.segments.last().is_some_and(|s| is_float(&s.ident)) {
            self.0 = true;
        }
        visit::visit_type_path(self, t);
    }
}

fn has_float_type(ty: &Type) -> bool {
    let mut v = FloatType::default();
    v.visit_type(ty);
    v.0
}

fn generics_have_float(g: &syn::Generics) -> bool {
    let mut v = FloatType::default();
    v.visit_generics(g);
    v.0
}

/// Finds a float anywhere on the wire path: a name holding `f32` or `f64` (`f64`, `to_f64`, `as_f64`,
/// `from_f64_retain`), a float literal, an integer literal with a float suffix.
#[derive(Default)]
struct FloatName(Vec<String>);

impl<'ast> Visit<'ast> for FloatName {
    fn visit_ident(&mut self, i: &'ast syn::Ident) {
        let s = i.to_string();
        if s.contains("f32") || s.contains("f64") {
            self.0.push(s);
        }
    }

    fn visit_lit_float(&mut self, l: &'ast syn::LitFloat) {
        self.0.push(format!("float literal {l}"));
    }

    fn visit_lit_int(&mut self, l: &'ast syn::LitInt) {
        if matches!(l.suffix(), "f32" | "f64") {
            self.0.push(format!("float literal {}", l.base10_digits()));
        }
    }
}

fn sig_floats(sig: &Signature) -> Vec<String> {
    let mut out = Vec::new();
    for input in &sig.inputs {
        if matches!(input, syn::FnArg::Typed(t) if has_float_type(&t.ty)) {
            out.push(format!("{}: parameter", sig.ident));
        }
    }
    if matches!(&sig.output, syn::ReturnType::Type(_, ty) if has_float_type(ty)) {
        out.push(format!("{}: return type", sig.ident));
    }
    if generics_have_float(&sig.generics) {
        out.push(format!("{}: generics", sig.ident));
    }
    out
}

fn is_pub(v: &Visibility) -> bool {
    matches!(v, Visibility::Public(_))
}

/// The file of `OptionGreeksOptions`, whose `rate` and `dividend_yield` are floats on purpose (contract §10.8: inputs of
/// the Greeks, not prices): the two fields and the parameter of their setters are exempt, nothing else in the file.
const GREEKS_INPUTS_FILE: &str = "client/derived_options.rs";
const GREEKS_INPUTS: [&str; 2] = ["rate", "dividend_yield"];

/// Float types in the public surface of `items`: a `pub` struct's `pub` fields, an enum's variant fields, a `pub`
/// function, a method of an inherent impl with `pub`, every method of a trait impl or `pub` trait, a `pub` const.
fn public_floats(items: &[Item], rel: &str, out: &mut Vec<String>) {
    for item in items {
        match item {
            Item::Struct(s) if is_pub(&s.vis) => {
                if generics_have_float(&s.generics) {
                    out.push(format!("{rel}: {} generics", s.ident));
                }
                for (n, f) in s.fields.iter().enumerate() {
                    let name = f.ident.as_ref().map_or(n.to_string(), ToString::to_string);
                    let exempt = rel == GREEKS_INPUTS_FILE
                        && s.ident == "OptionGreeksOptions"
                        && GREEKS_INPUTS.contains(&name.as_str());
                    if !exempt && is_pub(&f.vis) && has_float_type(&f.ty) {
                        out.push(format!("{rel}: {}.{name}", s.ident));
                    }
                }
            }
            Item::Enum(e) if is_pub(&e.vis) => {
                if generics_have_float(&e.generics) {
                    out.push(format!("{rel}: {} generics", e.ident));
                }
                for v in &e.variants {
                    let exempt =
                        rel == "config.rs" && e.ident == "ConfigValue" && v.ident == "Float";
                    if !exempt && v.fields.iter().any(|f| has_float_type(&f.ty)) {
                        out.push(format!("{rel}: {}::{}", e.ident, v.ident));
                    }
                }
            }
            Item::Fn(f) if is_pub(&f.vis) => {
                out.extend(
                    sig_floats(&f.sig)
                        .into_iter()
                        .map(|m| format!("{rel}: {m}")),
                );
            }
            Item::Impl(i) => {
                let mut head = FloatType::default();
                head.visit_generics(&i.generics);
                head.visit_type(&i.self_ty);
                if let Some((_, path, _)) = &i.trait_ {
                    head.visit_path(path);
                }
                if head.0 {
                    out.push(format!("{rel}: impl header"));
                }
                for ii in &i.items {
                    match ii {
                        ImplItem::Fn(f) if is_pub(&f.vis) || i.trait_.is_some() => {
                            let exempt = (rel == "price.rs" && f.sig.ident == "from_f64")
                                || (rel == GREEKS_INPUTS_FILE
                                    && i.trait_.is_none()
                                    && GREEKS_INPUTS.iter().any(|n| f.sig.ident == n));
                            if exempt {
                                // Only the parameter is exempt: the return type must hold no float.
                                if matches!(&f.sig.output, syn::ReturnType::Type(_, ty) if has_float_type(ty))
                                {
                                    out.push(format!("{rel}: {}: return type", f.sig.ident));
                                }
                            } else {
                                out.extend(
                                    sig_floats(&f.sig)
                                        .into_iter()
                                        .map(|m| format!("{rel}: {m}")),
                                );
                            }
                        }
                        ImplItem::Const(c) if is_pub(&c.vis) && has_float_type(&c.ty) => {
                            out.push(format!("{rel}: const {}", c.ident));
                        }
                        _ => {}
                    }
                }
            }
            Item::Trait(t) if is_pub(&t.vis) => {
                let mut head = FloatType::default();
                head.visit_generics(&t.generics);
                for b in &t.supertraits {
                    head.visit_type_param_bound(b);
                }
                if head.0 {
                    out.push(format!("{rel}: {} generics", t.ident));
                }
                for ti in &t.items {
                    if let syn::TraitItem::Fn(f) = ti {
                        out.extend(
                            sig_floats(&f.sig)
                                .into_iter()
                                .map(|m| format!("{rel}: {m}")),
                        );
                    }
                }
            }
            Item::Const(c) if is_pub(&c.vis) && has_float_type(&c.ty) => {
                out.push(format!("{rel}: const {}", c.ident));
            }
            Item::Static(c) if is_pub(&c.vis) && has_float_type(&c.ty) => {
                out.push(format!("{rel}: static {}", c.ident));
            }
            Item::Type(t) if is_pub(&t.vis) && has_float_type(&t.ty) => {
                out.push(format!("{rel}: type {}", t.ident));
            }
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    public_floats(inner, rel, out);
                }
            }
            _ => {}
        }
    }
}

#[test]
fn no_float_in_a_public_type() {
    let files = library_files();
    assert!(
        files.len() > 40,
        "the library files were not found: {files:?}"
    );
    let mut found = Vec::new();
    for rel in &files {
        let file = parse(rel, false);
        public_floats(&file.items, rel, &mut found);
    }
    assert!(
        found.is_empty(),
        "f32/f64 in the public API:\n  {}",
        found.join("\n  ")
    );
}

/// The files that never mention a float at all (outside test code, and `Price::from_f64`).
fn float_free_files() -> Vec<String> {
    library_files()
        .into_iter()
        .filter(|f| {
            f == "core/jdata.rs"
                || f == "price.rs"
                || f == "core/fields.rs"
                || f.starts_with("net/")
                || f.ends_with("_gen.rs")
        })
        .collect()
}

#[test]
fn the_wire_path_files_are_float_free() {
    let files = float_free_files();
    for must in ["core/jdata.rs", "price.rs", "core/fields.rs", "net/mod.rs"] {
        assert!(
            files.iter().any(|f| f == must),
            "{must} is not scanned: {files:?}"
        );
    }
    assert!(
        files.iter().any(|f| f.ends_with("_gen.rs")),
        "no generated file is scanned"
    );
    let mut found = Vec::new();
    for rel in &files {
        let file = parse(rel, rel == "price.rs");
        let mut v = FloatName::default();
        v.visit_file(&file);
        found.extend(v.0.into_iter().map(|n| format!("{rel}: {n}")));
    }
    assert!(
        found.is_empty(),
        "f32/f64 on the wire path:\n  {}",
        found.join("\n  ")
    );
}

/// The scanner sees what it must: a float in each public position, the two exemptions, and test code left out.
#[test]
fn the_scanner_finds_each_position_and_honours_the_exemptions() {
    let source = r#"
        pub struct A { pub x: f64, pub y: Vec<Option<f32>>, z: f64 }
        pub struct B(pub f64);
        pub enum ConfigValue { Float(f64) }
        pub enum Other { Float(f64) }
        pub fn p(a: &f64) {}
        pub fn r() -> Option<f64> { None }
        fn private(a: f64) {}
        pub struct Price;
        impl Price { pub fn from_f64(f: f64) -> Self { Price } pub fn other(f: f64) {} }
        impl From<f64> for A { fn from(v: f64) -> Self { A { x: v, y: vec![], z: v } } }
        #[cfg(test)]
        mod tests { pub fn t(a: f64) {} }
    "#;
    let mut file = syn::parse_file(source).unwrap();
    strip_tests(&mut file.items, false);
    let mut found = Vec::new();
    public_floats(&file.items, "price.rs", &mut found);
    found.sort();
    assert_eq!(
        found,
        [
            "price.rs: A.x",
            "price.rs: A.y",
            "price.rs: B.0",
            "price.rs: ConfigValue::Float",
            "price.rs: Other::Float",
            "price.rs: from: parameter",
            "price.rs: impl header",
            "price.rs: other: parameter",
            "price.rs: p: parameter",
            "price.rs: r: return type",
        ]
    );
}

/// The Greeks inputs' exemption reaches the two fields of `OptionGreeksOptions` and their setters' parameter only, in
/// its own file only; and the real file still holds both floats (the exemption is still needed).
#[test]
fn only_the_option_greeks_rate_and_dividend_yield_are_exempt() {
    let source = r#"
        pub struct OptionGreeksOptions { pub rate: Option<f64>, pub dividend_yield: Option<f64>, pub other: f64 }
        pub struct Other { pub rate: f64 }
        impl OptionGreeksOptions {
            pub fn rate(self, rate: f64) -> Self { self }
            pub fn dividend_yield(self, q: f64) -> f64 { q }
            pub fn other(self, x: f64) -> Self { self }
        }
    "#;
    assert_eq!(
        floats_in(source, "client/derived_options.rs"),
        [
            "client/derived_options.rs: OptionGreeksOptions.other",
            "client/derived_options.rs: Other.rate",
            "client/derived_options.rs: dividend_yield: return type",
            "client/derived_options.rs: other: parameter",
        ]
    );
    assert_eq!(floats_in(source, "client/derived.rs").len(), 8);
    let real = parse(GREEKS_INPUTS_FILE, false);
    let fields: Vec<String> = real
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(s) if s.ident == "OptionGreeksOptions" => Some(s),
            _ => None,
        })
        .flat_map(|s| s.fields.iter())
        .filter(|f| has_float_type(&f.ty))
        .filter_map(|f| f.ident.as_ref().map(ToString::to_string))
        .collect();
    assert_eq!(
        fields, GREEKS_INPUTS,
        "drop the exemption if a field is gone"
    );
}

fn floats_in(source: &str, rel: &str) -> Vec<String> {
    let mut file = syn::parse_file(source).unwrap();
    strip_tests(&mut file.items, false);
    let mut found = Vec::new();
    public_floats(&file.items, rel, &mut found);
    found.sort();
    found
}

fn names_in(source: &str) -> Vec<String> {
    let file = syn::parse_file(source).unwrap();
    let mut v = FloatName::default();
    v.visit_file(&file);
    v.0
}

/// A name that holds `f32`/`f64` (`to_f64`, `as_f64`, `from_f64_retain`) and any float literal count on the wire path.
#[test]
fn the_wire_path_scan_flags_float_names_and_literals() {
    assert_eq!(names_in("fn f(p: Price) { p.to_f64(); }").len(), 1);
    assert_eq!(names_in("fn f(p: Price) { p.as_f64(); }").len(), 1);
    assert_eq!(names_in("fn f() { Price::from_f64_retain(1); }").len(), 1);
    assert_eq!(names_in("fn f() -> f32 { 0 }").len(), 1);
    assert_eq!(names_in("fn f() { let _ = 1.5; }").len(), 1);
    assert_eq!(names_in("fn f() { let _ = 1f64; }").len(), 1);
    assert!(names_in("fn f() { let _ = 15; let _ = \"1.5 f64\"; }").is_empty());
}

/// `ConfigValue::Float` is exempt in `config.rs` only; generic bounds, where clauses and default type parameters are
/// part of the public surface.
#[test]
fn the_exemption_is_narrow_and_generics_are_scanned() {
    let cv = "pub enum ConfigValue { Float(f64) }";
    assert!(floats_in(cv, "config.rs").is_empty());
    assert_eq!(floats_in(cv, "client/params.rs").len(), 1);
    assert_eq!(
        floats_in("pub fn g<T: Into<f64>>(t: T) {}", "x.rs").len(),
        1
    );
    assert_eq!(
        floats_in("pub fn g<T>(t: T) where T: Into<f32> {}", "x.rs").len(),
        1
    );
    assert_eq!(floats_in("pub struct S<T = f64>(pub T);", "x.rs").len(), 1);
    assert_eq!(floats_in("pub trait Tr<T: Into<f64>> { }", "x.rs").len(), 1);
    assert_eq!(floats_in("impl From<f64> for A { }", "x.rs").len(), 1);
}

/// Only code compiled in tests only is dropped: `cfg(test)` and `cfg(any(test, ..))` (and `all`), never `not(test)`.
#[test]
fn cfg_test_drops_test_only_items_and_never_not_test() {
    assert!(floats_in("#[cfg(test)] pub fn a(x: f64) {}", "x.rs").is_empty());
    assert!(
        floats_in(
            "#[cfg(any(test, feature = \"x\"))] pub fn a(x: f64) {}",
            "x.rs"
        )
        .is_empty()
    );
    assert!(floats_in("#[cfg(all(test, unix))] pub fn a(x: f64) {}", "x.rs").is_empty());
    assert_eq!(
        floats_in("#[cfg(not(test))] pub fn a(x: f64) {}", "x.rs").len(),
        1
    );
    assert_eq!(
        floats_in("#[cfg(all(not(test), unix))] pub fn a(x: f64) {}", "x.rs").len(),
        1
    );
    assert_eq!(
        floats_in("#[cfg(unix)] pub fn a(x: f64) {}", "x.rs").len(),
        1
    );
}

fn api_file() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("api")
        .join("tradesmart.txt");
    fs::read_to_string(path).unwrap()
}

#[test]
fn the_api_file_has_no_benchmark_seam_and_no_cfg_seam() {
    let api = api_file();
    assert!(api.lines().count() > 100, "the API file looks empty");
    for needle in [
        "__bench",
        "bench_api",
        "tradesmart_bench",
        "cfg(",
        "testsupport",
    ] {
        assert!(
            !api.contains(needle),
            "api/tradesmart.txt mentions {needle:?}: the seam must not be public API"
        );
    }
}
