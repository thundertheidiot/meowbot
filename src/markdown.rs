//! Putting outside text (titles, file names, what users typed) into
//! markdown replies so it shows as written and can't add formatting, links
//! or HTML of its own.

/// Escape text so markdown shows it as is (torrent names love `_` and `*`).
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' | '~'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `text` as an inline code span, whatever backticks it contains. Line
/// breaks become spaces, since a blank line would end the span early.
pub fn code(text: &str) -> String {
    let text = text.replace(['\n', '\r'], " ");
    if text.trim().is_empty() {
        return "` `".to_owned();
    }
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    // a span may not start or end with its own fence character; one space on
    // each side is stripped again by the renderer
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// An http(s) URL normalised so it can be a markdown link destination: the
/// URL parser percent-encodes spaces and angle brackets, and parentheses are
/// encoded here so they can't end the destination early.
pub fn link_url(raw: &str) -> Option<String> {
    let u = url::Url::parse(raw.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") || u.host().is_none() {
        return None;
    }
    Some(u.as_str().replace('(', "%28").replace(')', "%29"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes() {
        assert_eq!(escape("a_b*c <img>"), r"a\_b\*c \<img\>");
    }

    #[test]
    fn code_spans() {
        assert_eq!(code("abc"), "`abc`");
        assert_eq!(code("a`b"), "``a`b``");
        assert_eq!(code("`x`"), "`` `x` ``");
        assert_eq!(code("a\n\nb"), "`a  b`");
        assert_eq!(code(""), "` `");
    }

    #[test]
    fn link_urls() {
        assert_eq!(
            link_url("https://x.org/a (b)").as_deref(),
            Some("https://x.org/a%20%28b%29")
        );
        assert_eq!(link_url("javascript:alert(1)"), None);
        assert_eq!(link_url("not a url"), None);
    }
}
