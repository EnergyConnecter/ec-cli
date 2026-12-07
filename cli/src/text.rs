//! Cleaning of API text before it reaches a terminal (`ec`) or a model (`ec mcp`).

/// Strip C0, DEL and C1 control characters (ESC, CSI starters, CR, tab and newline
/// included), so API text cannot move the cursor, recolor the screen or fake a row.
pub fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && !is_invisible(*c)).collect()
}

/// Characters that reorder or hide text without being control characters: bidi embeddings,
/// overrides and isolates, zero-width characters, the BOM, and the line and paragraph separators.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// Like `clean`, but keeps newlines, for our own multi-line messages.
pub fn clean_lines(s: &str) -> String {
    s.split('\n').map(clean).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_c0_del_and_c1() {
        let dirty = "a\u{1b}[31mred\u{9b}2Jb\u{7}\r\n\t\u{7f}\u{85}c";
        assert_eq!(clean(dirty), "a[31mred2Jbc");
    }

    #[test]
    fn clean_strips_bidi_zero_width_and_separators() {
        let dirty = "a\u{202E}b\u{202A}\u{202C}\u{2066}\u{2069}\u{200B}\u{200D}\u{200F}\u{FEFF}\u{2028}\u{2029}c";
        assert_eq!(clean(dirty), "abc");
    }
}
