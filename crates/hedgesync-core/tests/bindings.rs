//! The binding parser against fixtures generated from the Obsidian plugin's
//! TypeScript code, before the plugin moved onto this crate.

use hedgesync_core::note_ref::{resolve_binding, split_frontmatter, BindingError};
use serde_json::Value;

fn fixtures() -> Value {
    serde_json::from_str(include_str!("fixtures/bindings.json")).unwrap()
}

#[test]
fn bindings_match_the_plugin() {
    let mut failures = Vec::new();
    for case in fixtures()["cases"].as_array().unwrap() {
        let value = &case["value"];
        let server = case["defaultServer"].as_str().unwrap();
        let got = resolve_binding(Some(value), server);
        // The fixtures call the plugin's resolveReferenceValue directly; the
        // plugin's caller turns null and blank strings into "missing" first,
        // which resolve_binding does itself.
        let blank = value.is_null() || value.as_str().is_some_and(|s| s.trim().is_empty());
        let ok = match (&case["expected"]["ok"], &got) {
            _ if blank => got == Err(BindingError::Missing),
            (Value::Object(e), Ok(r)) => {
                e["serverUrl"] == r.server_url.as_str()
                    && e["noteId"] == r.note_id.as_str()
                    && e["url"] == r.url().as_str()
            }
            (Value::Null, Err(_)) => true,
            _ => false,
        };
        if !ok {
            failures.push(format!("{value} on {server:?}: expected {}, got {got:?}", case["expected"]));
        }
    }
    assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn frontmatter_splits_match_the_plugin() {
    for case in fixtures()["splits"].as_array().unwrap() {
        let markdown = case["markdown"].as_str().unwrap();
        let (block, body) = split_frontmatter(markdown);
        assert_eq!(block, case["expected"]["frontmatterBlock"].as_str(), "{markdown:?}");
        assert_eq!(body, case["expected"]["body"].as_str().unwrap(), "{markdown:?}");
    }
}

#[test]
fn absent_property_is_missing() {
    assert_eq!(resolve_binding(None, "https://md.example").unwrap_err().code(), "missing-link-property");
}
