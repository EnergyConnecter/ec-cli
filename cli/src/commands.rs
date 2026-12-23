//! The command table: which catalog tool each `ec <resource> <verb>` runs, which
//! response properties its table shows, and which catalog tools wait for a later slice.

pub struct Command {
    pub resource: &'static str,
    pub verb: &'static str,
    pub tool: &'static str,
    /// Response properties shown as table columns (dotted for a nested one).
    /// Empty: a single record, shown as key and value.
    pub columns: &'static [&'static str],
    /// The tool property taken as a positional argument instead of a flag.
    pub positional: Option<&'static str>,
}

const fn cmd(
    resource: &'static str,
    verb: &'static str,
    tool: &'static str,
    columns: &'static [&'static str],
    positional: Option<&'static str>,
) -> Command {
    Command { resource, verb, tool, columns, positional }
}

pub const COMMANDS: &[Command] = &[
    cmd("auth", "status", "whoami", &[], None),
    cmd(
        "partners",
        "find",
        "find_partner",
        &["id", "status", "fromCompany.name", "toCompany.name", "paymentTerms"],
        None,
    ),
    cmd("locations", "list", "list_locations", &["id", "name", "city", "state", "zip", "isActive"], None),
    cmd(
        "orders",
        "list",
        "list_orders",
        &["id", "status", "orderType", "urgency", "requestedDate", "poNumber", "destinationCity", "destinationState"],
        None,
    ),
    cmd("orders", "get", "get_order", &[], Some("id")),
    cmd("orders", "create", "create_order", &[], None),
    cmd("orders", "cancel", "cancel_order", &[], Some("id")),
    cmd("bids", "list", "list_bids", BID_COLUMNS, Some("id")),
    cmd("bids", "accept", "accept_bid", BID_COLUMNS, Some("id")),
    cmd("prices", "rack", "get_rack_prices", &["terminalId", "product", "price", "unit", "effectiveAt"], None),
    cmd(
        "prices",
        "spot",
        "get_supplier_spot_prices",
        &["supplierName", "terminalName", "product", "price", "unit", "effectiveAt"],
        None,
    ),
    cmd(
        "loads",
        "list",
        "list_load_board",
        &["id", "status", "urgency", "requestedDate", "destinationCity", "destinationState", "postedBy"],
        None,
    ),
    cmd("loads", "bid", "bid_on_load", &[], Some("id")),
    cmd("loads", "accept", "accept_load", &[], Some("id")),
    cmd("loads", "dispatch", "dispatch_load", &[], Some("id")),
    cmd("loads", "pickup", "confirm_pickup", &[], Some("id")),
    cmd("loads", "deliver", "submit_delivery", &[], Some("id")),
    cmd("deliveries", "list", "list_deliveries", &["id", "status"], None),
    cmd("invoices", "list", "list_invoices", &["id", "invoiceNumber", "status", "total", "dueDate", "orderId"], None),
    cmd("invoices", "get", "get_invoice", &[], Some("id")),
    cmd("invoices", "pdf", "get_invoice_pdf", &[], Some("id")),
    cmd("invoices", "issue", "issue_invoice", &[], Some("id")),
    cmd("invoices", "mark-paid", "mark_invoice_paid", &[], Some("id")),
];

/// The bid properties shown as table columns (the `toPublicBid` DTO); `accept_bid` previews a bid page.
/// `pricing` is not a bid property: `output::with_pricing` fills it from `productPricing`.
const BID_COLUMNS: &[&str] = &[
    "id",
    "status",
    "rate",
    "pricing",
    "serviceFee",
    "counterRate",
    "needsReconfirmation",
    "carrier.name",
    "createdAt",
];

/// Catalog tools with no command yet, and the ticket that adds them.
/// An entry may name a tool the embedded catalog does not carry yet: the API
/// repo checks this crate against its own tree before the contract PR lands here.
pub const NOT_YET: &[(&str, &str)] = &[
    ("list_recurring_orders", "EC-7897"),
    ("pause_recurring_order", "EC-7897"),
    ("resume_recurring_order", "EC-7897"),
];

pub fn find(resource: &str, verb: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.resource == resource && c.verb == verb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_core::catalog;
    use serde_json::Value;
    use std::collections::BTreeSet;

    #[test]
    fn every_catalog_tool_is_in_exactly_one_of_commands_or_not_yet() {
        let mut seen: Vec<&str> = COMMANDS.iter().map(|c| c.tool).collect();
        seen.extend(NOT_YET.iter().map(|r| r.0));
        let unique: BTreeSet<&str> = seen.iter().copied().collect();
        assert_eq!(unique.len(), seen.len(), "a tool appears twice: {seen:?}");
        let catalog_names: BTreeSet<&str> = catalog::tools().iter().filter_map(|t| t["name"].as_str()).collect();
        let missing: Vec<&&str> = catalog_names.difference(&unique).collect();
        assert!(missing.is_empty(), "catalog tools in neither COMMANDS nor NOT_YET: {missing:?}");
        // A command must map to a real tool; only NOT_YET may run ahead of the embedded catalog.
        for c in COMMANDS {
            assert!(catalog_names.contains(c.tool), "{} is not in the catalog", c.tool);
        }
    }

    #[test]
    fn every_confirmation_tool_is_mapped_and_reads_then_writes() {
        for t in catalog::tools().iter().filter(|t| t.get("confirmation").is_some()) {
            let name = t["name"].as_str().unwrap();
            assert!(COMMANDS.iter().any(|c| c.tool == name), "{name} has no command");
            let ops = t["operations"].as_array().unwrap();
            assert_eq!(ops.len(), 2, "{name}: a preview read, then the write");
            assert_eq!(ops[0]["method"], "GET", "{name}");
            assert_ne!(ops[1]["method"], "GET", "{name}");
        }
    }

    // ── table columns are pinned to the spec's response property names ──

    fn spec() -> Value {
        serde_json::from_str(include_str!("../../contract/openapi.public.json")).unwrap()
    }

    fn deref(spec: &Value, mut s: Value) -> Value {
        while let Some(r) = s["$ref"].as_str() {
            s = spec.pointer(r.trim_start_matches('#')).unwrap_or_else(|| panic!("ref {r}")).clone();
        }
        s
    }

    /// The schema of one record a command shows: the list item (also of a bare array `data`, which `accept_bid`
    /// previews), or the single `data`.
    fn record_schema(spec: &Value, tool: &Value) -> Value {
        let op = &tool["operations"][0];
        let path = op["path"].as_str().unwrap();
        let method = op["method"].as_str().unwrap().to_lowercase();
        let root = deref(
            spec,
            spec["paths"][path][&method]["responses"]["200"]["content"]["application/json"]["schema"].clone(),
        );
        let data = deref(spec, root["properties"]["data"].clone());
        match tool["envelope"].as_str() {
            Some("meta") | Some("bare") => deref(spec, data["items"].clone()),
            Some("board") => deref(spec, deref(spec, data["properties"]["loads"].clone())["items"].clone()),
            _ if data["type"] == "array" => deref(spec, data["items"].clone()),
            _ => data,
        }
    }

    #[test]
    fn table_columns_are_properties_of_the_spec_response() {
        let spec = spec();
        for c in COMMANDS {
            let tool = catalog::tool(c.tool).unwrap();
            let record = record_schema(&spec, tool);
            for col in c.columns {
                // output::with_pricing fills `pricing` from `productPricing`, so the spec carries that.
                let col = if *col == "pricing" { "productPricing" } else { *col };
                let mut s = record.clone();
                for part in col.split('.') {
                    s = deref(&spec, s["properties"][part].clone());
                    assert!(!s.is_null(), "{} column {col}: no property {part} in the spec", c.tool);
                }
            }
        }
    }

    #[test]
    fn positional_is_a_required_property_of_its_tool() {
        for c in COMMANDS {
            if let Some(p) = c.positional {
                let t = catalog::tool(c.tool).unwrap();
                assert!(t["inputSchema"]["properties"][p].is_object(), "{}", c.tool);
                assert!(t["inputSchema"]["required"].as_array().unwrap().iter().any(|r| r == p), "{}", c.tool);
            }
        }
    }

    /// `ec <resource> <verb>` pairs named in a doc, for the known resources.
    fn named(doc: &str) -> BTreeSet<(String, String)> {
        let words: Vec<&str> = doc
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .filter(|w| !w.is_empty())
            .collect();
        words
            .windows(3)
            .filter(|w| {
                w[0] == "ec"
                    && ["auth", "partners", "locations", "orders", "prices", "loads", "invoices", "bids", "deliveries"]
                        .contains(&w[1])
            })
            .map(|w| (w[1].to_string(), w[2].to_string()))
            // `ec auth login` and `ec auth logout` run no catalog tool, so COMMANDS has no row for them.
            .filter(|(r, v)| !(r == "auth" && (v == "login" || v == "logout")))
            .collect()
    }

    #[test]
    fn skill_and_readme_name_exactly_the_commands() {
        let want: BTreeSet<(String, String)> =
            COMMANDS.iter().map(|c| (c.resource.to_string(), c.verb.to_string())).collect();
        for (name, doc) in [
            ("SKILL.md", include_str!("../skill/SKILL.md")),
            ("agents-snippet.md", include_str!("../skill/agents-snippet.md")),
            ("README.md", include_str!("../README.md")),
        ] {
            assert_eq!(named(doc), want, "{name} and COMMANDS disagree");
        }
    }

    #[test]
    fn the_readme_mcp_section_has_every_host_config_and_both_limits() {
        let readme = include_str!("../README.md");
        let start = readme.find("## Use with AI assistants (MCP)").expect("the MCP section");
        let rest = &readme[start + 3..];
        let section = &rest[..rest.find("\n## ").unwrap_or(rest.len())];
        for marker in [
            "claude_desktop_config.json",
            "claude mcp add",
            "[mcp_servers.",
            ".cursor/mcp.json",
            "EC_API_KEY",
            "ec auth login",
            "--sandbox",
            "does not prove that a person saw the preview",
            "auto-approve",
            "45 second",
        ] {
            assert!(section.contains(marker), "the MCP section lacks {marker:?}");
        }
    }

    #[test]
    fn exit_8_is_documented_where_exit_codes_are_listed() {
        let readme = include_str!("../README.md");
        let skill = include_str!("../skill/SKILL.md");
        let snippet = include_str!("../skill/agents-snippet.md");
        assert!(readme.lines().any(|l| l.starts_with("| 8 |")), "README exit-code table has no 8 row");
        assert!(skill.lines().any(|l| l.starts_with("- 8 ")), "SKILL exit-code list has no 8");
        assert!(snippet.contains("8 not confirmed"), "agents snippet codes line has no 8");
        for (name, doc) in [("README.md", readme), ("SKILL.md", skill)] {
            let line = doc.lines().find(|l| l.contains("stdout stays empty")).unwrap_or("");
            assert!(line.contains("exit 8"), "{name}: the stdout-stays-empty sentence must name exit 8: {line}");
        }
    }
}
