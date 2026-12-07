//! Where the API key lives and which one a command uses: key resolution, keychain or
//! 0600 file storage, the config file, the `--sandbox` guard and the API URL check.
//!
//! Keychain entry: service `energyconnect-cli`, account = profile name. The config
//! file (`$XDG_CONFIG_HOME/ec/config.json`, `%APPDATA%\ec\config.json` on Windows)
//! holds the key only for a profile stored with `--insecure-storage`.

use crate::exec::{ErrorKind, ExecError};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub const DEFAULT_API_URL: &str = "https://api.energyconnecter.ai/v1/public";
pub const DEFAULT_HOST: &str = "api.energyconnecter.ai";
pub const DEFAULT_SERVICE: &str = "energyconnect-cli";

/// `EC_KEYCHAIN_SERVICE` when it starts with `energyconnect-cli` or `ec-test-`, else
/// `energyconnect-cli`. It is a test hook: the test harnesses always set a throwaway name, so no
/// test can read or delete a user's real entry. Any other value (say `chrome`) is ignored, so
/// the variable cannot point `ec` at another application's keychain entries.
pub fn service_from(var: Option<String>) -> String {
    var.filter(|s| s.starts_with(DEFAULT_SERVICE) || s.starts_with("ec-test-"))
        .unwrap_or_else(|| DEFAULT_SERVICE.to_string())
}

pub fn keychain_service() -> String {
    service_from(std::env::var("EC_KEYCHAIN_SERVICE").ok())
}

fn auth_err(code: &str, message: impl Into<String>) -> ExecError {
    ExecError::local(ErrorKind::Auth, code, message)
}

// ── API URL safety ──────────────────────────────────────────────────

/// `https://` always; `http://` only for `localhost`, `127.0.0.1` and `[::1]`, compared exactly
/// (never a substring match). Returns the URL without a trailing slash.
pub fn check_api_url(raw: &str) -> Result<String, ExecError> {
    let bad = |why: &str| ExecError::local(ErrorKind::Usage, "BAD_API_URL", format!("API URL refused: {why} ({raw})"));
    let (scheme, rest) = raw.split_once("://").ok_or_else(|| bad("it needs a scheme"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains(['@', ' ', '\\']) {
        return Err(bad("the host is missing or malformed"));
    }
    let host = host_of(authority);
    match scheme.to_ascii_lowercase().as_str() {
        "https" => {}
        "http" if is_loopback(&host) => {}
        "http" => return Err(bad("http is only allowed for localhost, 127.0.0.1 and [::1]")),
        _ => return Err(bad("the scheme must be https")),
    }
    Ok(raw.trim_end_matches('/').to_string())
}

/// The host of an authority, lowercased, brackets kept for IPv6, port dropped.
pub fn host_of(authority: &str) -> String {
    let a = authority.to_ascii_lowercase();
    if a.starts_with('[') {
        // Only `[..]` or `[..]:port` is an IPv6 authority; `[::1].evil.com` is not loopback.
        return match a.find(']') {
            Some(i) if a[i + 1..].is_empty() || a[i + 1..].starts_with(':') => a[..=i].to_string(),
            _ => a,
        };
    }
    a.split(':').next().unwrap_or("").to_string()
}

/// The host of a checked API URL.
pub fn api_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |x| x.1);
    host_of(rest.split(['/', '?', '#']).next().unwrap_or(""))
}

fn is_loopback(host: &str) -> bool {
    // The parser may or may not keep the brackets of an IPv6 literal: both count.
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

// ── Keychain ────────────────────────────────────────────────────────

pub trait KeyStore {
    fn get(&self, profile: &str) -> Result<Option<String>, String>;
    fn set(&self, profile: &str, key: &str) -> Result<(), String>;
    fn delete(&self, profile: &str) -> Result<(), String>;
}

/// The OS keychain. `EC_KEYCHAIN=off` skips it, for a headless box or a test run.
pub struct Keychain;

fn disabled() -> bool {
    std::env::var("EC_KEYCHAIN").is_ok_and(|v| v == "off")
}

impl Keychain {
    fn entry(profile: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(&keychain_service(), profile).map_err(|e| e.to_string())
    }
}

impl KeyStore for Keychain {
    fn get(&self, profile: &str) -> Result<Option<String>, String> {
        if disabled() {
            return Ok(None);
        }
        match Self::entry(profile)?.get_password() {
            Ok(k) => Ok(Some(k)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    fn set(&self, profile: &str, key: &str) -> Result<(), String> {
        if disabled() {
            return Err("the OS keychain is switched off by EC_KEYCHAIN=off".into());
        }
        Self::entry(profile)?.set_password(key).map_err(|e| e.to_string())
    }
    /// Always the real keychain, even under `EC_KEYCHAIN=off`: that switch stops new keys going
    /// in, and must not leave an old entry behind on logout.
    fn delete(&self, profile: &str) -> Result<(), String> {
        match Self::entry(profile)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

// ── Config file ─────────────────────────────────────────────────────

pub fn config_path() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let dir = if cfg!(windows) {
        env("APPDATA")?
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))?
    };
    Some(dir.join("ec").join("config.json"))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Storage {
    Keychain,
    File,
}

pub struct Config {
    path: PathBuf,
    data: Value,
}

impl Config {
    pub fn load(path: &Path) -> Config {
        let data = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        Config { path: path.to_path_buf(), data }
    }

    fn profile(&self, name: &str) -> Option<&Value> {
        self.data["profiles"].get(name).filter(|p| p.is_object())
    }

    pub fn has_profile(&self, name: &str) -> bool {
        self.profile(name).is_some()
    }

    pub fn api_url(&self, name: &str) -> Option<String> {
        self.profile(name)?["apiUrl"].as_str().map(str::to_string)
    }

    pub fn key_prefix(&self, name: &str) -> Option<String> {
        self.profile(name)?["keyPrefix"].as_str().map(str::to_string)
    }

    pub fn storage(&self, name: &str) -> Option<Storage> {
        match self.profile(name)?["storage"].as_str()? {
            "file" => Some(Storage::File),
            "keychain" => Some(Storage::Keychain),
            _ => None,
        }
    }

    fn file_key(&self, name: &str) -> Option<String> {
        self.profile(name)?["key"].as_str().map(str::to_string)
    }

    /// Record a profile. `key` is `Some` only for file storage.
    pub fn set_profile(
        &mut self,
        name: &str,
        key_prefix: &str,
        api_url: Option<&str>,
        storage: Storage,
        key: Option<&str>,
    ) {
        let mut p = Map::new();
        p.insert("keyPrefix".into(), key_prefix.into());
        if let Some(u) = api_url {
            p.insert("apiUrl".into(), u.into());
        }
        p.insert("storage".into(), if storage == Storage::File { "file" } else { "keychain" }.into());
        if let Some(k) = key {
            p.insert("key".into(), k.into());
        }
        if !self.data["profiles"].is_object() {
            self.data["profiles"] = json!({});
        }
        self.data["profiles"][name] = Value::Object(p);
    }

    pub fn remove_profile(&mut self, name: &str) -> bool {
        self.data["profiles"].as_object_mut().is_some_and(|m| m.remove(name).is_some())
    }

    /// Write the file, mode 0600 on unix whether or not it holds a key.
    pub fn save(&self) -> std::io::Result<()> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        if !dir.exists() {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
            b.create(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&tmp)?;
        std::io::Write::write_all(&mut f, serde_json::to_string_pretty(&self.data)?.as_bytes())?;
        #[cfg(unix)]
        std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        drop(f);
        std::fs::rename(&tmp, &self.path)
    }
}

/// Forget a profile: its keychain entry first (a failure keeps the profile, so logout can be
/// retried and never prints success over a key left behind), then the config entry.
/// For a file-stored or unknown profile the keychain delete is best effort (a stray entry can
/// exist after a re-store with `--insecure-storage`, or when the config was lost): a real failure
/// there still finishes the logout and comes back as a warning line to print. A missing entry is
/// not a failure. The warning never carries the key.
pub fn logout(profile: &str, store: &dyn KeyStore, cfg: &mut Config) -> Result<Option<String>, ExecError> {
    let mut warning = None;
    match cfg.storage(profile) {
        Some(Storage::Keychain) => store.delete(profile).map_err(|e| {
            auth_err(
                "KEYCHAIN",
                format!("could not remove the keychain entry for profile {profile} ({e}); the profile was kept, so the key is still stored"),
            )
        })?,
        // A file-stored or unknown profile: clear a stray entry if the keychain answers.
        _ => {
            if store.delete(profile).is_err() {
                warning = Some(format!(
                    "warning: could not check the OS keychain for profile {profile}; an entry for service {} may remain: remove it in your OS keychain app.",
                    keychain_service()
                ));
            }
        }
    }
    if cfg.remove_profile(profile) {
        cfg.save().map_err(|e| {
            ExecError::local(ErrorKind::Other, "CONFIG", format!("could not write the config file: {e}"))
        })?;
    }
    Ok(warning)
}

// ── Resolution ──────────────────────────────────────────────────────

/// The profile a command selects: `--profile`, `--sandbox` (the profile `sandbox`),
/// `EC_PROFILE`, else `default`.
pub fn selected_profile(flag: Option<&str>, sandbox: bool, env: Option<&str>) -> String {
    match (flag, sandbox, env) {
        (Some(p), _, _) => p.to_string(),
        (None, true, _) => "sandbox".to_string(),
        (None, false, Some(p)) if !p.is_empty() => p.to_string(),
        _ => "default".to_string(),
    }
}

fn profile_key(name: &str, store: &dyn KeyStore, cfg: &Config) -> Result<Option<String>, ExecError> {
    match cfg.storage(name) {
        None => Ok(None),
        Some(Storage::File) => Ok(cfg.file_key(name)),
        Some(Storage::Keychain) => store.get(name).map_err(|e| {
            auth_err(
                "KEYCHAIN",
                format!("could not read the key for profile {name} from the OS keychain ({e}); set EC_API_KEY instead"),
            )
        }),
    }
}

/// `EC_API_KEY`, then the selected profile, then `default`. With `--sandbox` a key that
/// does not start with `ec_test_` is refused here, before any request.
pub fn resolve_key(
    env_key: Option<&str>,
    selected: &str,
    sandbox: bool,
    store: &dyn KeyStore,
    cfg: &Config,
) -> Result<String, ExecError> {
    let mut key = env_key.filter(|k| !k.is_empty()).map(str::to_string);
    if key.is_none() {
        key = profile_key(selected, store, cfg)?;
    }
    if key.is_none() && selected != "default" {
        key = profile_key("default", store, cfg)?;
    }
    let key = key.ok_or_else(|| {
        auth_err("NO_CREDENTIAL", "no API key: run `ec auth login` (or `ec auth login --sandbox`), or set EC_API_KEY")
    })?;
    if sandbox && !key.starts_with("ec_test_") {
        return Err(auth_err(
            "SANDBOX_KEY",
            "--sandbox needs an ec_test_ key, and the key found does not start with ec_test_",
        ));
    }
    Ok(key)
}

/// `ec_live_` or `ec_test_`, checked before `/me` is called.
pub fn check_key_prefix(key: &str, sandbox: bool) -> Result<(), ExecError> {
    let ok =
        if sandbox { key.starts_with("ec_test_") } else { key.starts_with("ec_live_") || key.starts_with("ec_test_") };
    if ok {
        Ok(())
    } else if sandbox {
        Err(auth_err("BAD_KEY", "--sandbox needs a key that starts with ec_test_"))
    } else {
        Err(auth_err("BAD_KEY", "the key must start with ec_live_ or ec_test_"))
    }
}

/// Store a key that `/me` accepted. Keychain by default; the 0600 file only on
/// `insecure`. With no answering keychain and no `insecure`, nothing is stored.
/// Returns a warning to print when the key went to the file.
pub fn store_key(
    profile: &str,
    key: &str,
    key_prefix: &str,
    api_url: Option<&str>,
    insecure: bool,
    store: &dyn KeyStore,
    cfg: &mut Config,
) -> Result<Option<String>, ExecError> {
    let io = |e: std::io::Error| {
        ExecError::local(ErrorKind::Other, "CONFIG", format!("could not write the config file: {e}"))
    };
    if insecure {
        cfg.set_profile(profile, key_prefix, api_url, Storage::File, Some(key));
        cfg.save().map_err(io)?;
        return Ok(Some(format!(
            "warning: the key for profile {profile} is stored in plain text in {}{}. Prefer the OS keychain.",
            cfg.path.display(),
            if cfg!(windows) { " (file permissions are not restricted)" } else { " (mode 0600)" }
        )));
    }
    store.set(profile, key).map_err(|e| {
        auth_err(
            "NO_KEYCHAIN",
            format!("no keychain answered ({e}); nothing was stored. Set EC_API_KEY, or pass --insecure-storage to keep the key in a 0600 config file"),
        )
    })?;
    cfg.set_profile(profile, key_prefix, api_url, Storage::Keychain, None);
    cfg.save().map_err(io)?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Mem {
        map: RefCell<HashMap<String, String>>,
        broken: bool,
        broken_delete: bool,
    }
    impl KeyStore for Mem {
        fn get(&self, p: &str) -> Result<Option<String>, String> {
            Ok(self.map.borrow().get(p).cloned())
        }
        fn set(&self, p: &str, k: &str) -> Result<(), String> {
            if self.broken {
                return Err("no secret service".into());
            }
            self.map.borrow_mut().insert(p.into(), k.into());
            Ok(())
        }
        fn delete(&self, p: &str) -> Result<(), String> {
            if self.broken_delete {
                return Err("keychain locked".into());
            }
            self.map.borrow_mut().remove(p);
            Ok(())
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ec-cred-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("ec").join("config.json")
    }

    #[test]
    fn api_url_table() {
        for ok in [
            "https://api.energyconnecter.ai/v1/public",
            "https://example.com/x/",
            "http://127.0.0.1:8080/v1/public",
            "http://localhost:3000/v1/public",
            "http://[::1]:3000/v1/public",
            "HTTP://LOCALHOST/v1",
        ] {
            assert!(check_api_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://example.com",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "http://localhost@evil.com/",
            "http://evil.com/localhost",
            "http://[::1].evil.com",
            "ftp://localhost",
            "localhost:3000",
            "https://",
        ] {
            let e = check_api_url(bad).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Usage, "{bad}");
        }
        assert_eq!(check_api_url("https://x.io/v1/").unwrap(), "https://x.io/v1");
        assert_eq!(api_host("http://[::1]:3000/v1"), "[::1]");
        assert_eq!(api_host(DEFAULT_API_URL), DEFAULT_HOST);
    }

    #[test]
    fn key_resolution_precedence() {
        let path = scratch("prec");
        let mut cfg = Config::load(&path);
        let store = Mem::default();
        cfg.set_profile("default", "ec_live_d", None, Storage::File, Some("ec_live_default"));
        cfg.set_profile("work", "ec_live_w", None, Storage::File, Some("ec_live_work"));
        cfg.set_profile("sandbox", "ec_test_s", None, Storage::Keychain, None);
        store.set("sandbox", "ec_test_box").unwrap();

        let r = |env: Option<&str>, sel: &str, sb: bool| resolve_key(env, sel, sb, &store, &cfg).map_err(|e| e.code);
        assert_eq!(r(Some("ec_live_env"), "work", false).unwrap(), "ec_live_env");
        assert_eq!(r(None, "work", false).unwrap(), "ec_live_work");
        assert_eq!(r(None, "missing", false).unwrap(), "ec_live_default");
        assert_eq!(r(None, "default", false).unwrap(), "ec_live_default");
        assert_eq!(r(None, "sandbox", true).unwrap(), "ec_test_box");
        assert_eq!(r(Some(""), "work", false).unwrap(), "ec_live_work");
        // --sandbox never sends a live key, from the environment or from default.
        assert_eq!(r(Some("ec_live_env"), "sandbox", true).unwrap_err(), "SANDBOX_KEY");
        assert_eq!(r(None, "nope", true).unwrap_err(), "SANDBOX_KEY");
        assert_eq!(
            resolve_key(None, "x", false, &store, &Config::load(&scratch("empty"))).unwrap_err().code,
            "NO_CREDENTIAL"
        );
    }

    #[test]
    fn the_keychain_service_defaults_and_can_be_overridden() {
        assert_eq!(service_from(None), "energyconnect-cli");
        assert_eq!(service_from(Some(String::new())), "energyconnect-cli");
        assert_eq!(service_from(Some("ec-test-1".into())), "ec-test-1");
        assert_eq!(service_from(Some("energyconnect-cli-staging".into())), "energyconnect-cli-staging");
        assert_eq!(service_from(Some("chrome".into())), "energyconnect-cli");
        assert_eq!(service_from(Some("my-ec-test-1".into())), "energyconnect-cli");
    }

    #[test]
    fn selected_profile_order() {
        assert_eq!(selected_profile(Some("a"), true, Some("b")), "a");
        assert_eq!(selected_profile(None, true, Some("b")), "sandbox");
        assert_eq!(selected_profile(None, false, Some("b")), "b");
        assert_eq!(selected_profile(None, false, None), "default");
    }

    #[test]
    fn key_prefix_rules() {
        assert!(check_key_prefix("ec_live_x", false).is_ok());
        assert!(check_key_prefix("ec_test_x", false).is_ok());
        assert!(check_key_prefix("sk_x", false).is_err());
        assert!(check_key_prefix("ec_live_x", true).is_err());
        assert!(check_key_prefix("ec_test_x", true).is_ok());
    }

    #[test]
    fn keychain_store_keeps_the_key_out_of_the_config() {
        let path = scratch("kc");
        let mut cfg = Config::load(&path);
        let store = Mem::default();
        let w = store_key("default", "ec_live_secret", "ec_live_sec", None, false, &store, &mut cfg).unwrap();
        assert!(w.is_none());
        assert_eq!(store.get("default").unwrap().as_deref(), Some("ec_live_secret"));
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("ec_live_secret"), "{on_disk}");
        assert!(on_disk.contains("keychain"));
    }

    #[test]
    fn no_keychain_stores_nothing_unless_insecure() {
        let path = scratch("nokc");
        let mut cfg = Config::load(&path);
        let store = Mem { broken: true, ..Mem::default() };
        let e = store_key("default", "ec_live_secret", "p", None, false, &store, &mut cfg).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth);
        assert!(e.message.contains("EC_API_KEY") && e.message.contains("--insecure-storage"));
        assert!(!path.exists());
        let w = store_key("default", "ec_live_secret", "p", None, true, &store, &mut cfg).unwrap();
        assert!(w.unwrap().contains("warning"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(Config::load(&path).file_key("default").as_deref(), Some("ec_live_secret"));
    }

    #[test]
    fn logout_removes_the_keychain_entry_and_keeps_the_profile_when_it_cannot() {
        let path = scratch("logout");
        let mut cfg = Config::load(&path);
        let store = Mem::default();
        store_key("work", "ec_live_secret", "p", None, false, &store, &mut cfg).unwrap();
        let locked = Mem { broken_delete: true, ..Mem::default() };
        locked.map.borrow_mut().insert("work".into(), "ec_live_secret".into());
        let e = logout("work", &locked, &mut cfg).unwrap_err();
        assert!(e.message.contains("still stored"), "{}", e.message);
        assert!(cfg.has_profile("work") && locked.get("work").unwrap().is_some());
        assert!(logout("work", &store, &mut cfg).unwrap().is_none());
        assert!(store.get("work").unwrap().is_none());
        assert!(!Config::load(&path).has_profile("work"));
    }

    #[test]
    fn a_file_stored_logout_finishes_and_warns_only_when_the_stray_delete_fails() {
        let path = scratch("logout-file");
        let mut cfg = Config::load(&path);
        let store = Mem::default();
        store_key("work", "ec_live_secret", "p", None, true, &store, &mut cfg).unwrap();
        let locked = Mem { broken_delete: true, ..Mem::default() };
        let warning = logout("work", &locked, &mut cfg).unwrap().expect("a failed stray delete warns");
        assert!(!cfg.has_profile("work") && !Config::load(&path).has_profile("work"));
        for want in ["work", "energyconnect-cli", "may remain", "remove it in your OS keychain app"] {
            assert!(warning.contains(want), "{want} missing from {warning}");
        }
        assert!(!warning.contains("ec_live_secret"));
        // No entry at all (and no profile): silent.
        assert!(logout("work", &store, &mut cfg).unwrap().is_none());
        // A corrupt or missing config is an unknown profile: same rule.
        let mut empty = Config::load(&scratch("logout-none"));
        assert!(logout("ghost", &locked, &mut empty).unwrap().is_some());
        assert!(logout("ghost", &store, &mut empty).unwrap().is_none());
    }

    #[test]
    fn remove_profile_forgets_it() {
        let path = scratch("rm");
        let mut cfg = Config::load(&path);
        cfg.set_profile("work", "p", None, Storage::Keychain, None);
        assert!(cfg.remove_profile("work"));
        assert!(!cfg.remove_profile("work"));
        assert!(!cfg.has_profile("work"));
    }
}
