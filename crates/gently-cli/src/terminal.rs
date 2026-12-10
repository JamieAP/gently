//! Shared terminal output sanitizer stripping ANSI/ECMA-48 escape sequences,
//! C0/C1 controls, and Unicode directional/line-separator overrides.

/// Strip ANSI/ECMA-48 escape sequences, C0/C1 control characters (collapsing
/// `\n`, `\r`, `\t` to spaces), and Unicode bidirectional/line-separator
/// controls.
pub fn sanitize_terminal_text(input: &str) -> String {
    sanitize_with_newlines(input, false)
}

/// Variant for semantic indexing that strips ECMA-48 escapes, C0/C1 controls,
/// and bidi overrides while preserving `\n` and `\t` document formatting.
pub fn sanitize_multiline_text(input: &str) -> String {
    sanitize_with_newlines(input, true)
}

fn sanitize_with_newlines(input: &str, preserve_newlines: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();
    while i < input.len() {
        let b = bytes[i];
        if b == 0x1b {
            i = consume_esc_sequence(input, i + 1);
            continue;
        }
        let ch = input[i..].chars().next().expect("valid UTF-8 boundary");
        let next_i = i + ch.len_utf8();
        match ch {
            '\u{009b}' => {
                i = consume_csi(input, next_i);
            }
            '\u{009d}' => {
                i = consume_string_sequence(input, next_i, true);
            }
            '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                i = consume_string_sequence(input, next_i, false);
            }
            '\n' | '\t' => {
                out.push(if preserve_newlines { ch } else { ' ' });
                i = next_i;
            }
            '\r' => {
                if preserve_newlines {
                    if bytes.get(next_i) != Some(&b'\n') {
                        out.push('\n');
                    }
                } else {
                    out.push(' ');
                }
                i = next_i;
            }
            _ if is_unsafe_terminal_char(ch) => {
                i = next_i;
            }
            _ => {
                out.push(ch);
                i = next_i;
            }
        }
    }
    out
}

fn consume_esc_sequence(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    if start >= bytes.len() {
        return start;
    }
    match bytes[start] {
        b'[' => consume_csi(input, start + 1),
        b']' => consume_string_sequence(input, start + 1, true),
        b'P' | b'X' | b'^' | b'_' => consume_string_sequence(input, start + 1, false),
        0x20..=0x2f => {
            let mut idx = start + 1;
            while idx < bytes.len() && (0x20..=0x2f).contains(&bytes[idx]) {
                idx += 1;
            }
            if idx < bytes.len() && (0x30..=0x7e).contains(&bytes[idx]) {
                idx += 1;
            }
            idx
        }
        0x30..=0x7e => start + 1,
        _ => start,
    }
}

fn consume_csi(input: &str, mut idx: usize) -> usize {
    let bytes = input.as_bytes();
    while idx < bytes.len() && (0x30..=0x3f).contains(&bytes[idx]) {
        idx += 1;
    }
    // Consume CSI intermediate bytes only when immediately terminated by a valid
    // CSI final byte (0x40..=0x7E) so unterminated `ESC [31 42 errors` does not
    // swallow spaces or trailing text.
    let mut inter = idx;
    while inter < bytes.len() && (0x20..=0x2f).contains(&bytes[inter]) {
        inter += 1;
    }
    if inter > idx {
        if inter < bytes.len() && (0x40..=0x7e).contains(&bytes[inter]) {
            return inter + 1;
        }
        return idx;
    }
    if idx < bytes.len() {
        if (0x40..=0x7e).contains(&bytes[idx]) {
            return idx + 1;
        }
        if bytes[idx] == 0x18 || bytes[idx] == 0x1a {
            return idx + 1;
        }
    }
    idx
}

fn consume_string_sequence(input: &str, mut idx: usize, allow_bel: bool) -> usize {
    let bytes = input.as_bytes();
    while idx < input.len() {
        if bytes[idx] == 0x07 && allow_bel {
            return idx + 1;
        }
        if bytes[idx] == 0x18 || bytes[idx] == 0x1a {
            return idx + 1;
        }
        if bytes[idx] == 0x1b {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'\\' {
                return idx + 2;
            }
            return idx;
        }
        let ch = input[idx..].chars().next().expect("valid UTF-8 boundary");
        idx += ch.len_utf8();
        if ch == '\u{009c}' {
            return idx;
        }
    }
    idx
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
    use super::{sanitize_multiline_text, sanitize_terminal_text};

    #[test]
    fn strips_ansi_c1_and_bidi_controls_while_preserving_utf8() {
        assert_eq!(
            sanitize_terminal_text(
                "\x1b[31mred\x1b[0m \x1b]0;title\x07\x1b]8;;https://x\x1b\\link"
            ),
            "red link"
        );
        assert_eq!(sanitize_terminal_text("a\u{9b}31mb\nc\rd\te"), "ab c d e");
        assert_eq!(
            sanitize_terminal_text("safe\u{202e}txt\u{2066}ok\u{2028}π"),
            "safetxtokπ"
        );
        assert_eq!(sanitize_terminal_text("\x1bcreset"), "reset");
    }

    #[test]
    fn strips_dcs_apc_pm_sos_nf_c1_and_malformed_csi() {
        assert_eq!(sanitize_terminal_text("\x1bP+q544e\x1b\\ok"), "ok");
        assert_eq!(sanitize_terminal_text("\x1b_Gf=24,s=1;AAAA\x1b\\ok"), "ok");
        assert_eq!(sanitize_terminal_text("\x1b^private\x1b\\ok"), "ok");
        assert_eq!(sanitize_terminal_text("\x1bXsos\x1b\\ok"), "ok");
        assert_eq!(sanitize_terminal_text("\x1b(Bhi"), "hi");
        assert_eq!(sanitize_terminal_text("\x1b#8ok"), "ok");
        assert_eq!(sanitize_terminal_text("\x1b[2 qhi"), "hi");
        assert_eq!(
            sanitize_terminal_text("\x1b]0;title\u{9c}legitimate text"),
            "legitimate text"
        );
        assert_eq!(sanitize_terminal_text("\u{9d}0;spoof\u{9c}real"), "real");
        assert_eq!(
            sanitize_terminal_text("\u{90}dcs\u{9c}\u{9f}apc\u{9c}clean"),
            "clean"
        );
        assert_eq!(sanitize_terminal_text("\x1b[31\x1b[0mhello"), "hello");
        assert_eq!(sanitize_terminal_text("\x1b[31\x1b]0;fake\x07ok"), "ok");
        assert_eq!(sanitize_terminal_text("\x1b[31 42 errors"), " 42 errors");
    }

    #[test]
    fn multiline_preserves_newlines_and_tabs_only() {
        assert_eq!(
            sanitize_multiline_text("line1\r\n\t\x1b[31mline2\x1b[0m\u{202e}\n"),
            "line1\n\tline2\n"
        );
        assert_eq!(
            sanitize_multiline_text("error\rretry\r\ndone"),
            "error\nretry\ndone"
        );
        assert_eq!(sanitize_terminal_text("\x1b]0;title\x18visible"), "visible");
        assert_eq!(sanitize_terminal_text("\x1b]0;title\x1aok"), "ok");
        assert_eq!(
            sanitize_terminal_text("\x1b]0;title\x1b[31mvisible"),
            "visible"
        );
    }
}
