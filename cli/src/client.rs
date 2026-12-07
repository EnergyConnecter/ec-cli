//! One HTTP call with the retry rules: the ureq agent with timeouts, `X-API-Key`,
//! retry through an injected sleeper, and HTTP errors mapped to `ExecError`.
//!
//! - 429 `kind: burst`: wait `retryAfterSec` (at most 60 s), at most 3 times.
//! - 429 `kind: quota`, or any other 429: no retry.
//! - 409 `IDEMPOTENCY_IN_FLIGHT`: retry with the same key, at most 3 times. Any other 409: no retry.
//! - Transport errors and 502, 503, 504: at most 2 retries; a write keeps its key.
//! - 500 and everything else: no retry.

use crate::exec::{Ctx, ErrorKind, ExecError};
use crate::request::PreparedRequest;
use serde_json::Value;
use std::io::Read;
use std::time::Duration;

pub struct RawResponse {
    pub content_type: String,
    pub body: Vec<u8>,
}

enum Failure {
    Transport(String),
    Status { code: u16, retry_after: Option<u64>, body: Vec<u8> },
}

const MAX_BODY: u64 = 64 * 1024 * 1024;

fn once(ctx: &Ctx, key: &str, req: &PreparedRequest, total: Duration) -> Result<RawResponse, Failure> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(ctx.timeouts.connect)
        .timeout_read(ctx.timeouts.read)
        .timeout(total)
        // The API never redirects; following one could carry the key to another host.
        .redirects(0)
        .build();
    let mut r =
        agent.request(&req.method, &req.url).set("X-API-Key", key).set("Accept", "application/json, application/pdf");
    if let Some(k) = &req.idempotency_key {
        r = r.set("Idempotency-Key", k);
    }
    let result = match &req.body {
        Some(b) => r.set("Content-Type", "application/json").send_bytes(b.to_string().as_bytes()),
        None => r.call(),
    };
    let read = |resp: ureq::Response| {
        let ct = resp.content_type().to_ascii_lowercase();
        let ra = resp.header("retry-after").and_then(|v| v.trim().parse::<u64>().ok());
        let mut body = Vec::new();
        resp.into_reader()
            .take(MAX_BODY)
            .read_to_end(&mut body)
            .map(|_| (ct, ra, body))
            .map_err(|e| Failure::Transport(e.to_string()))
    };
    match result {
        Ok(resp) => {
            let status = resp.status();
            let (content_type, retry_after, body) = read(resp)?;
            if (200..300).contains(&status) {
                Ok(RawResponse { content_type, body })
            } else {
                Err(Failure::Status { code: status, retry_after, body })
            }
        }
        Err(ureq::Error::Status(code, resp)) => {
            let (_, retry_after, body) = read(resp)?;
            Err(Failure::Status { code, retry_after, body })
        }
        Err(ureq::Error::Transport(t)) => Err(Failure::Transport(t.to_string())),
    }
}

fn kind_for(status: u16) -> ErrorKind {
    match status {
        400 | 422 => ErrorKind::Usage,
        401 | 403 => ErrorKind::Auth,
        404 => ErrorKind::NotFound,
        409 => ErrorKind::Conflict,
        429 => ErrorKind::RateLimited,
        _ => ErrorKind::Other,
    }
}

/// The API's `{ success: false, error: { code, message, kind, retryAfterSec, resetAt } }`.
fn api_error(status: u16, body: &[u8], key: &str) -> (ExecError, Option<String>, Option<u64>) {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let e = &v["error"];
    let text = |x: &Value| x.as_str().map(|s| s.replace(key, "[REDACTED]"));
    let err = ExecError {
        status: Some(status),
        code: text(&e["code"]).unwrap_or_else(|| format!("HTTP_{status}")),
        message: text(&e["message"]).unwrap_or_else(|| format!("the API answered HTTP {status}")),
        reset_at: text(&e["resetAt"]),
        kind: kind_for(status),
    };
    (err, text(&e["kind"]), e["retryAfterSec"].as_u64())
}

pub fn no_credential() -> ExecError {
    ExecError::local(ErrorKind::Auth, "NO_CREDENTIAL", "no API key: run `ec auth login` or set EC_API_KEY")
}

pub fn send(ctx: &Ctx, req: &PreparedRequest) -> Result<RawResponse, ExecError> {
    let key = ctx.api_key.as_deref().ok_or_else(no_credential)?;
    let (mut burst, mut in_flight, mut transport) = (0, 0, 0);
    loop {
        // The call's deadline caps this attempt's total timeout; once passed, nothing is sent.
        let mut total = ctx.timeouts.total;
        if let Some(dl) = ctx.deadline {
            let now = (ctx.now)();
            if now >= dl {
                return Err(ExecError {
                    status: None,
                    code: "DEADLINE".into(),
                    message: "the call ran out of time before the request could be sent".into(),
                    reset_at: None,
                    kind: ErrorKind::Transport,
                });
            }
            total = total.min(Duration::from_secs(dl - now));
        }
        let (err, wait) = match once(ctx, key, req, total) {
            Ok(r) => return Ok(r),
            Err(Failure::Transport(msg)) => {
                let err = ExecError {
                    status: None,
                    code: "TRANSPORT".into(),
                    message: format!("could not reach the API: {}", msg.replace(key, "[REDACTED]")),
                    reset_at: None,
                    kind: ErrorKind::Transport,
                };
                transport += 1;
                (err, (transport <= 2).then(|| Duration::from_millis(250 * transport)))
            }
            Err(Failure::Status { code, retry_after, body }) => {
                let (err, kind, retry_sec) = api_error(code, &body, key);
                let wait = match code {
                    429 if kind.as_deref() == Some("burst") && burst < 3 => {
                        burst += 1;
                        Some(Duration::from_secs(retry_sec.or(retry_after).unwrap_or(1).min(60)))
                    }
                    409 if err.code == "IDEMPOTENCY_IN_FLIGHT" && in_flight < 3 => {
                        in_flight += 1;
                        Some(Duration::from_secs(retry_after.unwrap_or(1).min(60)))
                    }
                    502..=504 => {
                        transport += 1;
                        (transport <= 2).then(|| Duration::from_millis(250 * transport))
                    }
                    _ => None,
                };
                (err, wait)
            }
        };
        match wait {
            // A wait that would end past the deadline is not taken: the last error stands.
            Some(d) if ctx.deadline.is_none_or(|dl| (ctx.now)() + d.as_secs() <= dl) => (ctx.sleeper)(d),
            _ => return Err(err),
        }
    }
}
