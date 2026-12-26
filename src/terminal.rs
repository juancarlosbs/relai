//! Making untrusted text safe to print on a terminal.

/// Replaces control characters (escape sequences, tabs, newlines) with
/// spaces and collapses whitespace, so session data can't drive the terminal
/// or break line- and tab-delimited output.
pub fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
