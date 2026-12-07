//! The library entry points: `prepare` and `execute`. The bin only maps `ExecError`
//! to an exit code; `ec mcp` (EC-4304) calls these by tool name with no clap tree.

use crate::catalog;
use crate::client;
use crate::confirm;
use crate::request::{self, PreparedRequest};
use crate::schema;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Bad arguments, local validation, or an API 400 or 422.
    Usage,
    /// No credential, or an API 401 or 403.
    Auth,
    NotFound,
    RateLimited,
    Conflict,
    Transport,
    Other,
    /// A confirm tool previewed and wrote nothing: no token, a refused token, or an answer of no.
    /// The bin exits 8; `execute` itself returns `ToolOutput::Preview`, not this.
    NotConfirmed,
}

#[derive(Debug, Clone)]
pub struct ExecError {
    pub status: Option<u16>,
    pub code: String,
    pub message: String,
    /// `resetAt` of a quota 429, as the API sent it.
    pub reset_at: Option<String>,
    pub kind: ErrorKind,
}

impl ExecError {
    pub fn local(kind: ErrorKind, code: &str, message: impl Into<String>) -> Self {
        ExecError { status: None, code: code.to_string(), message: message.into(), reset_at: None, kind }
    }
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ExecError {}

#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub connect: Duration,
    pub read: Duration,
    pub total: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts { connect: Duration::from_secs(10), read: Duration::from_secs(30), total: Duration::from_secs(60) }
    }
}

/// Per-call context. `api_key` may be `None` for `prepare`.
#[derive(Clone)]
pub struct Ctx {
    /// Base URL including `/v1/public`, already checked by `credentials::check_api_url`.
    pub api_url: String,
    pub api_key: Option<String>,
    /// Used for a write instead of a random key; the same key for every retry.
    pub idempotency_key: Option<String>,
    pub timeouts: Timeouts,
    /// Injected so a test never waits.
    pub sleeper: Arc<dyn Fn(Duration) + Send + Sync>,
    /// Unix seconds. Injected so a test can reach a token's expiry without waiting.
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// Unix seconds on the `now` clock; `None` (the CLI) means no limit. One call's whole budget:
    /// `client::send` stops before an attempt or a retry wait that would pass it, so a confirm
    /// tool's two sends share it. Whole-second granularity (up to about 1 s over or under), and a
    /// wall-clock step (NTP, laptop sleep) moves the deadline. Both give a `DEADLINE` or `TRANSPORT`
    /// error that carries a hint, never a second write.
    pub deadline: Option<u64>,
}

impl Ctx {
    pub fn new(api_url: impl Into<String>, api_key: Option<String>) -> Self {
        Ctx {
            api_url: api_url.into(),
            api_key,
            idempotency_key: None,
            timeouts: Timeouts::default(),
            sleeper: Arc::new(std::thread::sleep),
            now: Arc::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())),
            deadline: None,
        }
    }
}

#[derive(Debug)]
pub enum ToolOutput {
    /// `{"untrusted_data": ...}`: the normalized page or the single record.
    Json(Value),
    /// The file bytes of a PDF tool.
    Bytes(Vec<u8>),
    /// A confirm tool that wrote nothing: `{"untrusted_data", "selected"?, "confirmToken",
    /// "expiresAt", "refused"?: "expired" | "mismatch" | "malformed" | "changed"}`.
    Preview(Value),
}

fn find_tool(tool: &str) -> Result<&'static Value, ExecError> {
    catalog::tool(tool)
        .ok_or_else(|| ExecError::local(ErrorKind::Usage, "UNKNOWN_TOOL", format!("unknown tool {tool}")))
}

/// Properties the server parses with zod's `z.iso.datetime()`, which is stricter than the catalog's
/// `date-time` format: UTC `Z` only, seconds required, `T` separator. (`mark_invoice_paid.paidAt`,
/// `backend/src/modules/invoices/invoices.schema.ts`.) Rejected here, before a token is minted.
const ISO_UTC_ONLY: &[(&str, &str)] = &[("mark_invoice_paid", "paidAt")];

fn check_args(t: &Value, args: &Value) -> Result<(), ExecError> {
    let mut lines: Vec<String> =
        schema::validate(&t["inputSchema"], args).iter().map(|v| format!("{} {}", v.path, v.message)).collect();
    for (tool, prop) in ISO_UTC_ONLY {
        let bad = t["name"] == *tool && args[prop].as_str().is_some_and(|s| !schema::iso_utc_ok(s));
        if bad && !lines.iter().any(|l| l.starts_with(&format!("$.{prop} "))) {
            lines.push(format!("$.{prop} must be a UTC time like 2026-12-01T00:00:00Z (Z only, no offset)"));
        }
    }
    if lines.is_empty() {
        return Ok(());
    }
    Err(ExecError::local(ErrorKind::Usage, "VALIDATION", lines.join("\n")))
}

/// Validate the arguments against the tool's input schema, then build the request: the tool's
/// write (its last operation). A confirm tool given a `confirmToken` is keyed by the token, even
/// over `ctx.idempotency_key`: that is what makes one token one action. It only builds: it sends
/// nothing and checks no token, which is what `--dry-run` wants. Only `execute` sends a confirm tool.
pub fn prepare(tool: &str, args: &Value, ctx: &Ctx) -> Result<PreparedRequest, ExecError> {
    let t = find_tool(tool)?;
    check_args(t, args)?;
    let token_key = args["confirmToken"].as_str().map(confirm::idempotency_key);
    let key = token_key.as_deref().or(ctx.idempotency_key.as_deref());
    request::build(t, args, &ctx.api_url, key)
}

fn parse_json(raw: &client::RawResponse) -> Result<Value, ExecError> {
    serde_json::from_slice(&raw.body)
        .map_err(|_| ExecError::local(ErrorKind::Other, "BAD_RESPONSE", "the API sent a response that is not JSON"))
}

/// A confirm tool (catalog `confirmation`). It always sends the preview GET. Without a valid token
/// for the record that GET returned, it answers with a preview and a new token; with one, it then
/// sends exactly the write. Nothing else reaches the API.
fn execute_confirm(tool: &str, t: &Value, args: &Value, ctx: &Ctx) -> Result<ToolOutput, ExecError> {
    check_args(t, args)?;
    let key = ctx.api_key.as_deref().ok_or_else(client::no_credential)?;
    let mut rest = args.as_object().cloned().unwrap_or_default();
    let token = rest.remove("confirmToken");
    let rest = Value::Object(rest);
    let now = (ctx.now)();
    // The preview read runs on every call, a confirm included: the token binds the record that
    // was shown, so the record is read again and must still be the same before anything is written.
    let raw = client::send(ctx, &request::build_preview(t, &rest, &ctx.api_url)?)?;
    let body = parse_json(&raw)?;
    // A read that returns a list is shown as the `bare` page, whatever the catalog says.
    let envelope = t["envelope"].as_str().or_else(|| body["data"].is_array().then_some("bare"));
    let page = normalize(envelope, body);
    // The row the write acts on is named by the caller's own argument, never by API text.
    let mut selected = Map::new();
    // What the token binds: the whole record, or for a list the selected row only. That row is what
    // the write commits, so a bid arriving after the preview must not void the confirm.
    let mut bound_rows: Vec<Value> = Vec::new();
    for (name, value) in request::selected_params(t, &rest) {
        // A write that acts on one row of a list needs the list: with no list there is no row to
        // check, so no token.
        if envelope.is_none() {
            return Err(ExecError::local(
                ErrorKind::Other,
                "BAD_RESPONSE",
                format!("the API did not return a list to select {name} from; nothing was previewed"),
            ));
        }
        let hits: Vec<&Value> = page["items"]
            .as_array()
            .map_or_else(Vec::new, |rows| rows.iter().filter(|r| r["id"] == value.as_str()).collect());
        bound_rows.extend(hits.first().map(|r| (*r).clone()));
        // Exactly one row: none is not found, and two with one id cannot say which one the write commits.
        if hits.len() != 1 {
            let what = name.strip_suffix("Id").unwrap_or(&name).to_ascii_uppercase();
            return Err(ExecError {
                status: Some(404),
                code: format!("{what}_NOT_FOUND"),
                message: format!(
                    "{name} {value} matches {} rows in the list the API returned, not exactly one; nothing was previewed",
                    hits.len()
                ),
                reset_at: None,
                kind: ErrorKind::NotFound,
            });
        }
        selected.insert(name, value.into());
    }
    let bound = match bound_rows.len() {
        0 => confirm::without_updated_at(&page),
        1 => bound_rows.remove(0),
        _ => Value::Array(bound_rows),
    };
    let mut refused = None;
    if let Some(tok) = token.as_ref().and_then(Value::as_str) {
        match confirm::check(key, &ctx.api_url, tool, &rest, &bound, tok, now) {
            Ok(()) => {
                let raw = client::send(ctx, &prepare(tool, args, ctx)?)?;
                let data = normalize(t["envelope"].as_str(), parse_json(&raw)?);
                return Ok(ToolOutput::Json(json!({ "untrusted_data": data })));
            }
            Err(r) => refused = Some(r),
        }
    }
    let token = confirm::mint(key, &ctx.api_url, tool, &rest, &bound, now);
    let mut out = Map::new();
    out.insert("untrusted_data".into(), page);
    if !selected.is_empty() {
        out.insert("selected".into(), selected.into());
    }
    out.insert("confirmToken".into(), token.into());
    out.insert("expiresAt".into(), confirm::rfc3339(now + confirm::TTL_SECS).into());
    if let Some(r) = refused {
        out.insert("refused".into(), r.as_str().into());
    }
    Ok(ToolOutput::Preview(Value::Object(out)))
}

/// Run `prepare`, send with retry, normalize the envelope, wrap as `untrusted_data`.
pub fn execute(tool: &str, args: &Value, ctx: &Ctx) -> Result<ToolOutput, ExecError> {
    let t = find_tool(tool)?;
    if t.get("confirmation").is_some() {
        return execute_confirm(tool, t, args, ctx);
    }
    let prep = prepare(tool, args, ctx)?;
    let raw = client::send(ctx, &prep)?;
    let wants_pdf = t["output"] == "application/pdf";
    if wants_pdf {
        if raw.content_type != "application/pdf" {
            return Err(ExecError::local(
                ErrorKind::Other,
                "NOT_A_PDF",
                format!("expected a PDF but the API sent {}", raw.content_type),
            ));
        }
        return Ok(ToolOutput::Bytes(raw.body));
    }
    let body = parse_json(&raw)?;
    Ok(ToolOutput::Json(json!({ "untrusted_data": normalize(t["envelope"].as_str(), body) })))
}

/// The one list shape over the `meta`, `bare` and `board` envelopes; a single read is its `data`.
fn normalize(envelope: Option<&str>, mut body: Value) -> Value {
    let data = body["data"].take();
    let n = |v: &Value| v.as_u64().map_or(Value::Null, Value::from);
    match envelope {
        Some("meta") => {
            let m = &body["meta"];
            let mut out =
                list(data, n(&m["page"]), n(&m["pageSize"]), m["hasMore"].as_bool().unwrap_or(false), n(&m["total"]));
            // Only an updatedSince walk sends nextCursor (EC-4798).
            if let Some(c) = m["nextCursor"].as_str() {
                out["nextCursor"] = c.into();
            }
            out
        }
        Some("bare") => {
            let len = data.as_array().map_or(0, Vec::len) as u64;
            list(data, 1.into(), len.into(), false, len.into())
        }
        Some("board") => {
            let mut data = data;
            let p = data["pagination"].take();
            list(
                data["loads"].take(),
                n(&p["page"]),
                n(&p["pageSize"]),
                p["hasMore"].as_bool().unwrap_or(false),
                Value::Null,
            )
        }
        _ => data,
    }
}

fn list(items: Value, page: Value, page_size: Value, has_more: bool, total: Value) -> Value {
    let mut m = Map::new();
    m.insert("items".into(), if items.is_array() { items } else { json!([]) });
    m.insert("page".into(), page);
    m.insert("pageSize".into(), page_size);
    m.insert("hasMore".into(), has_more.into());
    m.insert("total".into(), total);
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelopes_normalize_to_one_shape() {
        let meta = normalize(
            Some("meta"),
            json!({"success": true, "data": [1, 2], "meta": {"total": 9, "page": 2, "pageSize": 2, "hasMore": true}}),
        );
        assert_eq!(meta, json!({"items": [1, 2], "page": 2, "pageSize": 2, "hasMore": true, "total": 9}));
        // An updatedSince walk's meta is { pageSize, hasMore, nextCursor } (EC-4798).
        let sync = normalize(
            Some("meta"),
            json!({"success": true, "data": [1], "meta": {"pageSize": 1, "hasMore": true, "nextCursor": "c1"}}),
        );
        assert_eq!(
            sync,
            json!({"items": [1], "page": null, "pageSize": 1, "hasMore": true, "total": null, "nextCursor": "c1"})
        );
        let bare = normalize(Some("bare"), json!({"success": true, "data": [1, 2, 3]}));
        assert_eq!(bare, json!({"items": [1, 2, 3], "page": 1, "pageSize": 3, "hasMore": false, "total": 3}));
        let board = normalize(
            Some("board"),
            json!({"success": true, "data": {"loads": [1], "pagination": {"page": 1, "pageSize": 20, "hasMore": true}}}),
        );
        assert_eq!(board, json!({"items": [1], "page": 1, "pageSize": 20, "hasMore": true, "total": null}));
        assert_eq!(normalize(None, json!({"success": true, "data": {"id": "x"}})), json!({"id": "x"}));
    }

    #[test]
    fn prepare_builds_a_confirm_tools_write_and_refuses_bad_input_and_an_unknown_tool() {
        let ctx = Ctx::new("http://x", None);
        assert_eq!(prepare("cancel_order", &json!({}), &ctx).unwrap_err().kind, ErrorKind::Usage);
        assert_eq!(prepare("nope", &json!({}), &ctx).unwrap_err().code, "UNKNOWN_TOOL");
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let w = prepare("cancel_order", &json!({"id": id}), &ctx).unwrap();
        assert_eq!((w.method.as_str(), w.url.as_str()), ("POST", format!("http://x/orders/{id}/cancel").as_str()));
    }

    #[test]
    fn a_token_keys_the_write_over_the_ctx_key() {
        let mut ctx = Ctx::new("http://x", None);
        ctx.idempotency_key = Some("ctx-key-0123456789".into());
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let w = prepare("cancel_order", &json!({"id": id, "confirmToken": "t"}), &ctx).unwrap();
        assert_eq!(w.idempotency_key, Some(confirm::idempotency_key("t")));
        let plain = prepare("cancel_order", &json!({"id": id}), &ctx).unwrap();
        assert_eq!(plain.idempotency_key.as_deref(), Some("ctx-key-0123456789"));
    }
}
