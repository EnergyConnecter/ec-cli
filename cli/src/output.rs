//! What the bin prints: tables with control characters stripped, JSON, JSON Lines
//! and the error JSON. API text only reaches a terminal through `clean`.

use ec_core::ExecError;
use serde_json::{json, Value};
use std::fmt::Write as _;

pub use ec_core::text::{clean, clean_lines};

fn path<'a>(v: &'a Value, dotted: &str) -> &'a Value {
    dotted.split('.').fold(v, |acc, k| &acc[k])
}

pub fn cell(v: &Value) -> String {
    match v {
        Value::Null => "-".to_string(),
        Value::String(s) => clean(s),
        Value::Number(_) | Value::Bool(_) => v.to_string(),
        _ => clean(&v.to_string()),
    }
}

/// Columns padded to the widest cell. The header row only when `header`.
pub fn table(items: &[Value], cols: &[&str], header: bool) -> String {
    let mut rows: Vec<Vec<String>> = Vec::new();
    if header {
        rows.push(cols.iter().map(|c| clean(c.rsplit('.').next().unwrap_or(c))).collect());
    }
    rows.extend(items.iter().map(|it| cols.iter().map(|c| cell(path(it, c))).collect()));
    let widths: Vec<usize> =
        (0..cols.len()).map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0)).collect();
    let mut out = String::new();
    for r in rows {
        let line: Vec<String> =
            r.iter().zip(&widths).map(|(c, w)| format!("{c}{}", " ".repeat(w - c.chars().count()))).collect();
        let _ = writeln!(out, "{}", line.join("  ").trim_end());
    }
    out
}

/// The rows with a `pricing` property added, for tables that have a `pricing` column: a bid's
/// `productPricing` (per-product lines), shown next to `rate`: with a rate and lines, both show; with
/// no rate, the lines stand alone; with neither, `-`. `--json` never goes through here, so it keeps
/// the API's own rows.
pub fn with_pricing(items: &[Value], cols: &[&str]) -> Vec<Value> {
    if !cols.contains(&"pricing") {
        return items.to_vec();
    }
    items
        .iter()
        .map(|it| {
            let mut it = it.clone();
            let pricing = it["productPricing"].clone();
            if let Some(o) = it.as_object_mut() {
                o.insert("pricing".into(), pricing);
            }
            it
        })
        .collect()
}

/// `table` with a first column that holds `*` on the rows whose `id` is `selected`.
pub fn marked_table(items: &[Value], cols: &[&str], selected: Option<&str>) -> String {
    table(items, cols, true)
        .lines()
        .enumerate()
        .map(|(i, line)| {
            let hit = i > 0 && selected.is_some() && items[i - 1]["id"].as_str() == selected;
            format!("{} {line}\n", if hit { '*' } else { ' ' })
        })
        .collect()
}

/// A single record: one `key  value` line per top-level property.
pub fn record(v: &Value) -> String {
    let Some(o) = v.as_object() else {
        return format!("{}\n", cell(v));
    };
    let w = o.keys().map(|k| k.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for (k, val) in o {
        let _ = writeln!(out, "{}{}  {}", clean(k), " ".repeat(w - k.chars().count()), cell(val));
    }
    out
}

/// `ec auth status`: the `/me` data.
pub fn whoami(d: &Value) -> String {
    let roles: Vec<String> = d["company"]["roles"].as_array().map_or_else(Vec::new, |a| a.iter().map(cell).collect());
    let scopes: Vec<String> =
        d["credential"]["scopes"].as_array().map_or_else(Vec::new, |a| a.iter().map(cell).collect());
    let mut out = String::new();
    let _ = writeln!(out, "company  {}", cell(&d["company"]["name"]));
    let _ = writeln!(out, "roles    {}", roles.join(", "));
    let _ = writeln!(out, "key      {}", cell(&d["credential"]["keyPrefix"]));
    let _ = writeln!(out, "scopes   {}", scopes.join(", "));
    let _ = writeln!(out, "sandbox  {}", cell(&d["credential"]["sandbox"]));
    out
}

pub fn error_json(e: &ExecError) -> Value {
    let mut inner = json!({
        "status": e.status,
        "code": clean(&e.code),
        "message": clean_lines(&e.message),
    });
    if let Some(r) = &e.reset_at {
        inner["resetAt"] = clean(r).into();
    }
    json!({ "error": inner })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_re_exported_clean_strips_and_table_cells_go_through_it() {
        assert_eq!(clean("a\u{202E}b\u{1b}c"), "abc");
        let t = table(&[json!({"id": "x\u{202E}evil\u{2067}"})], &["id"], false);
        assert_eq!(t, "xevil\n");
    }

    #[test]
    fn table_has_no_control_bytes_but_newline() {
        let items = vec![json!({"id": "x\u{1b}[2J\u{9b}y", "n": "line1\nline2\r"})];
        let t = table(&items, &["id", "n"], true);
        for ch in t.chars() {
            assert!(ch == '\n' || !ch.is_control(), "control char {:?} in {t:?}", ch);
        }
        assert_eq!(t.lines().count(), 2);
    }

    #[test]
    fn pricing_shows_the_product_lines_beside_the_rate_whenever_there_are_any() {
        let items = vec![
            json!({"id": "a", "rate": 2.1, "productPricing": [{"p": 1}]}),
            json!({"id": "b", "rate": null, "productPricing": [{"p": 2}]}),
            json!({"id": "c", "rate": 2.2, "productPricing": null}),
        ];
        let rows = with_pricing(&items, &["id", "pricing"]);
        assert_eq!(rows[0]["pricing"], json!([{"p": 1}]));
        assert_eq!(rows[1]["pricing"], json!([{"p": 2}]));
        assert!(rows[2]["pricing"].is_null());
        assert_eq!(table(&rows, &["id", "pricing"], false), "a  [{\"p\":1}]\nb  [{\"p\":2}]\nc  -\n");
        // No pricing column: the rows are untouched.
        assert_eq!(with_pricing(&items, &["id"]), items);
    }

    #[test]
    fn marked_table_stars_only_the_selected_row() {
        let items = vec![json!({"id": "a", "n": 1}), json!({"id": "b", "n": 2})];
        assert_eq!(marked_table(&items, &["id", "n"], Some("b")), "  id  n\n  a   1\n* b   2\n");
        assert_eq!(marked_table(&items, &["id", "n"], None), "  id  n\n  a   1\n  b   2\n");
    }

    #[test]
    fn nested_columns_and_nulls() {
        let items = vec![json!({"a": {"b": 1}, "c": null})];
        let t = table(&items, &["a.b", "c"], true);
        assert_eq!(t, "b  c\n1  -\n");
    }
}
