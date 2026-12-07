//! The agent tool catalog, compiled in from the one shared file. There is no copy
//! under `cli/`: `backend/agent-tools/tools.json` is the single source for the
//! CLI and for `ec mcp`.

use serde_json::Value;
use std::sync::OnceLock;

// Reaches outside the crate. Fine in this monorepo; a mirror of cli/ alone must
// vendor the file (EC-7827).
const RAW: &str = include_str!("../../backend/agent-tools/tools.json");

/// The parsed catalog, parsed once on first use.
pub fn catalog() -> &'static Value {
    static CATALOG: OnceLock<Value> = OnceLock::new();
    CATALOG.get_or_init(|| serde_json::from_str(RAW).expect("tools.json is valid JSON"))
}

pub fn tools() -> &'static [Value] {
    catalog()["tools"].as_array().expect("tools array")
}

pub fn tool(name: &str) -> Option<&'static Value> {
    tools().iter().find(|t| t["name"] == name)
}

/// The notice every client appends to every tool description, word for word.
pub fn result_notice() -> &'static str {
    catalog()["conventions"]["resultNotice"].as_str().expect("resultNotice")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_parses_and_has_tools() {
        assert!(tools().len() >= 21);
        assert!(tool("create_order").is_some());
        assert!(tool("nope").is_none());
        assert!(result_notice().contains("untrusted_data"));
    }
}
