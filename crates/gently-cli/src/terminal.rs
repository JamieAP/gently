//! Shared terminal output sanitizer stripping ANSI escape sequences, C0/C1
//! controls, and Unicode directional/line-separator overrides.

/// Strip ANSI CSI/OSC/ESC sequences, C0/C1 control characters (collapsing `\n`,
/// `\r`, `\t` to spaces), and Unicode bidirectional/line-separator controls.
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{07}' {
                            break;
                        }
                        if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(next) if ('\u{20}'..='\u{7e}').contains(&next) => {
                    chars.next();
                }
                _ => {}
            }
        } else if c == '\n' || c == '\r' || c == '\t' {
            out.push(' ');
        } else if is_unsafe_terminal_char(c) {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

fn is_unsafe_terminal_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

#[cfg(test)]
mod tests {
    use super::sanitize_terminal_text;

    #[test]
    fn strips_ansi_c1_and_bidi_controls_while_preserving_utf8() {
        assert_eq!(
            sanitize_terminal_text(
                "\x1b[31mred\x1b[0m \x1b]0;title\x07\x1b]8;;https://x\x1b\\link"
            ),
            "red link"
        );
        assert_eq!(
            sanitize_terminal_text("a\u{9b}31mb\nc\rd\te"),
            "a31mb c d e"
        );
        assert_eq!(
            sanitize_terminal_text("safe\u{202e}txt\u{2066}ok\u{2028}π"),
            "safetxtokπ"
        );
        assert_eq!(sanitize_terminal_text("\x1bcreset"), "reset");
    }
}
