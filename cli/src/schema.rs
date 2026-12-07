//! A small JSON Schema validator for the keywords `tools.json` uses, and only those.
//! A keyword it does not know is a violation, never a silent pass, and a test fails
//! when the catalog starts using one that is not in `KEYWORDS`.

use serde_json::Value;

/// Keywords with a validator branch in `check`.
pub const KEYWORDS: &[&str] = &[
    "additionalProperties",
    "enum",
    "format",
    "items",
    "maxItems",
    "maxLength",
    "maximum",
    "minItems",
    "minimum",
    "properties",
    "required",
    "type",
];

/// Keywords that carry no constraint.
pub const ANNOTATIONS: &[&str] = &["description"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub path: String,
    pub message: String,
}

/// Every way `value` breaks `schema`, with a `$.a.b[0]` path for each.
pub fn validate(schema: &Value, value: &Value) -> Vec<Violation> {
    let mut out = Vec::new();
    check(schema, value, "$", &mut out);
    out
}

fn bad(out: &mut Vec<Violation>, path: &str, message: String) {
    out.push(Violation { path: path.to_string(), message });
}

fn type_ok(name: &str, v: &Value) -> bool {
    match name {
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|f| f.fract() == 0.0),
        "object" => v.is_object(),
        "array" => v.is_array(),
        "null" => v.is_null(),
        _ => false,
    }
}

fn check(schema: &Value, value: &Value, path: &str, out: &mut Vec<Violation>) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    for (kw, arg) in obj {
        match kw.as_str() {
            "type" => {
                let name = arg.as_str().unwrap_or("");
                if !type_ok(name, value) {
                    bad(out, path, format!("must be of type {name}"));
                    // Later keywords assume the type; do not pile on.
                    return;
                }
            }
            "enum" => {
                let allowed = arg.as_array().map(Vec::as_slice).unwrap_or_default();
                if !allowed.contains(value) {
                    let list: Vec<String> =
                        allowed.iter().map(|a| a.as_str().map_or_else(|| a.to_string(), str::to_string)).collect();
                    bad(out, path, format!("must be one of: {}", list.join(", ")));
                }
            }
            "format" => {
                if let (Some(f), Some(s)) = (arg.as_str(), value.as_str()) {
                    if !format_ok(f, s) {
                        bad(out, path, format!("must be a valid {f}"));
                    }
                }
            }
            "maxLength" => {
                if let (Some(n), Some(s)) = (arg.as_u64(), value.as_str()) {
                    if s.chars().count() as u64 > n {
                        bad(out, path, format!("must be at most {n} characters"));
                    }
                }
            }
            "minimum" => {
                if let (Some(n), Some(x)) = (arg.as_f64(), value.as_f64()) {
                    if x < n {
                        bad(out, path, format!("must be at least {n}"));
                    }
                }
            }
            "maximum" => {
                if let (Some(n), Some(x)) = (arg.as_f64(), value.as_f64()) {
                    if x > n {
                        bad(out, path, format!("must be at most {n}"));
                    }
                }
            }
            "minItems" => {
                if let (Some(n), Some(a)) = (arg.as_u64(), value.as_array()) {
                    if (a.len() as u64) < n {
                        bad(out, path, format!("must have at least {n} item(s)"));
                    }
                }
            }
            "maxItems" => {
                if let (Some(n), Some(a)) = (arg.as_u64(), value.as_array()) {
                    if a.len() as u64 > n {
                        bad(out, path, format!("must have at most {n} item(s)"));
                    }
                }
            }
            "items" => {
                if let Some(a) = value.as_array() {
                    for (i, item) in a.iter().enumerate() {
                        check(arg, item, &format!("{path}[{i}]"), out);
                    }
                }
            }
            "required" => {
                if let (Some(names), Some(o)) = (arg.as_array(), value.as_object()) {
                    for n in names.iter().filter_map(Value::as_str) {
                        if !o.contains_key(n) {
                            bad(out, &format!("{path}.{n}"), "is required".to_string());
                        }
                    }
                }
            }
            "properties" => {
                if let (Some(props), Some(o)) = (arg.as_object(), value.as_object()) {
                    for (name, sub) in props {
                        if let Some(v) = o.get(name) {
                            check(sub, v, &format!("{path}.{name}"), out);
                        }
                    }
                }
            }
            "additionalProperties" => {
                if let Some(o) = value.as_object() {
                    let props = obj.get("properties").and_then(Value::as_object);
                    for (name, v) in o {
                        if props.is_some_and(|p| p.contains_key(name)) {
                            continue;
                        }
                        let here = format!("{path}.{name}");
                        match arg {
                            Value::Bool(false) => bad(out, &here, "is not a known property".to_string()),
                            Value::Object(_) => check(arg, v, &here, out),
                            _ => {}
                        }
                    }
                }
            }
            k if ANNOTATIONS.contains(&k) => {}
            k => bad(out, path, format!("schema keyword `{k}` is not supported by this client")),
        }
    }
}

fn format_ok(format: &str, s: &str) -> bool {
    match format {
        "uuid" => uuid_ok(s),
        "date-time" => date_time_ok(s),
        "email" => email_ok(s),
        // An unknown format is an annotation in JSON Schema.
        _ => true,
    }
}

fn uuid_ok(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// RFC 3339: `2026-12-04T10:00:00Z`, optional fraction, `Z` or `+hh:mm`.
fn date_time_ok(s: &str) -> bool {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b.get(r).is_some_and(|x| x.iter().all(u8::is_ascii_digit));
    if b.len() < 20
        || !(digits(0..4) && b[4] == b'-' && digits(5..7) && b[7] == b'-' && digits(8..10))
        || !matches!(b[10], b'T' | b't' | b' ')
        || !(digits(11..13) && b[13] == b':' && digits(14..16) && b[16] == b':' && digits(17..19))
    {
        return false;
    }
    let mut i = 19;
    if b[i] == b'.' {
        let start = i + 1;
        i = start;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    match b.get(i) {
        Some(b'Z' | b'z') => i + 1 == b.len(),
        Some(b'+' | b'-') => b.len() == i + 6 && digits(i + 1..i + 3) && b[i + 3] == b':' && digits(i + 4..i + 6),
        _ => false,
    }
}

/// What zod 4's `z.iso.datetime()` accepts (checked against zod 4.6.7): `YYYY-MM-DDTHH:MM:SS`, an
/// optional fraction of one or more digits, and an uppercase `Z`; a real calendar date, hour below
/// 24, minute and second below 60. No offset, no space or lowercase `t`, seconds not optional.
pub fn iso_utc_ok(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 20 || !date_time_ok(s) || b[10] != b'T' || b[b.len() - 1] != b'Z' {
        return false;
    }
    let n = |r: std::ops::Range<usize>| s[r].parse::<u32>().unwrap_or(99);
    let (y, mo, d, h, mi, sec) = (n(0..4), n(5..7), n(8..10), n(11..13), n(14..16), n(17..19));
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match mo {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    (1..=days).contains(&d) && h < 24 && mi < 60 && sec < 60
}

fn email_ok(s: &str) -> bool {
    match s.split_once('@') {
        Some((l, d)) => {
            !l.is_empty()
                && d.contains('.')
                && !d.starts_with('.')
                && !d.ends_with('.')
                && !d.contains('@')
                && !s.chars().any(char::is_whitespace)
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    /// Every keyword a schema in the catalog uses, skipping property names.
    fn collect(schema: &Value, out: &mut BTreeSet<String>) {
        let Some(o) = schema.as_object() else { return };
        for (k, v) in o {
            out.insert(k.clone());
            match k.as_str() {
                "properties" => v.as_object().unwrap().values().for_each(|p| collect(p, out)),
                "items" => collect(v, out),
                _ => {}
            }
        }
    }

    #[test]
    fn every_catalog_keyword_has_a_validator_branch() {
        let mut used = BTreeSet::new();
        for t in crate::catalog::tools() {
            collect(&t["inputSchema"], &mut used);
        }
        let missing: Vec<_> =
            used.iter().filter(|k| !KEYWORDS.contains(&k.as_str()) && !ANNOTATIONS.contains(&k.as_str())).collect();
        assert!(missing.is_empty(), "keywords without a validator branch: {missing:?}");
    }

    #[test]
    fn every_listed_keyword_rejects_a_bad_value() {
        // One failing case per entry of KEYWORDS: the list cannot name a branch that does nothing.
        let cases: Vec<(&str, Value, Value)> = vec![
            ("type", json!({"type": "integer"}), json!("x")),
            ("enum", json!({"enum": ["a"]}), json!("b")),
            ("format", json!({"format": "uuid"}), json!("nope")),
            ("maxLength", json!({"maxLength": 2}), json!("abc")),
            ("minimum", json!({"minimum": 1}), json!(0)),
            ("maximum", json!({"maximum": 1}), json!(2)),
            ("minItems", json!({"minItems": 1}), json!([])),
            ("maxItems", json!({"maxItems": 1}), json!([1, 2])),
            ("items", json!({"items": {"type": "string"}}), json!([1])),
            ("required", json!({"required": ["a"]}), json!({})),
            ("properties", json!({"properties": {"a": {"type": "string"}}}), json!({"a": 1})),
            ("additionalProperties", json!({"additionalProperties": false}), json!({"a": 1})),
        ];
        let covered: BTreeSet<&str> = cases.iter().map(|c| c.0).collect();
        assert_eq!(covered, KEYWORDS.iter().copied().collect::<BTreeSet<_>>());
        for (kw, schema, bad_value) in cases {
            assert!(!validate(&schema, &bad_value).is_empty(), "{kw} did not reject");
        }
    }

    #[test]
    fn unknown_keyword_fails_closed() {
        let v = validate(&json!({"pattern": "^a$"}), &json!("a"));
        assert_eq!(v.len(), 1);
        assert!(v[0].message.contains("pattern"));
    }

    #[test]
    fn paths_point_at_the_offending_value() {
        let schema = crate::catalog::tool("create_order").unwrap()["inputSchema"].clone();
        let v = validate(
            &schema,
            &json!({"lines": [{"product": "ULSD", "quantity": "5"}, {"quantity": 1}], "urgency": "now"}),
        );
        let paths: Vec<&str> = v.iter().map(|x| x.path.as_str()).collect();
        assert!(paths.contains(&"$.lines[0].quantity"), "{paths:?}");
        assert!(paths.contains(&"$.lines[1].product"), "{paths:?}");
        assert!(paths.contains(&"$.urgency"), "{paths:?}");
    }

    #[test]
    fn formats() {
        assert!(uuid_ok("123e4567-e89b-12d3-a456-426614174000"));
        assert!(!uuid_ok("123e4567e89b12d3a456426614174000"));
        assert!(date_time_ok("2026-12-04T10:00:00Z"));
        assert!(date_time_ok("2026-12-04T10:00:00.5+02:00"));
        assert!(!date_time_ok("2026-12-04"));
        assert!(!date_time_ok("2026-12-04T10:00:00"));
        assert!(email_ok("a@b.co"));
        assert!(!email_ok("a@b@c.d"));
    }

    #[test]
    fn iso_utc_matches_what_zod_accepts() {
        // Each verdict was taken from zod 4.6.7 `z.iso.datetime().safeParse` (backend/node_modules).
        for (s, want) in [
            ("2026-12-01T00:00:00Z", true),
            ("2026-12-01T00:00:00.5Z", true),
            ("2026-12-01T00:00:00.123456789Z", true),
            ("2024-02-29T00:00:00Z", true),
            ("2026-12-01T00:00Z", false),
            ("2026-12-01T00:00:00+00:00", false),
            ("2026-12-01T00:00:00+02:00", false),
            ("2026-12-01 00:00:00Z", false),
            ("2026-12-01t00:00:00Z", false),
            ("2026-12-01T00:00:00z", false),
            ("2026-12-01T00:00:00", false),
            ("2026-12-01", false),
            ("2026-13-01T00:00:00Z", false),
            ("2026-02-30T00:00:00Z", false),
            ("2025-02-29T00:00:00Z", false),
            ("2100-02-29T00:00:00Z", false),
            ("2000-02-29T00:00:00Z", true),
            ("2026-04-31T00:00:00Z", false),
            ("2026-12-01T24:00:00Z", false),
            ("2026-12-01T00:00:60Z", false),
            ("2026-12-01T00:00:00.Z", false),
        ] {
            assert_eq!(iso_utc_ok(s), want, "{s}");
        }
    }

    #[test]
    fn integer_accepts_whole_floats_only() {
        let s = json!({"type": "integer"});
        assert!(validate(&s, &json!(3)).is_empty());
        assert!(validate(&s, &json!(3.0)).is_empty());
        assert!(!validate(&s, &json!(3.5)).is_empty());
    }
}
