//! HTML sanitization and a small HTML-to-text helper.
//!
//! Incoming HTML is never stored or returned raw. `ammonia` removes scripts,
//! styles, iframes, forms and event handlers, and enforces a safe URL scheme
//! allow-list (no `javascript:` links).

use ammonia::Builder;

/// Sanitizes an HTML fragment for safe storage and display.
///
/// The policy is allow-list based: only basic formatting tags and links survive.
/// Remote images are kept as plain `<img>` tags (LetterLoom itself never loads
/// remote resources); scripts, styles, iframes, objects, embeds, forms, SVG and
/// event-handler attributes are removed.
pub fn sanitize_html(input: &str) -> String {
    let mut builder = Builder::default();
    builder
        .strip_comments(true)
        .link_rel(Some("noopener noreferrer"))
        // Explicitly make sure dangerous elements are not part of the allow-list,
        // even if ammonia's defaults change in a future release.
        .rm_tags([
            "script", "style", "iframe", "frame", "frameset", "object", "embed", "applet", "form",
            "input", "button", "select", "option", "textarea", "base", "link", "meta", "svg",
            "math", "template", "noscript",
        ]);
    builder.clean(input).to_string()
}

/// Converts (already sanitized) HTML into readable plain text.
///
/// This is intentionally small: it drops tags, turns common block boundaries
/// into newlines, and decodes the handful of HTML entities that show up in
/// ordinary mail. It is used for snippets/fallback text, never as a security
/// boundary — call `sanitize_html` first.
pub fn html_to_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '<' => {
                // Read the whole tag so block boundaries can become line breaks.
                let mut tag = String::new();
                for inner in chars.by_ref() {
                    if inner == '>' {
                        break;
                    }
                    tag.push(inner);
                }
                let trimmed = tag.trim();
                let closing = trimmed.starts_with('/');
                let name: String = trimmed
                    .trim_start_matches('/')
                    .trim_start()
                    .chars()
                    .take_while(|ch| ch.is_ascii_alphanumeric())
                    .collect::<String>()
                    .to_ascii_lowercase();
                let is_block = matches!(
                    name.as_str(),
                    "p" | "div"
                        | "br"
                        | "li"
                        | "tr"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "blockquote"
                        | "pre"
                        | "table"
                        | "ul"
                        | "ol"
                        | "section"
                        | "article"
                        | "header"
                        | "footer"
                        | "hr"
                );
                if name == "br" {
                    out.push('\n');
                } else if is_block {
                    if name == "li" && !closing {
                        out.push_str("\n- ");
                    } else {
                        out.push('\n');
                    }
                }
            }
            '&' => {
                let mut entity = String::new();
                while let Some(&next) = chars.peek() {
                    if next == ';' || entity.len() > 10 {
                        break;
                    }
                    if !next.is_ascii_alphanumeric() && next != '#' {
                        break;
                    }
                    entity.push(next);
                    chars.next();
                }
                if chars.peek() == Some(&';') {
                    chars.next();
                    match entity.as_str() {
                        "amp" => out.push('&'),
                        "lt" => out.push('<'),
                        "gt" => out.push('>'),
                        "quot" => out.push('"'),
                        "apos" | "#39" => out.push('\''),
                        "nbsp" => out.push(' '),
                        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                            if let Ok(code) = u32::from_str_radix(&entity[2..], 16) {
                                if let Some(ch) = char::from_u32(code) {
                                    out.push(ch);
                                }
                            }
                        }
                        _ if entity.starts_with('#') => {
                            if let Ok(code) = entity[1..].parse::<u32>() {
                                if let Some(ch) = char::from_u32(code) {
                                    out.push(ch);
                                }
                            }
                        }
                        _ => {
                            out.push('&');
                            out.push_str(&entity);
                            out.push(';');
                        }
                    }
                } else {
                    out.push('&');
                    out.push_str(&entity);
                }
            }
            '\r' => {}
            '\n' | '\t' => out.push(' '),
            other => out.push(other),
        }
    }

    // Normalize whitespace: collapse spaces/tabs, trim each line, keep at most
    // one blank line in a row.
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in out.chars() {
        if ch == '\n' {
            let line = current.split_whitespace().collect::<Vec<_>>().join(" ");
            if !line.is_empty() || !lines.last().map(|l: &String| l.is_empty()).unwrap_or(true) {
                lines.push(line);
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }
    let line = current.split_whitespace().collect::<Vec<_>>().join(" ");
    if !line.is_empty() {
        lines.push(line);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_scripts_styles_and_event_handlers() {
        let dirty = r#"
            <html><head><style>body{display:none}</style></head>
            <body>
              <p onclick="steal()">Hello <b>world</b></p>
              <script>alert('xss')</script>
              <img src="https://tracker.example/pixel.gif" onerror="alert(1)" alt="logo">
              <a href="javascript:alert(2)">bad link</a>
              <a href="https://example.com" onmouseover="x()">good link</a>
            </body></html>
        "#;
        let clean = sanitize_html(dirty);
        let lower = clean.to_lowercase();
        assert!(!lower.contains("<script"));
        assert!(!lower.contains("alert('xss')"));
        assert!(!lower.contains("<style"));
        assert!(!lower.contains("display:none"));
        assert!(!lower.contains("onerror"));
        assert!(!lower.contains("onclick"));
        assert!(!lower.contains("onmouseover"));
        assert!(!lower.contains("javascript:"));
        assert!(clean.contains("Hello <b>world</b>"));
        assert!(clean.contains("https://example.com"));
        assert!(clean.contains("noopener"));
        assert!(clean.contains("noreferrer"));
    }

    #[test]
    fn removes_iframes_forms_and_svg() {
        let dirty = r#"
            <iframe src="https://evil.example"></iframe>
            <form action="https://evil.example"><input name="password"></form>
            <svg><script>alert(3)</script></svg>
            <object data="x.swf"></object>
            <p>safe text</p>
        "#;
        let clean = sanitize_html(dirty);
        let lower = clean.to_lowercase();
        assert!(!lower.contains("<iframe"));
        assert!(!lower.contains("<form"));
        assert!(!lower.contains("<input"));
        assert!(!lower.contains("<svg"));
        assert!(!lower.contains("<object"));
        assert!(!lower.contains("alert(3)"));
        assert!(clean.contains("safe text"));
    }

    #[test]
    fn html_to_text_strips_tags_and_decodes_entities() {
        let text = html_to_text("<p>Hello &amp; welcome</p><p>Second&nbsp;line &lt;3</p>");
        assert!(text.contains("Hello & welcome"));
        assert!(text.contains("Second line <3"));
        assert!(!text.contains("<p>"));
    }
}
