//! Tool arguments to an HTTP request, per `conventions.operations` in the catalog:
//! input properties named like a path parameter fill the path; on GET the rest are
//! query parameters; on writes the rest form the JSON body; `confirmToken` is never sent.

use crate::exec::{ErrorKind, ExecError};
use serde_json::{Map, Value};

/// Everything needed to send one request. Holds no credential.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRequest {
    pub method: String,
    /// Full URL, query string included.
    pub url: String,
    pub body: Option<Value>,
    /// Set on every non-GET request.
    pub idempotency_key: Option<String>,
}

impl PreparedRequest {
    /// The request as it would go out, with the key shown as `[REDACTED]`.
    pub fn describe(&self) -> Value {
        let mut headers = Map::new();
        headers.insert("X-API-Key".into(), "[REDACTED]".into());
        headers.insert("Accept".into(), "application/json".into());
        if self.body.is_some() {
            headers.insert("Content-Type".into(), "application/json".into());
        }
        if let Some(k) = &self.idempotency_key {
            headers.insert("Idempotency-Key".into(), k.clone().into());
        }
        let mut out = Map::new();
        out.insert("method".into(), self.method.clone().into());
        out.insert("url".into(), self.url.clone().into());
        out.insert("headers".into(), headers.into());
        if let Some(b) = &self.body {
            out.insert("body".into(), b.clone());
        }
        Value::Object(out)
    }
}

fn usage(message: impl Into<String>) -> ExecError {
    ExecError::local(ErrorKind::Usage, "USAGE", message)
}

/// 16-200 characters of `[A-Za-z0-9_-]`.
pub fn validate_idempotency_key(k: &str) -> Result<(), ExecError> {
    let ok = (16..=200).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(usage("the idempotency key must be 16-200 characters of A-Z a-z 0-9 _ -"))
    }
}

/// 32 random hex characters.
pub fn new_idempotency_key() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the OS random source");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn scalar_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Fill the `{name}` placeholders of `template` from `args`; returns the path and the names used.
fn fill_path<'t>(template: &'t str, args: &Map<String, Value>) -> Result<(String, Vec<&'t str>), ExecError> {
    let mut path = String::new();
    let mut used: Vec<&str> = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let close = rest[open..].find('}').map(|i| open + i).unwrap_or(rest.len() - 1);
        let name = &rest[open + 1..close];
        let value = args.get(name).and_then(scalar_text).ok_or_else(|| usage(format!("{name} is required")))?;
        path.push_str(&rest[..open]);
        path.push_str(&percent_encode(&value));
        used.push(name);
        rest = &rest[close + 1..];
    }
    path.push_str(rest);
    Ok((path, used))
}

fn path_names(template: &str) -> Vec<&str> {
    template.split('{').skip(1).filter_map(|s| s.split_once('}').map(|x| x.0)).collect()
}

/// A tool's write is its last operation; a confirm tool reads first (`operations[0]`).
fn write_op(tool: &Value) -> &Value {
    let n = tool["operations"].as_array().map_or(1, Vec::len);
    &tool["operations"][n.saturating_sub(1)]
}

/// The preview read of a confirm tool: `operations[0]`, a GET, with its own path parameters only
/// and no query string, so no argument of the write reaches the read.
pub fn build_preview(tool: &Value, args: &Value, api_url: &str) -> Result<PreparedRequest, ExecError> {
    let op = &tool["operations"][0];
    if op["method"] != "GET" {
        return Err(ExecError::local(ErrorKind::Other, "BAD_CATALOG", "a confirm tool must read with a GET first"));
    }
    let empty = Map::new();
    let (path, _) = fill_path(op["path"].as_str().unwrap_or("/"), args.as_object().unwrap_or(&empty))?;
    let url = format!("{}{}", api_url.trim_end_matches('/'), path);
    Ok(PreparedRequest { method: "GET".into(), url, body: None, idempotency_key: None })
}

/// The write's path parameters that the preview read does not have (`bidId` of `accept_bid`),
/// as `(name, value)`: they name the row the write acts on.
pub fn selected_params(tool: &Value, args: &Value) -> Vec<(String, String)> {
    let read = path_names(tool["operations"][0]["path"].as_str().unwrap_or(""));
    path_names(write_op(tool)["path"].as_str().unwrap_or(""))
        .into_iter()
        .filter(|n| !read.contains(n))
        .filter_map(|n| Some((n.to_string(), scalar_text(&args[n])?)))
        .collect()
}

/// Build the write request for `tool` (its last operation). `args` is already validated against
/// the input schema.
pub fn build(
    tool: &Value,
    args: &Value,
    api_url: &str,
    idempotency_key: Option<&str>,
) -> Result<PreparedRequest, ExecError> {
    let op = write_op(tool);
    let method = op["method"].as_str().unwrap_or("GET").to_string();
    let template = op["path"].as_str().unwrap_or("/");
    let empty = Map::new();
    let args = args.as_object().unwrap_or(&empty);
    let (path, used) = fill_path(template, args)?;

    let others = args.iter().filter(|(k, _)| k.as_str() != "confirmToken" && !used.contains(&k.as_str()));
    let mut url = format!("{}{}", api_url.trim_end_matches('/'), path);
    let mut body = None;
    let mut key = None;
    if method == "GET" {
        let mut pairs = Vec::new();
        for (k, v) in others {
            let items: Vec<&Value> = v.as_array().map_or_else(|| vec![v], |a| a.iter().collect());
            for item in items {
                let text =
                    scalar_text(item).ok_or_else(|| usage(format!("{k} cannot be sent as a query parameter")))?;
                pairs.push(format!("{}={}", percent_encode(k), percent_encode(&text)));
            }
        }
        if !pairs.is_empty() {
            url.push('?');
            url.push_str(&pairs.join("&"));
        }
    } else {
        body = Some(Value::Object(others.map(|(k, v)| (k.clone(), v.clone())).collect()));
        key = Some(match idempotency_key {
            Some(k) => {
                validate_idempotency_key(k)?;
                k.to_string()
            }
            None => new_idempotency_key(),
        });
    }
    Ok(PreparedRequest { method, url, body, idempotency_key: key })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::tool;
    use serde_json::json;

    #[test]
    fn get_puts_path_params_in_the_path_and_the_rest_in_the_query() {
        let r =
            build(tool("get_order").unwrap(), &json!({"id": "a b", "role": "carrier"}), "http://x/v1/public/", None)
                .unwrap();
        assert_eq!(r.url, "http://x/v1/public/orders/a%20b?role=carrier");
        assert!(r.body.is_none() && r.idempotency_key.is_none());
    }

    #[test]
    fn post_sends_a_body_and_a_key_and_drops_confirm_token() {
        let r = build(
            tool("create_order").unwrap(),
            &json!({"lines": [], "confirmToken": "t"}),
            "http://x",
            Some("abcdefghijklmnop"),
        )
        .unwrap();
        assert_eq!(r.method, "POST");
        assert_eq!(r.body, Some(json!({"lines": []})));
        assert_eq!(r.idempotency_key.as_deref(), Some("abcdefghijklmnop"));
    }

    #[test]
    fn a_confirm_tool_reads_with_path_params_only_and_writes_with_the_rest() {
        let t = tool("cancel_order").unwrap();
        let args = json!({"id": "a", "reason": "dup", "confirmToken": "tok"});
        let read = build_preview(t, &args, "http://x/v1/public").unwrap();
        assert_eq!((read.method.as_str(), read.url.as_str()), ("GET", "http://x/v1/public/orders/a"));
        assert!(read.body.is_none() && read.idempotency_key.is_none());
        let write = build(t, &args, "http://x/v1/public", Some("abcdefghijklmnop")).unwrap();
        assert_eq!((write.method.as_str(), write.url.as_str()), ("POST", "http://x/v1/public/orders/a/cancel"));
        assert_eq!(write.body, Some(json!({"reason": "dup"})));
        assert!(!write.describe().to_string().contains("tok"));
    }

    #[test]
    fn the_extra_write_path_param_names_the_selected_row() {
        let args = json!({"id": "o", "bidId": "b"});
        let t = tool("accept_bid").unwrap();
        assert_eq!(selected_params(t, &args), vec![("bidId".to_string(), "b".to_string())]);
        assert_eq!(build_preview(t, &args, "http://x").unwrap().url, "http://x/orders/o/bids");
        let write = build(t, &args, "http://x", Some("abcdefghijklmnop")).unwrap();
        assert_eq!(write.url, "http://x/orders/o/bids/b/accept");
        assert!(selected_params(tool("cancel_order").unwrap(), &json!({"id": "o"})).is_empty());
    }

    #[test]
    fn a_preview_must_be_a_get() {
        let t = json!({"operations": [{"method": "POST", "path": "/x"}, {"method": "POST", "path": "/x/go"}]});
        assert_eq!(build_preview(&t, &json!({}), "http://x").unwrap_err().code, "BAD_CATALOG");
    }

    #[test]
    fn idempotency_key_rules() {
        assert!(validate_idempotency_key("abcdefghijklmnop").is_ok());
        assert!(validate_idempotency_key("short").is_err());
        assert!(validate_idempotency_key(&"a".repeat(201)).is_err());
        assert!(validate_idempotency_key("abcdefghijklmno!").is_err());
        let k = new_idempotency_key();
        assert!(validate_idempotency_key(&k).is_ok());
        assert_ne!(k, new_idempotency_key());
    }

    #[test]
    fn describe_never_carries_a_key() {
        let r = PreparedRequest {
            method: "POST".into(),
            url: "u".into(),
            body: Some(json!({})),
            idempotency_key: Some("k".into()),
        };
        assert_eq!(r.describe()["headers"]["X-API-Key"], "[REDACTED]");
    }
}
