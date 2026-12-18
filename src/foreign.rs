//! Text that a worker or another program wrote, or that names a file, made safe
//! to show. Whoever reads it has to see all of it, and to see that it is not ours.

/// How many characters of a reason fit into a table or a message.
const MAX_REASON: usize = 500;

/// What a terminal obeys or no reader sees: control characters, marks that turn
/// the direction of text, and what Unicode calls "default ignorable".
pub(crate) fn is_hidden(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\t'))
        || matches!(
            c,
            '\u{ad}'
                | '\u{34f}'
                | '\u{61c}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

/// The text without hidden characters. Every kind of line break becomes `\n`.
pub(crate) fn visible(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace(
            ['\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'],
            "\n",
        )
        .replace(is_hidden, "")
}

/// Puts `instead` for every `<` that could start a tag. AI tools mark their own
/// messages to a model with tags.
fn untag(text: &str, instead: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        let tag = |next: &char| next.is_alphabetic() || matches!(next, '/' | '!' | '?');
        match c {
            '<' if rest.peek().is_some_and(tag) => out.push_str(instead),
            _ => out.push(c),
        }
    }
    out
}

/// The same for Markdown, where the reader gets the `<` back.
pub(crate) fn without_tags(text: &str) -> String {
    untag(text, "&lt;")
}

/// For one line of ours. Such a line is also shown where nothing decodes `&lt;`.
pub(crate) fn line(text: &str) -> String {
    let text = visible(text);
    untag(&text.split_whitespace().collect::<Vec<_>>().join(" "), "‹")
}

/// A [`line`] that says why something went wrong.
pub(crate) fn reason(text: &str) -> String {
    let text = line(text);
    match text.char_indices().nth(MAX_REASON) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text,
    }
}

/// The name of a file. What is wrong with it stays in sight.
pub(crate) fn name(name: &str) -> String {
    let odd = |c: char| is_hidden(c) || c.is_control();
    untag(&name.replace(odd, "?"), "‹")
}

/// Text of any length as a Markdown quote: none of its lines can pass for ours.
pub(crate) fn quote(text: &str) -> String {
    let text = without_tags(&visible(text));
    let line = |line: &str| match line {
        "" => ">".to_string(),
        line => format!("> {line}"),
    };
    text.trim().lines().map(line).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_text_keeps_its_words_and_loses_its_tricks() {
        let text = "a\u{1b}[31m < b\r\n\tVec<u8>\r## Tests\u{2028}x\u{200b}y <- z\u{e0041}\u{7}";
        assert_eq!(visible(text), "a[31m < b\n\tVec<u8>\n## Tests\nxy <- z");
        assert_eq!(
            quote(text),
            "> a[31m < b\n> \tVec&lt;u8>\n> ## Tests\n> xy <- z"
        );
        assert_eq!(quote("\na\n\nb\n"), "> a\n>\n> b");
        assert_eq!(line(text), "a[31m < b Vec‹u8> ## Tests xy <- z");
        assert_eq!(line("</data><!-- x"), "‹/data>‹!-- x");
        assert_eq!(name("a\nb\t\u{202e}c<d"), "a?b??c‹d");
        assert_eq!(reason(&"ä".repeat(501)).chars().count(), 503);
    }
}
