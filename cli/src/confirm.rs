//! The client-side confirm token for the destructive catalog tools (spec decision 8): the
//! client mints and checks it, with no server state and no confirm step in the public API.
//!
//! Token: `ect1.<expiryUnixSecs>.<64 hex preview digest>.<64 hex MAC>`. The MAC key is
//! `HMAC-SHA256(apiKey, "ec-confirm-token-v1")`. The MAC covers length-prefixed fields (8-byte
//! big-endian length, then the bytes): `"ect1"`, the API URL, the tool, `hex(SHA-256(canonical args))`,
//! the preview digest and the expiry as decimal text. The preview digest is `hex(SHA-256)` of the
//! record the user was shown, so `check` can tell that the record changed since. The token proves
//! that these exact arguments were previewed with this key within `TTL_SECS`, and what the
//! record looked like then. It does not prove that a person saw the preview.

use ring::{digest, hmac};
use serde_json::Value;

/// How long a token stays valid.
pub const TTL_SECS: u64 = 300;

const VERSION: &str = "ect1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Expired,
    /// The MAC does not match: other arguments, tool, key or URL, or an edited token.
    Mismatch,
    Malformed,
    /// The token is genuine and fresh, but the record it previewed is not what the API returns now.
    Changed,
}

impl Refusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Refusal::Expired => "expired",
            Refusal::Mismatch => "mismatch",
            Refusal::Malformed => "malformed",
            Refusal::Changed => "changed",
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let ok = s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    ok.then(|| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap_or(0)).collect())
}

fn field(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    buf.extend_from_slice(bytes);
}

/// `args` without `confirmToken`. `serde_json` sorts object keys (no `preserve_order`), so the
/// bytes do not depend on the caller's key order; a unit test pins that.
fn args_digest(args: &Value) -> String {
    let mut a = args.clone();
    if let Some(o) = a.as_object_mut() {
        o.remove("confirmToken");
    }
    hex(digest::digest(&digest::SHA256, a.to_string().as_bytes()).as_ref())
}

/// A key the API re-mints on every read, so it says nothing about whether the record changed:
/// signed document URLs (`documents[].fileUrl` in `toPublicOrder`, re-signed per read). Matched by
/// name, anywhere in the record: `url`, or ending in `Url` or `URL`. A signed URL under any other
/// name would void every confirm, so a new one belongs here.
fn is_volatile(key: &str) -> bool {
    // `computedEta` and `computedEtaAt` are rewritten by driver position pings
    // (`driver-position.service.ts`): they move with no user edit, and cancel does not commit them.
    key == "url" || key.ends_with("Url") || key.ends_with("URL") || matches!(key, "computedEta" | "computedEtaAt")
}

fn without_volatile(v: &Value) -> Value {
    without_keys(v, &is_volatile)
}

fn without_keys(v: &Value, drop: &dyn Fn(&str) -> bool) -> Value {
    match v {
        Value::Object(o) => {
            Value::Object(o.iter().filter(|(k, _)| !drop(k)).map(|(k, x)| (k.clone(), without_keys(x, drop))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| without_keys(x, drop)).collect()),
        other => other.clone(),
    }
}

/// A whole-record preview (an order or invoice, not a selected row) without `updatedAt`: the API
/// bumps it on writes that are not the user's, such as a driver position ping on the order. A
/// selected row keeps its own `updatedAt`, which can be the only trace of a change (a bid's fees
/// are not in the DTO). The record's money and status fields stay in the digest.
pub fn without_updated_at(record: &Value) -> Value {
    without_keys(record, &|k| k == "updatedAt")
}

/// The digest of the record a preview binds: the value with volatile signed-URL keys dropped
/// (the preview the user sees is unchanged), keys sorted.
pub fn preview_digest(record: &Value) -> String {
    hex(digest::digest(&digest::SHA256, without_volatile(record).to_string().as_bytes()).as_ref())
}

fn mac_input(api_url: &str, tool: &str, args: &Value, pdigest: &str, expiry: u64) -> Vec<u8> {
    let mut m = Vec::new();
    for f in [VERSION, api_url, tool, &args_digest(args), pdigest, &expiry.to_string()] {
        field(&mut m, f.as_bytes());
    }
    m
}

fn mac_key(api_key: &str) -> hmac::Key {
    let derived = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, api_key.as_bytes()), b"ec-confirm-token-v1");
    hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref())
}

fn mac(api_key: &str, api_url: &str, tool: &str, args: &Value, pdigest: &str, expiry: u64) -> hmac::Tag {
    hmac::sign(&mac_key(api_key), &mac_input(api_url, tool, args, pdigest, expiry))
}

/// A token for these arguments and this previewed record, valid until `now + TTL_SECS`.
pub fn mint(api_key: &str, api_url: &str, tool: &str, args: &Value, preview: &Value, now: u64) -> String {
    let expiry = now + TTL_SECS;
    let pdigest = preview_digest(preview);
    let tag = mac(api_key, api_url, tool, args, &pdigest, expiry);
    format!("{VERSION}.{expiry}.{pdigest}.{}", hex(tag.as_ref()))
}

/// Malformed, then MAC (constant time), then expired (`exp <= now`); an expiry further out than
/// `now + TTL_SECS` cannot have been minted by `mint`, so it counts as a mismatch. Last, the
/// record the token previewed must still be `preview`, the record the API returns now.
pub fn check(
    api_key: &str,
    api_url: &str,
    tool: &str,
    args: &Value,
    preview: &Value,
    token: &str,
    now: u64,
) -> Result<(), Refusal> {
    let parts: Vec<&str> = token.split('.').collect();
    let [VERSION, expiry, pdigest, tag] = parts[..] else { return Err(Refusal::Malformed) };
    unhex(pdigest).ok_or(Refusal::Malformed)?;
    if expiry.is_empty() || !expiry.bytes().all(|c| c.is_ascii_digit()) {
        return Err(Refusal::Malformed);
    }
    let parsed: u64 = expiry.parse().map_err(|_| Refusal::Malformed)?;
    // One canonical spelling: "0001800000300" would verify too, but hash to another Idempotency-Key.
    if parsed.to_string() != expiry {
        return Err(Refusal::Malformed);
    }
    let expiry = parsed;
    let tag = unhex(tag).ok_or(Refusal::Malformed)?;
    hmac::verify(&mac_key(api_key), &mac_input(api_url, tool, args, pdigest, expiry), &tag)
        .map_err(|_| Refusal::Mismatch)?;
    if expiry <= now {
        return Err(Refusal::Expired);
    }
    if expiry > now.saturating_add(TTL_SECS) {
        return Err(Refusal::Mismatch);
    }
    if pdigest != preview_digest(preview) {
        return Err(Refusal::Changed);
    }
    Ok(())
}

/// The write's Idempotency-Key: the same token always gives the same key, so the API replays the
/// first answer. 64 characters of hex.
pub fn idempotency_key(token: &str) -> String {
    hex(digest::digest(&digest::SHA256, format!("ec-idem-v1\n{token}").as_bytes()).as_ref())
}

/// `YYYY-MM-DDTHH:MM:SSZ` for unix seconds.
pub fn rfc3339(unix: u64) -> String {
    let (days, secs) = ((unix / 86_400) as i64, unix % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &str = "ec_test_unitkey";
    const URL: &str = "http://x/v1/public";
    const NOW: u64 = 1_800_000_000;

    fn args() -> Value {
        json!({"id": "123e4567-e89b-12d3-a456-426614174000", "reason": "dup"})
    }

    fn record() -> Value {
        json!({"id": "123e4567-e89b-12d3-a456-426614174000", "status": "PENDING", "rate": 2.1})
    }

    fn token() -> String {
        mint(KEY, URL, "cancel_order", &args(), &record(), NOW)
    }

    fn ok(t: &str, now: u64) -> Result<(), Refusal> {
        check(KEY, URL, "cancel_order", &args(), &record(), t, now)
    }

    #[test]
    fn a_minted_token_checks_and_has_the_documented_shape() {
        let t = token();
        let p: Vec<&str> = t.split('.').collect();
        assert_eq!((p[0], p[1], p[2].len(), p[3].len()), ("ect1", (NOW + TTL_SECS).to_string().as_str(), 64, 64));
        assert_eq!(p[2], preview_digest(&record()));
        assert_eq!(ok(&t, NOW), Ok(()));
        assert_eq!(ok(&t, NOW + TTL_SECS - 1), Ok(()));
    }

    #[test]
    fn signed_url_keys_are_left_out_of_the_digest_at_any_depth_and_real_fields_are_not() {
        let eta = |m: u32, at: &str| json!({"status": "OPEN", "computedEta": m, "computedEtaAt": at});
        assert_eq!(preview_digest(&eta(10, "t1")), preview_digest(&eta(55, "t2")));
        assert_ne!(
            preview_digest(&eta(10, "t1")),
            preview_digest(&json!({"status": "CANCELLED", "computedEta": 10, "computedEtaAt": "t1"}))
        );
        let base = json!({"status": "OPEN", "total": 10.5,
            "documents": [{"id": "d", "fileUrl": "https://x/a?sig=1", "downloadUrl": "/p", "nested": {"signedUrl": "s1", "logoURL": "l1", "url": "u1"}}]});
        let resigned = json!({"status": "OPEN", "total": 10.5,
            "documents": [{"id": "d", "fileUrl": "https://x/a?sig=2", "downloadUrl": "/p2", "nested": {"signedUrl": "s2", "logoURL": "l2", "url": "u2"}}]});
        assert_eq!(preview_digest(&base), preview_digest(&resigned));
        // The exclusion is by key name, not allow-all: any real field still moves the digest.
        for (path, value) in [("status", json!("CANCELLED")), ("total", json!(11.0)), ("urlish", json!("x"))] {
            let mut changed = base.clone();
            changed[path] = value;
            assert_ne!(preview_digest(&base), preview_digest(&changed), "{path}");
        }
        let mut doc = base.clone();
        doc["documents"][0]["id"] = json!("other");
        assert_ne!(preview_digest(&base), preview_digest(&doc));
        // The record itself is not edited by hashing it.
        assert_eq!(base["documents"][0]["fileUrl"], "https://x/a?sig=1");
    }

    #[test]
    fn a_changed_record_is_refused_as_changed_and_an_edited_digest_is_a_mismatch() {
        let t = token();
        let mut other = record();
        other["rate"] = json!(2.4);
        assert_eq!(check(KEY, URL, "cancel_order", &args(), &other, &t, NOW), Err(Refusal::Changed));
        // Swapping the digest for the new record's breaks the MAC: the digest is authenticated.
        let p: Vec<&str> = t.split('.').collect();
        let forged = format!("ect1.{}.{}.{}", p[1], preview_digest(&other), p[3]);
        assert_eq!(check(KEY, URL, "cancel_order", &args(), &other, &forged, NOW), Err(Refusal::Mismatch));
        // Expiry is reported before a changed record.
        assert_eq!(check(KEY, URL, "cancel_order", &args(), &other, &t, NOW + TTL_SECS), Err(Refusal::Expired));
    }

    #[test]
    fn expiry_is_refused_at_the_boundary_and_after() {
        let t = token();
        assert_eq!(ok(&t, NOW + TTL_SECS), Err(Refusal::Expired));
        assert_eq!(ok(&t, NOW + TTL_SECS + 1), Err(Refusal::Expired));
    }

    #[test]
    fn an_edited_expiry_or_hex_is_a_mismatch() {
        let t = token();
        let p: Vec<&str> = t.split('.').collect();
        let with = |exp: u64, mac: &str| format!("ect1.{exp}.{}.{mac}", p[2]);
        assert_eq!(ok(&with(NOW + TTL_SECS + 60, p[3]), NOW), Err(Refusal::Mismatch));
        assert_eq!(ok(&with(NOW + 1, p[3]), NOW), Err(Refusal::Mismatch));
        let flipped = if p[3].starts_with('0') { "1" } else { "0" };
        assert_eq!(ok(&with(NOW + TTL_SECS, &format!("{flipped}{}", &p[3][1..])), NOW), Err(Refusal::Mismatch));
    }

    #[test]
    fn an_expiry_beyond_the_ttl_is_a_mismatch_even_with_a_valid_mac() {
        let far = NOW + TTL_SECS + 1;
        let pd = preview_digest(&record());
        let t = format!("ect1.{far}.{pd}.{}", hex(mac(KEY, URL, "cancel_order", &args(), &pd, far).as_ref()));
        assert_eq!(ok(&t, NOW), Err(Refusal::Mismatch));
    }

    #[test]
    fn garbage_is_malformed() {
        let h = "a".repeat(64);
        for bad in [
            String::new(),
            "garbage".into(),
            "ect1.1.2".into(),
            "ect1.1800000300.".into(),
            format!("ect1.1800000300.{h}"),
            format!("ect2.1800000300.{h}.{h}"),
            format!("ect1.18e9.{h}.{h}"),
            format!("ect1..{h}.{h}"),
            format!("ect1.99999999999999999999999.{h}.{h}"),
            format!("ect1.1800000300.{h}.{}", h.to_uppercase()),
            format!("ect1.1800000300.{}.{h}", h.to_uppercase()),
            format!("ect1.1800000300.{h}.{h}.extra"),
            format!("ect1.1800000300.{h}.{}", &h[1..]),
            format!("ect1.0001800000300.{h}.{h}"),
            format!("ect1.+1800000300.{h}.{h}"),
        ] {
            assert_eq!(ok(&bad, NOW), Err(Refusal::Malformed), "{bad}");
        }
    }

    #[test]
    fn a_leading_zero_spelling_of_a_valid_expiry_is_malformed_not_a_second_key() {
        let t = token();
        let p: Vec<&str> = t.split('.').collect();
        assert_eq!(ok(&format!("ect1.0{}.{}.{}", p[1], p[2], p[3]), NOW), Err(Refusal::Malformed));
    }

    #[test]
    fn other_arguments_tool_key_or_url_are_a_mismatch() {
        let t = token();
        let r = record();
        assert_eq!(check(KEY, URL, "cancel_order", &json!({"id": "x"}), &r, &t, NOW), Err(Refusal::Mismatch));
        assert_eq!(check(KEY, URL, "issue_invoice", &args(), &r, &t, NOW), Err(Refusal::Mismatch));
        assert_eq!(check("ec_test_otherkey", URL, "cancel_order", &args(), &r, &t, NOW), Err(Refusal::Mismatch));
        assert_eq!(check(KEY, "http://y/v1/public", "cancel_order", &args(), &r, &t, NOW), Err(Refusal::Mismatch));
    }

    #[test]
    fn fields_are_length_prefixed_so_a_byte_cannot_move_across_a_boundary() {
        let (a, b) = ("http://x/v1/publicQ", "cancel_order");
        let (a2, b2) = ("http://x/v1/public", "Qcancel_order");
        assert_eq!(format!("{a}{b}"), format!("{a2}{b2}"));
        let pd = preview_digest(&record());
        let m1 = mac(KEY, a, b, &args(), &pd, NOW);
        let m2 = mac(KEY, a2, b2, &args(), &pd, NOW);
        assert_ne!(m1.as_ref(), m2.as_ref());
    }

    #[test]
    fn argument_key_order_and_the_token_field_do_not_matter() {
        let one = json!({"id": "i", "reason": "r", "notes": "n"});
        let mut two = serde_json::Map::new();
        for k in ["notes", "reason", "id"] {
            two.insert(k.into(), one[k].clone());
        }
        // The pin: object keys serialize sorted, whatever the insertion order.
        assert_eq!(Value::Object(two.clone()).to_string(), r#"{"id":"i","notes":"n","reason":"r"}"#);
        let t = mint(KEY, URL, "t", &one, &record(), NOW);
        two.insert("confirmToken".into(), t.clone().into());
        assert_eq!(check(KEY, URL, "t", &Value::Object(two), &record(), &t, NOW), Ok(()));
    }

    #[test]
    fn the_idempotency_key_is_stable_per_token_and_valid() {
        let t = token();
        assert_eq!(idempotency_key(&t), idempotency_key(&t));
        assert_ne!(idempotency_key(&t), idempotency_key("ect1.1.x"));
        assert!(crate::request::validate_idempotency_key(&idempotency_key(&t)).is_ok());
        // `printf 'ec-idem-v1\nabc' | sha256sum`, computed outside this code.
        assert_eq!(idempotency_key("abc"), "fa3bb9ee61cc2c2ec853c8bff1c4c3ff5733094ffe675faa5c3a8db416bf4f59");
    }

    #[test]
    fn rfc3339_formats_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_800_000_300), "2027-01-15T08:05:00Z");
    }
}
