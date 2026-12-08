//! A mock API on `std::net::TcpListener`: records every request and answers from a
//! script or a handler. Plus the fixtures: the `Order` row filled from the spec.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Req {
    pub method: String,
    /// Path and query, as sent.
    pub target: String,
    /// Header names lowercased.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
    pub fn query(&self) -> &str {
        self.target.split_once('?').map_or("", |x| x.1)
    }
}

#[derive(Clone)]
pub struct Resp {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub delay: Duration,
}

impl Resp {
    pub fn json(status: u16, v: Value) -> Resp {
        Resp {
            status,
            content_type: "application/json".into(),
            headers: vec![],
            body: v.to_string().into_bytes(),
            delay: Duration::ZERO,
        }
    }
    pub fn pdf(bytes: &[u8]) -> Resp {
        Resp {
            status: 200,
            content_type: "application/pdf".into(),
            headers: vec![],
            body: bytes.to_vec(),
            delay: Duration::ZERO,
        }
    }
    pub fn with_header(mut self, k: &str, v: &str) -> Resp {
        self.headers.push((k.into(), v.into()));
        self
    }
    pub fn after(mut self, d: Duration) -> Resp {
        self.delay = d;
        self
    }
    pub fn err(status: u16, code: &str, message: &str) -> Resp {
        Resp::json(status, json!({"success": false, "error": {"code": code, "message": message}}))
    }
    pub fn rate_limit(kind: &str, retry_after_sec: u64) -> Resp {
        Resp::json(
            429,
            json!({"success": false, "error": {"code": "RATE_LIMIT_EXCEEDED", "message": "slow down", "kind": kind,
                    "retryAfterSec": retry_after_sec, "resetAt": "2026-12-31T00:00:00Z"}}),
        )
    }
}

pub struct Mock {
    pub port: u16,
    bind_host: String,
    requests: Arc<Mutex<Vec<Req>>>,
}

pub fn ipv6_loopback_available() -> bool {
    TcpListener::bind("[::1]:0").is_ok()
}

impl Mock {
    /// Answers request number `n` (from 0) with `handler(n, &req)`.
    pub fn start<F>(handler: F) -> Mock
    where
        F: Fn(usize, &Req) -> Resp + Send + Sync + 'static,
    {
        Mock::start_on("127.0.0.1", handler).expect("bind 127.0.0.1")
    }

    pub fn start_on<F>(host: &str, handler: F) -> Option<Mock>
    where
        F: Fn(usize, &Req) -> Resp + Send + Sync + 'static,
    {
        let addr = if host.contains(':') { format!("[{host}]:0") } else { format!("{host}:0") };
        let listener = TcpListener::bind(addr).ok()?;
        let port = listener.local_addr().ok()?.port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let log = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, handler) = (log.clone(), handler.clone());
                std::thread::spawn(move || serve(stream, &log, &*handler));
            }
        });
        Some(Mock { port, bind_host: host.to_string(), requests })
    }

    /// Replays `script` in order; the last answer repeats.
    pub fn script(script: Vec<Resp>) -> Mock {
        Mock::start(move |n, _| script[n.min(script.len() - 1)].clone())
    }

    /// `http://127.0.0.1:<port>/v1/public`
    pub fn url(&self) -> String {
        let h = if self.bind_host.contains(':') { format!("[{}]", self.bind_host) } else { self.bind_host.clone() };
        format!("http://{h}:{}/v1/public", self.port)
    }

    pub fn requests(&self) -> Vec<Req> {
        self.requests.lock().unwrap().clone()
    }

    pub fn hits(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn serve(mut s: TcpStream, log: &Mutex<Vec<Req>>, handler: &(dyn Fn(usize, &Req) -> Resp + Send + Sync)) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let want: usize =
        headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < want {
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }
    let req = Req { method, target, headers, body: String::from_utf8_lossy(&body).to_string() };
    let n = {
        let mut l = log.lock().unwrap();
        l.push(req.clone());
        l.len() - 1
    };
    let resp = handler(n, &req);
    if !resp.delay.is_zero() {
        std::thread::sleep(resp.delay);
    }
    let mut out = format!(
        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.content_type,
        resp.body.len()
    );
    for (k, v) in &resp.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    let _ = s.write_all(out.as_bytes());
    let _ = s.write_all(&resp.body);
    let _ = s.flush();
}

// ── fixtures ────────────────────────────────────────────────────────

pub const SPEC: &str = include_str!("../../../contract/openapi.public.json");

pub fn spec() -> &'static Value {
    static S: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    S.get_or_init(|| serde_json::from_str(SPEC).unwrap())
}

pub const UUID: &str = "123e4567-e89b-12d3-a456-426614174000";

fn sample(spec: &Value, schema: &Value, _name: &str) -> Value {
    let mut s = schema.clone();
    while let Some(r) = s["$ref"].as_str() {
        s = spec.pointer(r.trim_start_matches('#')).unwrap().clone();
    }
    if let Some(e) = s["enum"].as_array() {
        return e[0].clone();
    }
    match (s["type"].as_str(), s["format"].as_str()) {
        (Some("string"), Some("uuid")) => json!(UUID),
        (Some("string"), Some("date-time")) => json!("2026-12-04T10:00:00Z"),
        (Some("string"), _) => json!("sample"),
        (Some("number"), _) => json!(1.5),
        (Some("integer"), _) => json!(1),
        (Some("boolean"), _) => json!(true),
        (Some("array"), _) => json!([]),
        (Some("object"), _) => {
            let props = s["properties"].as_object().cloned().unwrap_or_default();
            Value::Object(props.iter().map(|(k, v)| (k.clone(), sample(spec, v, k))).collect())
        }
        _ => json!({}),
    }
}

/// One order row with every property of the spec's `Order` schema, about 2 KB serialized.
pub fn order_row(i: usize) -> Value {
    static BASE: std::sync::OnceLock<serde_json::Map<String, Value>> = std::sync::OnceLock::new();
    let mut row = BASE
        .get_or_init(|| {
            let spec = spec();
            let props = spec["components"]["schemas"]["Order"]["properties"].as_object().unwrap();
            props.iter().map(|(k, v)| (k.clone(), sample(spec, v, k))).collect()
        })
        .clone();
    row.insert("id".into(), json!(format!("123e4567-e89b-12d3-a456-{i:012}")));
    row.insert("poNumber".into(), json!(format!("PO-{i}")));
    row.insert("destinationCity".into(), json!("Springfield"));
    row.insert("destinationState".into(), json!("IL"));
    // Pad the free-text field so a row is about 2 KB.
    let have = Value::Object(row.clone()).to_string().len();
    row.insert("notes".into(), json!("x".repeat("sample".len() + 2000usize.saturating_sub(have))));
    Value::Object(row)
}

/// The `/orders` list answer for `page`, `rows` rows, `pages` pages in all.
pub fn order_page(page: usize, rows: usize, pages: usize) -> Value {
    json!({"success": true,
           "data": (0..rows).map(|i| order_row(page * 1000 + i)).collect::<Vec<_>>(),
           "meta": {"total": rows * pages, "page": page, "pageSize": rows, "totalPages": pages, "hasMore": page < pages}})
}

pub fn me(sandbox: bool) -> Value {
    json!({"success": true, "data": {
        "company": {"id": UUID, "name": "Acme Fuel", "roles": ["customer"]},
        "credential": {"type": "api_key", "id": UUID, "keyPrefix": if sandbox {"ec_test_ab12"} else {"ec_live_ab12"},
                       "name": "k", "scopes": ["orders:read", "orders:write"], "sandbox": sandbox, "expiresAt": null},
        "actingUser": null}})
}

pub const BID_A: &str = "123e4567-e89b-12d3-a456-4266141740a1";
pub const BID_B: &str = "123e4567-e89b-12d3-a456-4266141740b2";

/// One bid in the `toPublicBid` shape (`backend/src/modules/orders/bids.public-dto.ts`).
pub fn bid_row(id: &str, carrier: &str, message: &str, rate: f64) -> Value {
    json!({"id": id, "orderId": UUID, "status": "PENDING", "rate": rate, "serviceFee": null, "message": message,
           "counterRate": null, "counterMessage": null, "estimatedLoadTime": null, "productPricing": null,
           "needsReconfirmation": false, "carrier": {"id": UUID, "name": carrier},
           "createdAt": "2026-12-04T10:00:00Z", "updatedAt": null, "withdrawnAt": null})
}

/// A router for the read endpoints, one row per list, plus the four confirm tools' reads and writes.
pub fn api(_n: usize, r: &Req) -> Resp {
    let meta = |rows: Value| {
        Resp::json(
            200,
            json!({"success": true, "data": rows, "meta": {"total": 1, "page": 1, "pageSize": 20, "totalPages": 1, "hasMore": false}}),
        )
    };
    match (r.method.as_str(), r.path()) {
        (_, "/v1/public/me") => Resp::json(200, me(false)),
        (_, "/v1/public/locations") => meta(
            json!([{"id": UUID, "name": "Depot", "city": "Peoria", "state": "IL", "zip": "61602", "isActive": true}]),
        ),
        (_, "/v1/public/connections") => meta(
            json!([{"id": UUID, "status": "ACCEPTED", "fromCompany": {"id": UUID, "name": "Buyer Co", "type": "x"}, "toCompany": {"id": UUID, "name": "Seller Co", "type": "x"}, "paymentTerms": "NET30"}]),
        ),
        ("GET", "/v1/public/orders") => meta(json!([order_row(1)])),
        ("POST", "/v1/public/orders") => Resp::json(201, json!({"success": true, "data": order_row(7)})),
        (_, "/v1/public/orders/load-board") => Resp::json(
            200,
            json!({"success": true, "data": {"loads": [{"id": UUID, "status": "POSTED", "urgency": "routine", "requestedDate": null, "destinationCity": "Peoria", "destinationState": "IL", "postedBy": "Acme"}], "pagination": {"page": 1, "pageSize": 20, "hasMore": false}}}),
        ),
        ("GET", p) if p.starts_with("/v1/public/orders/") && p.ends_with("/bids") => Resp::json(
            200,
            json!({"success": true, "data": [bid_row(BID_A, "Carrier A", "can do", 2.1), bid_row(BID_B, "Carrier B", "later", 2.3)]}),
        ),
        ("POST", p) if p.ends_with("/cancel") => {
            Resp::json(200, json!({"success": true, "data": {"id": UUID, "status": "CANCELLED"}}))
        }
        ("PUT", p) if p.ends_with("/accept") => {
            Resp::json(200, json!({"success": true, "data": bid_row(BID_A, "Carrier A", "can do", 2.1)}))
        }
        ("POST", p) if p.ends_with("/issue") => Resp::json(
            200,
            json!({"success": true, "data": {"id": UUID, "invoiceNumber": "INV-1", "status": "OUTSTANDING"}}),
        ),
        ("PUT", p) if p.ends_with("/mark-paid") => {
            Resp::json(200, json!({"success": true, "data": {"id": UUID, "invoiceNumber": "INV-1", "status": "PAID"}}))
        }
        (_, p) if p.starts_with("/v1/public/orders/") => {
            Resp::json(200, json!({"success": true, "data": order_row(2)}))
        }
        (_, "/v1/public/pricing/rack") => meta(
            json!([{"id": UUID, "terminalId": "T1", "product": "ULSD", "price": 2.5, "unit": "gal", "effectiveAt": "2026-12-04T10:00:00Z"}]),
        ),
        (_, "/v1/public/pricing/spot") => meta(
            json!([{"id": UUID, "supplierName": "S", "terminalName": "T", "product": "ULSD", "price": 2.5, "unit": "gal", "effectiveAt": "2026-12-04T10:00:00Z"}]),
        ),
        (_, "/v1/public/invoices") => meta(
            json!([{"id": UUID, "invoiceNumber": "INV-1", "status": "PAID", "total": 10.5, "dueDate": null, "orderId": UUID}]),
        ),
        (_, p) if p.ends_with("/pdf") => Resp::pdf(b"%PDF-1.4 fake"),
        (_, p) if p.starts_with("/v1/public/invoices/") => {
            Resp::json(200, json!({"success": true, "data": {"id": UUID, "invoiceNumber": "INV-1", "status": "PAID"}}))
        }
        _ => Resp::err(404, "NOT_FOUND", "no such route"),
    }
}

/// `api`, but the order's note and the bids' carrier name and message carry an ESC sequence and a
/// bidi override, to prove a text-mode preview strips them.
pub fn api_dirty(n: usize, r: &Req) -> Resp {
    const DIRTY: &str = "evil\u{1b}[2J\u{202E}text";
    match (r.method.as_str(), r.path()) {
        ("GET", p) if p.starts_with("/v1/public/orders/") && p.ends_with("/bids") => Resp::json(
            200,
            json!({"success": true, "data": [bid_row(BID_A, DIRTY, DIRTY, 2.1), bid_row(BID_B, "Carrier B", DIRTY, 2.3)]}),
        ),
        ("GET", p) if p.starts_with("/v1/public/orders/") => {
            let mut o = order_row(2);
            o["notes"] = json!(DIRTY);
            Resp::json(200, json!({"success": true, "data": o}))
        }
        _ => api(n, r),
    }
}
