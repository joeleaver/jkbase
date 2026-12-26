//! What a stranger's mail server said, made fit to be quoted: one line of printable ASCII, no
//! longer than asked, with no link in it. The edge does it before it passes the words on, and the
//! server again before it keeps them, as it never relies on the edge.

/// `said` as one line of at most `most` characters. Whatever could end a line, hide text or turn it
/// around is a blank or `?`. Quotes and backslashes go too, so that in JSON it isn't longer.
pub fn plain_words(said: &str, most: usize) -> String {
    let mut out = String::new();
    // Beyond this it isn't read: blanks alone could go on for ever.
    for word in said
        .get(..said.floor_char_boundary(most.saturating_mul(4)))
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }
        let word: String = word
            .chars()
            .map(|c| match c {
                '"' => '\'',
                '\\' => '/',
                c if c.is_ascii_graphic() => c,
                _ => '?',
            })
            .collect();
        // As it is by now: a changed character can make one.
        let lower = word.to_ascii_lowercase();
        match lower.contains("://") || lower.contains("www.") {
            true => out.push_str("[link]"),
            false => out.push_str(&word),
        }
        if out.len() > most {
            break;
        }
    }
    out.truncate(most);
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_strangers_words_are_one_short_plain_line() {
        for (said, plain) in [
            ("", ""),
            (" \r\n\t ", ""),
            (
                "smtp; 550 5.1.1 no such user",
                "smtp; 550 5.1.1 no such user",
            ),
            (
                "550\r\nBcc: x@y.example\r\n\r\nhi",
                "550 Bcc: x@y.example hi",
            ),
            ("a\0b\x1b[31m\u{85}c", "a b [31m c"),
            ("\u{202e}evil \"q\" \\", "?evil 'q' /"),
            ("http:\\\\evil.example", "[link]"),
            (
                "see HTTPS://evil.example/x or (www.evil.example)",
                "see [link] or [link]",
            ),
        ] {
            assert_eq!(plain_words(said, 300), plain, "{said:?}");
        }
        assert_eq!(plain_words("abc def", 4), "abc");
        assert_eq!(plain_words("abcdef", 4), "abcd");
        assert_eq!(plain_words("abc", 0), "");
        // Cut in the middle of a character, and more than is ever read.
        assert_eq!(plain_words(&"\u{fc}".repeat(5000), 5), "?????");
        assert_eq!(plain_words(&format!("{}x", " ".repeat(5000)), 5), "");
    }
}
