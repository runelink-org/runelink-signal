//! Keeps clients from reading text from Signal as Markdown, with which someone
//! could hide where a link leads. Runelink's is a small subset, where a
//! backslash only escapes some characters, and not itself.

/// Escape text to show as it is. Only its quotes and lists still look like
/// some.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        escape_line(line, true, &mut escaped);
    }
    escaped
}

/// Escape a name, which can start a line.
pub fn escape_name(name: &str) -> String {
    let mut escaped = String::with_capacity(name.len());
    escape_line(name, false, &mut escaped);
    escaped
}

fn escape_line(line: &str, keep_blocks: bool, escaped: &mut String) {
    let text = text_of_blocks(line, keep_blocks);
    let start = line.len() - text.len();
    let mut is_url = false;
    let mut before = ' ';
    // What is before a run of underscores
    let mut before_run = ' ';
    for (at, c) in line.char_indices() {
        let rest = &line[at..];
        if starts_url(rest, before) {
            is_url = true;
        } else if c.is_whitespace() || matches!(c, '<' | '>' | '"') {
            is_url = false;
        }
        let is_mark = match c {
            '*' | '[' | ']' | '`' | '|' => true,
            '~' => before == '~' || rest.starts_with("~~"),
            // In a word, they can't start anything
            '_' => !before_run.is_ascii_alphanumeric(),
            '#' | '>' | '-' => at == start && starts_block(text),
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

/// The rest of a line after the marks of the quotes and lists it is in.
fn text_of_blocks(line: &str, keep_blocks: bool) -> &str {
    let mut rest = line;
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        let after_number =
            rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let is_number = (1..=3).contains(&(rest.len() - after_number.len()));
        let inner = if is_number {
            after_number.strip_prefix(". ")
        } else if keep_blocks {
            rest.strip_prefix("> ").or_else(|| rest.strip_prefix("- "))
        } else {
            None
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
            ("# a\n  ## b\n#c #\n", "\\# a\n  \\## b\n#c #\n"),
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

    #[test]
    fn names_start_nothing() {
        for (name, escaped) in [
            ("||A||", r"\|\|A\|\|"),
            ("> A > b", r"\> A > b"),
            ("- A", r"\- A"),
            ("1. # A", r"1. \# A"),
            ("Anna-Lena #1", "Anna-Lena #1"),
        ] {
            assert_eq!(escape_name(name), escaped);
        }
    }
}
