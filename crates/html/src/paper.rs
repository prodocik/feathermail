//! T-171: does a letter paint a background of its own?
//!
//! In dark mode the reading pane hands WebKit a document painted
//! `#181b1f` with `#f3f4f6` text. A letter that paints its own white
//! background but leaves the text colour to the document then renders
//! pale grey on white -- unreadable, and only for *some* letters, which
//! is exactly what the owner reported: white text on a white background,
//! but not everywhere.
//!
//! The question this module answers decides which palette such a letter
//! is rendered on. It is asked of the sanitized document, so the answer
//! is about markup that will actually reach WebKit -- prose that happens
//! to contain the word "background" is never looked at, only `bgcolor`
//! attributes, `style=` declarations and `<style>` blocks, and each of
//! those goes through [`crate::css`]'s parser rather than a substring
//! search.

use std::cell::RefCell;

use html5ever::tendril::ByteTendril;
use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer,
};

use crate::css::{declares_background, stylesheet_declares_background};
use crate::hidden::raw_text_kind;

/// Whether `html` paints any background of its own.
///
/// Never panics. Unparseable input answers `false`: the theme the shell
/// already chose stays in force, which is the behaviour that was in place
/// before this question was asked at all.
pub fn declares_own_background(html: &str) -> bool {
    let sink = Sink {
        state: RefCell::new(State::default()),
    };

    let mut chunk = ByteTendril::new();
    chunk.push_slice(html.as_bytes());
    let Ok(str_tendril) = chunk.try_reinterpret() else {
        return false;
    };
    let queue = BufferQueue::default();
    queue.push_back(str_tendril);

    let tokenizer = Tokenizer::new(sink, Default::default());
    let _ = tokenizer.feed(&queue);
    tokenizer.end();

    tokenizer.sink.state.into_inner().found
}

#[derive(Default)]
struct State {
    found: bool,
    /// Inside a `<style>` element, whose content arrives as raw text.
    in_style: bool,
}

struct Sink {
    state: RefCell<State>,
}

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        // The same raw-text handshake `hidden.rs` documents: without it a
        // stylesheet arrives as ordinary character tokens with its `>`
        // entity-escaped, and the CSS parser would be reading something
        // the browser will never see.
        let raw = match &token {
            Token::TagToken(tag) if tag.kind == TagKind::StartTag => raw_text_kind(&tag.name),
            _ => None,
        };
        self.handle(&token);
        match raw {
            Some(kind) => TokenSinkResult::RawData(kind),
            None => TokenSinkResult::Continue,
        }
    }

    fn end(&self) {}
}

impl Sink {
    fn handle(&self, token: &Token) {
        let mut state = self.state.borrow_mut();
        if state.found {
            return;
        }
        match token {
            Token::TagToken(tag) if tag.kind == TagKind::StartTag => {
                if &*tag.name == "style" {
                    state.in_style = true;
                    return;
                }
                if start_paints_background(tag) {
                    state.found = true;
                }
            }
            Token::TagToken(tag) if tag.kind == TagKind::EndTag => {
                if &*tag.name == "style" {
                    state.in_style = false;
                }
            }
            Token::CharacterTokens(text)
                if state.in_style && stylesheet_declares_background(text) =>
            {
                state.found = true;
            }
            _ => {}
        }
    }
}

/// A start tag paints a background if it carries a `bgcolor` that names a
/// colour, or a `style=` whose declarations paint one.
///
/// `bgcolor` is checked here and not left to the CSS parser because it is
/// not CSS: it is the presentational attribute newsletters still put on
/// `<body>` and `<table>`, and [`crate::sanitize`] keeps it.
fn start_paints_background(tag: &Tag) -> bool {
    for attribute in &tag.attrs {
        match &*attribute.name.local {
            "bgcolor" => {
                let value = attribute.value.trim();
                if !value.is_empty() && !value.eq_ignore_ascii_case("transparent") {
                    return true;
                }
            }
            "style" if declares_background(attribute.value.as_ref()) => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::declares_own_background;

    /// T-171: the shape the owner's unreadable letters have -- a table
    /// that paints itself white and says nothing about text colour. Under
    /// the dark document that letter rendered pale grey on white.
    #[test]
    fn a_letter_that_paints_its_own_paper_is_recognised() {
        assert!(declares_own_background(
            r##"<table bgcolor="#ffffff"><tr><td>Hello</td></tr></table>"##
        ));
        assert!(declares_own_background(
            r#"<div style="background:#fff;padding:24px">Hello</div>"#
        ));
        assert!(declares_own_background(
            r#"<div style="background-color:#f5f6f8">Hello</div>"#
        ));
        assert!(declares_own_background(
            "<style>.fm-message .card{background-color:#fff;}</style><div class=\"card\">Hi</div>"
        ));
    }

    /// T-171: and the shape that must keep the dark theme -- an ordinary
    /// letter, including one that merely talks about backgrounds. A
    /// substring search would send this one to the light palette and take
    /// dark mode away from plain correspondence, which is most of it.
    #[test]
    fn a_letter_that_paints_nothing_keeps_the_dark_theme() {
        assert!(!declares_own_background("<p>Hello</p>"));
        assert!(!declares_own_background(
            "<p>My background is in typography, and the background of this \
             decision is documented.</p>"
        ));
        assert!(!declares_own_background(
            r#"<div style="color:#333;font-size:15px">Hello</div>"#
        ));
        assert!(!declares_own_background(
            r#"<table bgcolor=""><tr><td>Hello</td></tr></table>"#
        ));
    }

    /// T-171: a background that paints nothing is not paper. `transparent`
    /// and `none` leave the document's own colour showing through, so a
    /// letter that only says that is still a dark-theme letter.
    #[test]
    fn a_background_that_paints_nothing_is_not_paper() {
        assert!(!declares_own_background(
            r#"<div style="background:transparent">Hello</div>"#
        ));
        assert!(!declares_own_background(
            r#"<div style="background-image:none">Hello</div>"#
        ));
        assert!(!declares_own_background(
            r#"<table bgcolor="transparent"><tr><td>Hi</td></tr></table>"#
        ));
    }

    /// T-171: the question is asked of markup, never of prose, and the CSS
    /// it does ask about goes through the same parser the renderer will
    /// see -- a background in a comment paints nothing.
    #[test]
    fn css_is_parsed_not_searched() {
        assert!(!declares_own_background(
            r#"<div style="/* background:#fff */color:#333">Hello</div>"#
        ));
        assert!(!declares_own_background(
            "<style>/* background-color:#fff */ .fm-message p{margin:0}</style><p>Hi</p>"
        ));
        // A selector is not a declaration, however it is spelled.
        assert!(!declares_own_background(
            "<style>.background:hover{margin:0}</style><p>Hi</p>"
        ));
    }
}
