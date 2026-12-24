//! A bound on TOML nesting, computed without recursion.
//!
//! `toml` limits brackets and dotted keys separately, but every inline table can
//! hold a dotted key, so a few KB describe thousands of nested tables. Parsing,
//! converting and dropping such a tree all recurse, and overflowing the stack
//! aborts the process. Check this bound before parsing remote text.

/// An upper bound on the nesting of tables and arrays in `text`, also for the
/// partial tree the parser builds from an invalid document.
///
/// Let `keys` be the longest dotted path and `brackets` the deepest bracket. A
/// `[[header]]` nests at most a table and an array per segment, its key adds
/// `keys` tables, and each bracket adds itself and one more dotted key.
pub(super) fn toml(text: &str) -> usize {
    let bytes = text.strip_prefix('\u{feff}').unwrap_or(text).as_bytes();
    let mut open = Vec::new();
    let (mut brackets, mut dots, mut keys) = (0, 0, 1);
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let rest = &bytes[at..];
        let until = |stop: &[u8]| {
            rest.iter()
                .position(|b| stop.contains(b))
                .unwrap_or(rest.len())
        };
        at += match byte {
            b'"' | b'\'' => string(rest),
            b'#' => until(b"\r\n"),
            b' ' | b'\t' => 1,
            b'.' => {
                dots += 1;
                keys = keys.max(dots + 1);
                1
            }
            b'=' | b',' | b'\r' | b'\n' | b'[' | b']' | b'{' | b'}' => {
                dots = 0;
                match byte {
                    b'[' => open.push(b']'),
                    b'{' => open.push(b'}'),
                    // A closer that matches nothing closes nothing.
                    _ if open.last() == Some(&byte) => {
                        open.pop();
                    }
                    _ => {}
                }
                brackets = brackets.max(open.len());
                1
            }
            // As in the parser, a quote inside a bare word opens no string.
            _ => until(b".=,[]{} \t#\r\n"),
        };
    }
    // One more for the document itself, and one for a value the parser invents
    // when it recovers from a stray closer.
    3 * keys + brackets * (keys + 1) + 2
}

/// The length of the string token at the start of `rest`, including its quotes.
/// Unterminated strings end where the parser ends them.
fn string(rest: &[u8]) -> usize {
    let quote = rest[0];
    let delimiter = [quote; 3];
    let multiline = rest.starts_with(&delimiter);
    let mut at = if multiline { 3 } else { 1 };
    while let Some(&byte) = rest.get(at) {
        if byte == b'\\' && quote == b'"' {
            at += 1 + usize::from(matches!(rest.get(at + 1), Some(b'\\' | b'"')));
        } else if multiline && rest[at..].starts_with(&delimiter) {
            // Up to two more quotes belong to the content.
            let extra = rest[at + 3..].iter().take(2);
            return at + 3 + extra.take_while(|&&b| b == quote).count();
        } else if !multiline && byte == quote {
            return at + 1;
        } else if !multiline && byte == b'\n' {
            return at;
        } else {
            at += 1;
        }
    }
    rest.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::toml::de::{DeTable, DeValue};

    fn depth(value: &DeValue<'_>) -> usize {
        match value {
            DeValue::Table(table) => table_depth(table),
            DeValue::Array(array) => {
                1 + array
                    .iter()
                    .map(|v| depth(v.get_ref()))
                    .max()
                    .unwrap_or_default()
            }
            _ => 0,
        }
    }

    fn table_depth(table: &DeTable<'_>) -> usize {
        1 + table
            .values()
            .map(|v| depth(v.get_ref()))
            .max()
            .unwrap_or_default()
    }

    /// The depth of the tree that the parser builds, and whether it is valid.
    fn parsed(text: &str) -> (usize, bool) {
        let (table, errors) = DeTable::parse_recoverable(text);
        (table_depth(table.get_ref()), errors.is_empty())
    }

    #[test]
    fn bound_covers_every_combination_of_headers_keys_and_brackets() {
        let path = |n: usize| ["k"; 6][..n].join(".");
        let hiding = [
            "",
            "s = \"\\\\\"\n",
            "s = \"\"\"a\\\"\"\"\"\" # \"\n",
            "s = '''a'''''\n",
            "'\"' = '#'\n",
        ];
        for prefix in hiding {
            for header in 0..=6 {
                for key in 1..=5 {
                    for shape in ["", "[", "{", "{{", "[{", "{[", "[[{{", "{{[[{"] {
                        // `[[k]]` and `[[k.k]]` in turn make each segment an array.
                        let mut text = prefix.to_owned();
                        for n in 1..=header {
                            text += &format!("[[{}]]\n", path(n));
                        }
                        text += &format!("x.{} = ", path(key));
                        let mut close = String::new();
                        for open in shape.chars() {
                            if open == '{' {
                                text += &format!("{{ x.{} = ", path(key));
                                close.insert_str(0, " }");
                            } else {
                                text.push('[');
                                close.insert(0, ']');
                            }
                        }
                        text += &format!("1.5{close}\n");
                        let (actual, valid) = parsed(&text);
                        assert!(valid, "{text}");
                        let tables = shape.matches('{').count() * (key + 1);
                        let arrays = shape.matches('[').count();
                        assert_eq!(actual, 1 + 2 * header + key + tables + arrays, "{text}");
                        assert!(toml(&text) >= actual, "{text}");
                    }
                }
            }
        }
    }

    #[test]
    fn stray_closers_do_not_lower_the_bound() {
        for (open, levels) in [("[}", 1), ("{b=[}", 2)] {
            let text = format!("a = {}", open.repeat(30));
            let (actual, valid) = parsed(&text);
            assert!(!valid && actual > 30 * levels, "{actual} levels in {text}");
            assert!(toml(&text) >= actual, "{text}");
        }
    }

    /// Error recovery also builds a tree, so the bound must hold for any text.
    #[test]
    fn bound_covers_arbitrary_token_sequences() {
        const TOKENS: &[&str] = &[
            ".",
            ".",
            "a",
            "a.b.c.d",
            "a.b = ",
            "a = {",
            "{b.b.b=",
            "[",
            "[",
            "]",
            "{",
            "{",
            "}",
            "}",
            "=",
            "=",
            ",",
            "\n",
            "\n",
            "\n[a.b]\n",
            "\n[[a]]\n",
            "\n[[a.b.c]]\n",
            "\r",
            "\r\n",
            " ",
            "\t",
            "#",
            "\"",
            "\"",
            "'",
            "'",
            "\"\"\"",
            "'''",
            "\\",
            "\\\"",
            "é",
            "\u{feff}",
            "\"#\"",
            "'\"'",
            "1.5",
        ];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as usize % n
        };
        let (mut valid, mut deep) = (0, 0);
        for _ in 0..60_000 {
            let text: String = (0..1 + next(24))
                .map(|_| TOKENS[next(TOKENS.len())])
                .collect();
            let (actual, ok) = parsed(&text);
            assert!(toml(&text) >= actual, "{actual} levels in {text:?}");
            valid += usize::from(ok);
            deep += usize::from(actual >= 8);
        }
        assert!(valid > 200 && deep > 200, "{valid} valid, {deep} deep");
    }
}
