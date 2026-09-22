//! Safe, bounded message previews used by Inbox rows.
//!
//! The helper accepts raw RFC 822 bytes but never exposes them through a
//! debug/error path. Plain text is normalized directly; HTML is sanitized
//! by the existing HTML security boundary, then reduced to the words a
//! reader sees. A character-wise tag stripper is not enough: after T-144
//! a safe `<style>` block survives sanitizing, and dumping it into the
//! card is how the owner saw raw CSS and leftover markup in the list.

use feathermail_html::{parse_message, visible_text_sanitized, BodyContent, ParsedMessage};

/// Maximum number of Unicode scalar values retained in a stored preview.
/// Keeping the bound in characters (rather than bytes) prevents UTF-8 from
/// being split while keeping row rendering bounded for hostile mail.
pub const DEFAULT_PREVIEW_CHARS: usize = 240;

/// Build a display preview from raw RFC 822/MIME bytes.
///
/// Empty bodies and undecodable MIME parts intentionally produce an empty
/// string. This function is pure and does no I/O, logging, or database work.
pub fn preview_from_raw_mime(raw: &[u8], max_chars: usize) -> String {
    if max_chars == 0 || raw.is_empty() {
        return String::new();
    }
    bound_preview(&normalize_whitespace(&body_preview_text(raw)), max_chars)
}

fn body_preview_text(raw: &[u8]) -> String {
    // T-182 / T-141: the card is a projection of the letter a reader
    // opens, not of the `text/plain` fallback. Prefer the HTML alternative
    // when both exist; fall back to plain only when HTML yields nothing.
    let preferred = preview_from_parsed(&parse_message(raw, false));
    if !preferred.is_empty() {
        return preferred;
    }
    preview_from_parsed(&parse_message(raw, true))
}

fn preview_from_parsed(parsed: &ParsedMessage) -> String {
    match &parsed.body {
        BodyContent::Plain(text) if looks_like_html(text) => visible_text_sanitized(text),
        BodyContent::Plain(text) => text.clone(),
        BodyContent::Html(html) => visible_text_sanitized(html.as_unsanitized_str()),
        BodyContent::Empty | BodyContent::Undecodable(_) => String::new(),
    }
}

/// Some senders put an HTML document in a `text/plain` part. Angle-bracket
/// addresses (`<reader@example.test>`) are not that, so the heuristic
/// wants a document-shaped signal or two distinct structural tags.
fn looks_like_html(text: &str) -> bool {
    let sample = &text[..text.floor_char_boundary(text.len().min(4096))];
    let lower = sample.to_ascii_lowercase();
    let has_tag = |tag: &str| {
        lower.match_indices(tag).any(|(index, _)| {
            lower
                .as_bytes()
                .get(index + tag.len())
                .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
        })
    };
    if ["<!doctype html", "<html", "<head", "<body", "<style"]
        .into_iter()
        .any(has_tag)
    {
        return true;
    }
    const TAGS: &[&str] = &["<div", "<table", "<span", "<tr", "<td", "<img", "<p", "<br"];
    TAGS.iter().copied().filter(|tag| has_tag(tag)).count() >= 2
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn bound_preview(text: &str, max_chars: usize) -> String {
    let mut out = text.chars().take(max_chars).collect::<String>();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T-134. Owner, on the live list: «в карточке письма в некоторых
    /// письмах где есть картинки пишет &&&&&&&& за тем текст письма».
    /// A tracking image's query string is a run of `&`, and every one of
    /// them used to start an entity that never closed -- the buffer spilled
    /// into the card and ate the `>` that ends the tag with it.
    #[test]
    fn a_tracking_image_url_never_leaks_ampersands_into_the_card() {
        let raw = concat!(
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p><img src=\"https://t.example.com/o?a=1&b=2&c=3&d=4&e=5\" width=\"1\">",
            "Настоящий текст письма</p>"
        )
        .as_bytes();
        let preview = preview_from_raw_mime(raw, 200);
        assert!(
            !preview.contains('&'),
            "no ampersand from inside a tag may reach the card, got {preview:?}"
        );
        assert!(
            preview.contains("Настоящий текст письма"),
            "and the letter's own text still arrives, got {preview:?}"
        );
    }

    /// The `>` that closes such a tag has to close it: without this the
    /// rest of the letter was read as if it were still inside the tag.
    #[test]
    fn a_tag_that_holds_an_ampersand_still_ends() {
        let raw = concat!(
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<a href=\"x?a=1&b=2\">text</a> after"
        );
        assert_eq!(preview_from_raw_mime(raw.as_bytes(), 240), "text after");
    }

    /// Numeric entities are what a Cyrillic body often arrives as.
    #[test]
    fn numeric_entities_decode_to_their_characters() {
        let raw = concat!(
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>&#1055;&#1088;&#1080;&#1074;&#1077;&#1090;</p>"
        );
        assert_eq!(preview_from_raw_mime(raw.as_bytes(), 240), "Привет");
    }

    #[test]
    fn plain_mime_preview_normalizes_and_bounds_utf8_safely() {
        let raw = b"Content-Type: text/plain; charset=utf-8\r\n\r\n  hello\r\n\r\n world  ";
        assert_eq!(preview_from_raw_mime(raw, 32), "hello world");
        assert_eq!(preview_from_raw_mime("Привет мир".as_bytes(), 6), "Привет…");
    }

    #[test]
    fn sanitized_html_preview_drops_markup_and_decodes_entities() {
        let raw = b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Hello&nbsp;<strong>world</strong></p><script>secret()</script>";
        assert_eq!(preview_from_raw_mime(raw, 240), "Hello world");
    }

    #[test]
    fn empty_or_undecodable_preview_is_empty() {
        assert_eq!(preview_from_raw_mime(b"", 240), "");
        let raw = b"Content-Type: text/plain\r\nContent-Transfer-Encoding: x-unknown\r\n\r\nbody";
        assert_eq!(preview_from_raw_mime(raw, 240), "");
    }

    /// T-120: the inbox card reads the same sanitizer as the letter, so a
    /// `font-size:0` preheader must not become the two-line preview.
    #[test]
    fn html_preheader_is_not_the_inbox_preview() {
        let raw = concat!(
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            r#"<span style="font-size:0px;line-height:0px">PREHEADER_TOKEN</span>"#,
            "<p>Hello world from the body</p>",
        );
        let preview = preview_from_raw_mime(raw.as_bytes(), 240);
        assert!(!preview.contains("PREHEADER_TOKEN"), "{preview}");
        assert!(preview.contains("Hello world from the body"), "{preview}");
    }

    /// T-182. Owner: «в списке писем в карточке отображается часто css и
    /// html голый». T-144 keeps a safe stylesheet so the pane can render
    /// it; the card has to quote the letter, not the CSS.
    #[test]
    fn a_stylesheet_is_not_the_inbox_preview() {
        let raw = concat!(
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<html><head><style>",
            ".wrapper { font-family: Helvetica, Arial; color: #333; margin: 0; }",
            "@media screen { .a > td { padding: 8px } }",
            "</style></head>",
            "<body><p>Invoice attached, due Friday</p></body></html>",
        );
        let preview = preview_from_raw_mime(raw.as_bytes(), 240);
        assert!(
            !preview.contains("font-family"),
            "CSS must not reach the card, got {preview:?}"
        );
        assert!(!preview.contains("Helvetica"), "{preview}");
        assert!(!preview.contains("padding"), "{preview}");
        assert!(!preview.contains('@'), "{preview}");
        assert!(!preview.contains('<'), "{preview}");
        assert_eq!(preview, "Invoice attached, due Friday");
    }

    /// T-182: a `text/plain` part that is actually an HTML document still
    /// has to become readable text, otherwise the card quotes the source.
    #[test]
    fn html_labelled_as_plain_still_yields_readable_text() {
        let raw = concat!(
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "<html><head><style>p{color:red}</style></head>",
            "<body><div><p>Hello from the letter</p></div></body></html>",
        );
        let preview = preview_from_raw_mime(raw.as_bytes(), 240);
        assert!(!preview.contains('<'), "{preview}");
        assert!(!preview.contains("color:red"), "{preview}");
        assert_eq!(preview, "Hello from the letter");
    }

    /// Angle-bracket addresses are ordinary plain text, not a document.
    #[test]
    fn angle_bracket_addresses_in_plain_text_stay_as_written() {
        let raw = concat!(
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "See <reader@example.test> for details"
        );
        assert_eq!(
            preview_from_raw_mime(raw.as_bytes(), 240),
            "See <reader@example.test> for details"
        );
    }

    #[test]
    fn html_tag_prefixes_in_addresses_stay_plain() {
        let raw = concat!(
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Ask <html@example.test> or <style@example.test>, cc <div@example.test>"
        );
        assert_eq!(
            preview_from_raw_mime(raw.as_bytes(), 240),
            "Ask <html@example.test> or <style@example.test>, cc <div@example.test>"
        );
    }

    #[test]
    fn html_detection_stays_bounded_at_a_multibyte_boundary() {
        let text = format!(
            "{}я later <html><body>example</body></html>",
            "x".repeat(4095)
        );
        assert!(!looks_like_html(&text));
    }

    #[test]
    fn empty_html_alternative_falls_back_to_plain() {
        let raw = concat!(
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=X\r\n\r\n",
            "--X\r\nContent-Type: text/plain\r\n\r\nReadable fallback\r\n",
            "--X\r\nContent-Type: text/html\r\n\r\n",
            "<style>p{color:red}</style>\r\n--X--\r\n",
        );
        assert_eq!(
            preview_from_raw_mime(raw.as_bytes(), 240),
            "Readable fallback"
        );
    }

    /// Conditional comments carry alternative layouts; quoting them would
    /// put Outlook-only copy in a card that does not show that layout.
    #[test]
    fn html_comments_are_not_the_inbox_preview() {
        let raw = concat!(
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>shown</p><!--[if mso]><p>outlook only</p><![endif]-->",
        );
        assert_eq!(preview_from_raw_mime(raw.as_bytes(), 240), "shown");
    }

    #[test]
    fn a_document_title_is_not_the_inbox_preview() {
        let raw = concat!(
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<head><title>Newsletter template v4</title></head><body><p>Hello</p></body>",
        );
        assert_eq!(preview_from_raw_mime(raw.as_bytes(), 240), "Hello");
    }

    /// T-182: when both alternatives exist, the card follows the HTML
    /// letter (T-141), not the "view in browser" plain fallback.
    #[test]
    fn multipart_preview_prefers_the_html_letter() {
        let raw = concat!(
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=X\r\n\r\n",
            "--X\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n",
            "View this email in a browser\r\n",
            "--X\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
            "<style>.x{color:red}</style><p>Launch week starts Monday</p>\r\n",
            "--X--\r\n",
        );
        let preview = preview_from_raw_mime(raw.as_bytes(), 240);
        assert!(
            !preview.contains("View this email"),
            "plain fallback must not win, got {preview:?}"
        );
        assert!(!preview.contains("color:red"), "{preview}");
        assert_eq!(preview, "Launch week starts Monday");
    }
}
