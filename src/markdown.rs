//! Keeps clients from reading the text of emails as Markdown, with which a
//! sender could hide where a link leads. Runelink's is a small subset, where a
//! backslash only escapes some characters, and not itself.

/// The text of an email, or a part of it.
#[derive(Default)]
pub struct Markdown {
    pub text: String,
    /// Whether it shows something other than links and images without text.
    pub has_text: bool,
    /// Whether nothing is missing.
    pub is_all: bool,
    /// Whether something is missing because there was no room for it.
    pub is_full: bool,
}

/// Escape text to show as it is. Only its quotes and lists still look like some,
/// which the bot writes as well.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let start = escaped.len();
        escape_piece(line, &mut escaped);
        escape_start(&mut escaped, start);
    }
    escaped
}

/// Escape a part of a line, and add it to what is before it.
pub fn escape_piece(text: &str, escaped: &mut String) {
    let mut is_url = false;
    let mut before = ' ';
    // What is before a run of underscores
    let mut before_run = ' ';
    for (at, c) in text.char_indices() {
        let rest = &text[at..];
        if starts_url(rest, before) {
            is_url = true;
        } else if c.is_whitespace() || matches!(c, '<' | '>' | '"') {
            is_url = false;
        }
        let is_mark = match c {
            '*' | '[' | ']' | '`' | '|' => true,
            // There may be marks around it
            '~' => {
                matches!(before, '~' | '\\')
                    || rest.starts_with("~~")
                    || at == 0
                    || rest.len() == 1
            }
            // In a word, they can't start anything
            '_' => !before_run.is_ascii_alphanumeric(),
            _ => false,
        };
        if !is_mark {
            escaped.push(c);
        } else if is_url {
            // A backslash would become a part of it
            escaped.push_str(&format!("%{:02X}", u32::from(c)));
        } else {
            escaped.extend(['\\', c]);
        }
        before = c;
        if c != '_' {
            before_run = c;
        }
    }
}

/// Escape what would start a heading in the line that starts at `start`, and is
/// escaped otherwise.
pub fn escape_start(text: &mut String, start: usize) {
    let line = text_of_blocks(&text[start..]);
    let at = text.len() - line.len();
    if starts_block(line) {
        text.insert(at, '\\');
    } else if line.strip_prefix('\\').is_some_and(starts_block)
        && let Some(space) = line.find(' ')
    {
        // Clients drop this backslash, which another one can't prevent, but
        // only if a normal space follows the mark
        text.replace_range(at + space..=at + space, "\u{a0}");
    }
}

/// The rest of a line after the marks of the quotes and lists it is in.
fn text_of_blocks(line: &str) -> &str {
    let mut rest = line;
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        let after_number =
            rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let is_number = (1..=3).contains(&(rest.len() - after_number.len()));
        let inner = if is_number {
            after_number.strip_prefix(". ")
        } else {
            rest.strip_prefix("> ").or_else(|| rest.strip_prefix("- "))
        };
        match inner {
            Some(inner) => rest = inner,
            None => return rest,
        }
    }
}

/// Whether text starts with the mark of a quote, a list, or a heading.
fn starts_block(text: &str) -> bool {
    ["> ", "- ", "# ", "## ", "### "]
        .iter()
        .any(|mark| text.starts_with(mark))
}

/// Whether a link starts here, given what is before it.
fn starts_url(text: &str, before: char) -> bool {
    let starts_with = |start: &str| {
        text.as_bytes()
            .get(..start.len())
            .is_some_and(|it| it.eq_ignore_ascii_case(start.as_bytes()))
    };
    starts_with("https://")
        || starts_with("http://")
        || starts_with("www.") && !before.is_alphanumeric()
}

/// Whether a word has a link that starts with its protocol, or with `www.`.
pub fn has_url(word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    ["http://", "https://", "www."]
        .iter()
        .any(|start| word.contains(start))
}

/// Leave out a link at the end of a text that goes on, since a part of it can
/// lead somewhere else.
pub fn without_last_link(text: &str) -> &str {
    let before =
        text.trim_end_matches(|c: char| !c.is_whitespace() && c != '"');
    if text[before.len()..].contains(['.', ':', '@']) {
        before
    } else {
        text
    }
}

/// Whether a text has something to see, other than characters that only change
/// how others look.
pub fn has_text(text: &str) -> bool {
    text.contains(|c: char| {
        !c.is_whitespace()
            && !c.is_control()
            && !is_invisible(c)
            && !matches!(c, '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}')
    })
}

/// Characters that emails use to pad their previews, or that could hide or
/// reorder text.
pub fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            // Such as tags and variation selectors, which can spell out
            // instructions that only agents read
            | '\u{e0000}'..='\u{e0fff}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_shows_as_it_is() {
        for (text, escaped) in [
            ("2*3*4 = 24", r"2\*3\*4 = 24"),
            ("||hidden|| ~~x~~ ~5", r"\|\|hidden\|\| \~\~x\~\~ ~5"),
            (
                "[bank.example](https://evil.example)",
                r"\[bank.example\](https://evil.example)",
            ),
            ("a_b_c __d__ _e_", r"a_b_c \_\_d__ \_e_"),
            ("`a`\n```\nb\n```", "\\`a\\`\n\\`\\`\\`\nb\n\\`\\`\\`"),
            // Backslashes can't be escaped, but then don't escape others
            (r"\*a\* C:\x", r"\\*a\\* C:\x"),
            (r"C:\~a", r"C:\\~a"),
            (
                "\\> a b\n- \\## c\na \\- b",
                "\\>\u{a0}a b\n- \\##\u{a0}c\na \\- b",
            ),
            ("# a\n  ## b\n#c #\n#", "\\# a\n  \\## b\n#c #\n#"),
            // These stay, but nothing else in them does
            (
                "> # a\n> > *b*\n- c\n1. ### d",
                "> \\# a\n> > \\*b\\*\n- c\n1. \\### d",
            ),
        ] {
            assert_eq!(escape(text), escaped, "{text}");
        }
    }

    #[test]
    fn links_still_work() {
        for (text, escaped) in [
            ("https://a.b/c_d?e_f=~g", "https://a.b/c_d?e_f=~g"),
            (
                "(HTTPS://a.b/_c_/*||[d])",
                "(HTTPS://a.b/%5Fc_/%2A%7C%7C%5Bd%5D)",
            ),
            ("https://a.b/\n*c*", "https://a.b/\n\\*c\\*"),
            ("<https://a.b/>*c*", r"<https://a.b/>\*c\*"),
            ("www.x.com/_a_ _b_", r"www.x.com/%5Fa_ \_b_"),
            ("awww. _b_", r"awww. \_b_"),
        ] {
            assert_eq!(escape(text), escaped, "{text}");
        }
    }
}
