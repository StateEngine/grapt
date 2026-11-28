//! Token-level check of the zero-site policy and its recorded baseline.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;

use syn::ext::IdentExt;
use syn::parse::{discouraged::Speculative, ParseStream};

use super::{bounded_diagnostic, inventory, read_bounded, workspace_root, MAX_FILE_BYTES};

const RATCHET: &str = "crates/grapt-types/tests/include-ratchet.json";

struct IncludeTokenScan {
    count: usize,
}

#[derive(Clone, Copy)]
enum ImportPrefix {
    Bare,
    Absolute,
    Standard,
    StandardInclude,
    Other,
}

impl ImportPrefix {
    fn descend(self, name: Option<&str>) -> Self {
        match (self, name) {
            (Self::Bare | Self::Absolute, Some("std" | "core")) => Self::Standard,
            (Self::Standard | Self::StandardInclude, Some("include")) => Self::StandardInclude,
            (Self::Standard | Self::StandardInclude, _) => Self::Standard,
            _ => Self::Other,
        }
    }

    fn imports_include(self, name: Option<&str>) -> bool {
        // A bare import can resolve to the macro through the prelude.
        matches!(
            (self, name),
            (
                Self::Bare | Self::Standard | Self::StandardInclude,
                Some("include")
            ) | (Self::StandardInclude, Some("self"))
        )
    }
}

fn scan_use_tree(
    input: ParseStream<'_>,
    prefix: ImportPrefix,
    found: &mut bool,
) -> syn::Result<()> {
    let prefix = if input.parse::<Option<syn::Token![::]>>()?.is_some() {
        ImportPrefix::Absolute
    } else {
        prefix
    };
    if input.peek(syn::token::Brace) {
        let group;
        syn::braced!(group in input);
        while !group.is_empty() {
            scan_use_tree(&group, prefix, found)?;
            if !group.is_empty() {
                let _comma: syn::Token![,] = group.parse()?;
            }
        }
        return Ok(());
    }
    if input.parse::<Option<syn::Token![*]>>()?.is_some() {
        return Ok(());
    }

    let dynamic = input.parse::<Option<syn::Token![$]>>()?.is_some();
    let name = input.call(syn::Ident::parse_any)?.unraw().to_string();
    let name = (!dynamic).then_some(name.as_str());
    if input.parse::<Option<syn::Token![::]>>()?.is_some() {
        return scan_use_tree(input, prefix.descend(name), found);
    }

    *found |= prefix.imports_include(name);
    if input.parse::<Option<syn::Token![as]>>()?.is_some()
        && input.parse::<Option<syn::Token![_]>>()?.is_none()
    {
        let _dollar: Option<syn::Token![$]> = input.parse()?;
        let _alias = input.call(syn::Ident::parse_any)?;
    }
    Ok(())
}

fn scan_use_item(input: ParseStream<'_>, found: &mut bool) -> syn::Result<()> {
    let _use: syn::Token![use] = input.parse()?;
    scan_use_tree(input, ImportPrefix::Bare, found)?;
    let _semicolon: syn::Token![;] = input.parse()?;
    Ok(())
}

impl syn::parse::Parse for IncludeTokenScan {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut count = 0usize;
        let mut prev_was_include = false;
        while !input.is_empty() {
            if input.peek(syn::Token![use]) {
                let fork = input.fork();
                let mut found = false;
                let parsed = scan_use_item(&fork, &mut found);
                // A macro template can contain tokens that are not part of a
                // complete use item yet. Keep the imports already witnessed.
                count = count.saturating_add(usize::from(found));
                if parsed.is_ok() {
                    input.advance_to(&fork);
                    prev_was_include = false;
                    continue;
                }
            }
            if prev_was_include && input.peek(syn::Token![!]) {
                let _bang: syn::Token![!] = input.parse()?;
                if input.peek(syn::token::Paren)
                    || input.peek(syn::token::Bracket)
                    || input.peek(syn::token::Brace)
                {
                    count = count.saturating_add(1);
                }
                prev_was_include = false;
                continue;
            }
            if input.peek(syn::token::Paren) {
                let inner;
                syn::parenthesized!(inner in input);
                count = count.saturating_add(inner.parse::<Self>()?.count);
                prev_was_include = false;
            } else if input.peek(syn::token::Bracket) {
                let inner;
                syn::bracketed!(inner in input);
                count = count.saturating_add(inner.parse::<Self>()?.count);
                prev_was_include = false;
            } else if input.peek(syn::token::Brace) {
                let inner;
                syn::braced!(inner in input);
                count = count.saturating_add(inner.parse::<Self>()?.count);
                prev_was_include = false;
            } else if let Ok(ident) = input.parse::<syn::Ident>() {
                prev_was_include = ident.unraw() == "include";
            } else {
                input.step(|cursor| match cursor.token_tree() {
                    Some((_, next)) => Ok(((), next)),
                    None => Err(cursor.error("unexpected end of token stream")),
                })?;
                prev_was_include = false;
            }
        }
        Ok(Self { count })
    }
}

fn scan_includes(files: &BTreeMap<String, Vec<u8>>) -> Result<BTreeMap<String, usize>, String> {
    let mut found = BTreeMap::new();
    for (path, bytes) in files {
        let src = std::str::from_utf8(bytes)
            .map_err(|_| format!("{path}: Rust file is not valid UTF-8"))?;
        let scan: IncludeTokenScan = syn::parse_str(src)
            .map_err(|error| format!("{path}: failed to tokenize Rust source: {error}"))?;
        if scan.count > 0 {
            found.insert(path.clone(), scan.count);
        }
    }
    Ok(found)
}

fn ensure_ratchet_empty(root: &Path) -> Result<(), String> {
    let bytes = read_bounded(&root.join(RATCHET), MAX_FILE_BYTES)?;
    let document: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("{RATCHET}: {error}"))?;
    let carriers = document["carriers"]
        .as_object()
        .ok_or_else(|| format!("{RATCHET}: carriers must be an object"))?;
    if !carriers.is_empty() {
        return Err(format!(
            "{RATCHET}: carriers must remain empty; zero include!() sites are permitted in workspace Rust files"
        ));
    }
    Ok(())
}

#[test]
fn workspace_contains_no_direct_include_sites() -> Result<(), Box<dyn Error>> {
    let root = workspace_root();
    ensure_ratchet_empty(&root)?;
    let inventory = inventory(&root)?;
    let found = scan_includes(&inventory.files)?;
    if found.is_empty() {
        return Ok(());
    }
    let problems: Vec<String> = found
        .into_iter()
        .map(|(carrier, count)| {
            format!("{carrier}: {count} include!() invocation(s) or imports; use a submodule with a real interface")
        })
        .collect();
    Err(bounded_diagnostic(
        "include! ban: ",
        &problems.iter().map(String::as_str).collect::<Vec<_>>(),
    )?
    .into())
}

#[test]
fn token_scanner_catches_includes_across_lifetimes_unicode_escapes_and_groups(
) -> Result<(), Box<dyn Error>> {
    // A real invocation in an integration test is counted, while comments and
    // strings in source files do not contribute a site.
    let mut files = BTreeMap::new();
    files.insert(
        "crates/example/src/clean.rs".to_owned(),
        b"// include!(\"ignored.rs\");\nconst S: &str = \"include!(\\\"ignored.rs\\\");\";\nfn f() { let _ = ['\\u{a________________}', '\"']; }\n".to_vec(),
    );
    files.insert(
        "crates/example/tests/suite.rs".to_owned(),
        b"include!(\"helper.rs\");\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&files)?,
        BTreeMap::from([("crates/example/tests/suite.rs".to_owned(), 1)])
    );

    // Two lifetimes on one line cannot hide include!().
    let mut same_line_lifetimes = BTreeMap::new();
    same_line_lifetimes.insert(
        "crates/example/src/lib.rs".to_owned(),
        b"fn f<'a>() { include!(\"part.rs\"); let _: &'a str = \"\"; }\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&same_line_lifetimes)?.get("crates/example/src/lib.rs"),
        Some(&1)
    );

    // Long Unicode escape followed by quote char literal cannot hide include!().
    let mut unicode_escape = BTreeMap::new();
    unicode_escape.insert(
        "crates/example/src/lib.rs".to_owned(),
        b"fn f() { let _ = ['\\u{a________________}','\"']; include!(\"part.rs\"); }\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&unicode_escape)?.get("crates/example/src/lib.rs"),
        Some(&1)
    );

    // Macro definitions and nested groups are also traversed.
    let mut inside_macro = BTreeMap::new();
    inside_macro.insert(
        "crates/example/src/lib.rs".to_owned(),
        b"macro_rules! m { () => { include!(\"part.rs\"); }; }\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&inside_macro)?.get("crates/example/src/lib.rs"),
        Some(&1)
    );

    // Raw identifier `r#include!` is also caught.
    let mut raw_ident = BTreeMap::new();
    raw_ident.insert(
        "scripts/example.rs".to_owned(),
        b"r#include!(\"part.rs\");\n".to_vec(),
    );
    assert_eq!(
        scan_includes(&raw_ident)?.get("scripts/example.rs"),
        Some(&1)
    );
    Ok(())
}

#[test]
fn token_scanner_catches_imported_include() -> Result<(), Box<dyn Error>> {
    let path = "crates/example/tests/suite.rs";
    for source in [
        b"use std::include as stitch; stitch!(\"part.rs\");".as_slice(),
        b"pub use ::core::{r#include as stitch};",
        b"use {::std::include as stitch};",
        b"mod nested { use std::include::{self as stitch}; }",
        b"pub use std::include;",
        b"use include as stitch;",
    ] {
        let sources = BTreeMap::from([(path.to_owned(), source.to_vec())]);
        assert_eq!(
            scan_includes(&sources)?,
            BTreeMap::from([(path.to_owned(), 1)]),
            "source: {}",
            std::str::from_utf8(source)?
        );
    }

    let other_uses = BTreeMap::from([(
        path.to_owned(),
        b"// use std::include as stitch;
const S: &str = \"use std::include as stitch;\";
use crate::include::Nested;
fn pointer() { let _ = include as fn(); }"
            .to_vec(),
    )]);
    assert!(scan_includes(&other_uses)?.is_empty());
    Ok(())
}

#[test]
fn token_scanner_catches_a_metavariable_include_alias() -> Result<(), Box<dyn Error>> {
    let path = "crates/example/tests/macro.rs";
    let files = BTreeMap::from([(
        path.to_owned(),
        br#"macro_rules! load {
            ($alias:ident) => {
                use core::include as $alias;
                $alias!("part.rs");
            };
        }
        macro_rules! load_with_imports {
            ($alias:ident, $item:ident $(, $more:ident)*) => {
                use core::{$item, include as $alias $(, $more)*};
                $alias!("part.rs");
            };
        }"#
        .to_vec(),
    )]);
    assert_eq!(
        scan_includes(&files)?,
        BTreeMap::from([(path.to_owned(), 2)])
    );
    Ok(())
}

#[test]
fn token_scanner_accepts_local_include_imports() -> Result<(), Box<dyn Error>> {
    let files = BTreeMap::from([(
        "crates/example/src/local.rs".to_owned(),
        b"use super::include;
use crate::helper::include as helper_include;
use self::helper::include as self_include;
use crate::helper::core::{include as local_core_include};
use ::include as dependency;"
            .to_vec(),
    )]);
    assert_eq!(scan_includes(&files)?, BTreeMap::new());
    Ok(())
}
