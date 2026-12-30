//! Turns HTML into text. This reads the tags one after the other instead of
//! building a page from them, since a crafted email could make that take very
//! long, or more memory than there is.

use std::{cell::RefCell, ops::Range, time::Instant};

use html5ever::{
    Attribute, LocalName,
    tendril::StrTendril,
    tokenizer::{
        BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult,
        Tokenizer, states::RawKind,
    },
};
use url::Url;

/// How much to read before looking at the time.
const CHUNK_BYTES: usize = 4 * 1024;
const MAX_QUOTE_DEPTH: usize = 5;
/// Links that are longer than this are shortened where there is no room.
const MAX_LINK_CHARS: usize = 40;
/// More text than this is cut off anyway.
pub const MAX_TEXT_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub struct Text {
    pub text: String,
    /// The text of each link along with where it leads, in order.
    pub links: Vec<Range<usize>>,
    /// Whether nothing is missing.
    pub is_all: bool,
}

/// Read HTML until a deadline or a lot of text. `shorten_links` only shows the
/// host that long links lead to.
pub fn to_text(html: &str, deadline: Instant, shorten_links: bool) -> Text {
    let writer = Writer {
        shorten_links,
        ..Default::default()
    };
    let tokenizer =
        Tokenizer::new(Sink(RefCell::new(writer)), Default::default());
    let mut rest = html;
    while !rest.is_empty()
        && Instant::now() < deadline
        && tokenizer.sink.0.borrow().text.len() < MAX_TEXT_BYTES
    {
        let (chunk, after) =
            rest.split_at(rest.ceil_char_boundary(CHUNK_BYTES));
        rest = after;
        let input = BufferQueue::default();
        input.push_back(StrTendril::from(chunk));
        // It only stops early for scripts, which the sink doesn't run
        let _ = tokenizer.feed(&input);
    }
    tokenizer.end();
    let mut writer = tokenizer.sink.0.into_inner();
    writer.end_link();
    Text {
        // What never ends may hide more than it should
        is_all: rest.is_empty() && writer.hidden.is_empty(),
        text: writer.text,
        links: writer.links,
    }
}

struct Sink(RefCell<Writer>);

#[derive(Default)]
struct Writer {
    text: String,
    /// Line breaks and a space to write before the next text.
    breaks: u8,
    space: bool,
    /// Whether the next text starts a list item.
    bullet: bool,
    quote_depth: usize,
    /// How many elements keep spaces and line breaks as they are.
    pre_depth: usize,
    /// Whether the text belongs to an element that isn't HTML.
    is_raw: bool,
    /// The open element that its style hides, and those open in it.
    hidden: Vec<LocalName>,
    /// The target of the open link, and where its text starts.
    link: Option<(String, usize)>,
    links: Vec<Range<usize>>,
    shorten_links: bool,
}

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut writer = self.0.borrow_mut();
        match token {
            Token::CharacterTokens(text)
                if !writer.is_raw && writer.hidden.is_empty() =>
            {
                writer.write(&text);
            }
            Token::TagToken(tag) if tag.kind == TagKind::EndTag => {
                if !std::mem::take(&mut writer.is_raw)
                    && !writer.end_hidden(&tag.name)
                {
                    writer.end(&tag.name);
                }
            }
            Token::TagToken(tag) => {
                let raw = match &*tag.name {
                    // In an image, where nothing follows that belongs to it
                    _ if tag.self_closing => {
                        if writer.hidden.is_empty() {
                            writer.start(&tag);
                        }
                        return TokenSinkResult::Continue;
                    }
                    "script" => RawKind::ScriptData,
                    "style" | "iframe" | "noembed" | "noframes" | "xmp" => {
                        RawKind::Rawtext
                    }
                    "title" | "textarea" => RawKind::Rcdata,
                    _ => {
                        if !writer.start_hidden(&tag) {
                            writer.start(&tag);
                        }
                        return TokenSinkResult::Continue;
                    }
                };
                writer.is_raw = true;
                return TokenSinkResult::RawData(raw);
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

impl Writer {
    /// Whether an element that starts is hidden, or in one that is.
    fn start_hidden(&mut self, tag: &Tag) -> bool {
        // These end without an end tag. The others only do so along with what
        // they are in.
        let ends = match self.hidden.as_slice() {
            [hidden] => match &**hidden {
                "p" => breaks_around(&tag.name) > 0,
                "td" | "th" => matches!(&*tag.name, "td" | "th" | "tr"),
                "li" | "tr" => *hidden == tag.name,
                _ => false,
            },
            _ => false,
        };
        if ends {
            self.hidden.clear();
        }
        if self.hidden.is_empty() && !is_hidden(tag) {
            return false;
        }
        let has_content = !matches!(
            &*tag.name,
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "source"
                | "track"
                | "wbr"
        );
        if has_content {
            self.hidden.push(tag.name.clone());
        }
        true
    }

    /// Whether an element that ends is hidden. One that wasn't open in there
    /// ends what is hidden, since it is around it.
    fn end_hidden(&mut self, name: &LocalName) -> bool {
        let start = self.hidden.iter().rposition(|open| open == name);
        self.hidden.truncate(start.unwrap_or(0));
        start.is_some()
    }

    fn start(&mut self, tag: &Tag) {
        self.break_around(&tag.name);
        match &*tag.name {
            "br" => self.breaks = (self.breaks + 1).min(2),
            "li" => self.bullet = true,
            "pre" => self.pre_depth += 1,
            "blockquote" => self.quote_depth += 1,
            "a" | "area" => {
                self.end_link();
                self.link = attribute(tag, "href")
                    .or_else(|| attribute(tag, "xlink:href"))
                    .and_then(link_target)
                    .map(|target| (target, self.text.len()));
                if &*tag.name == "area" {
                    if let Some(description) = attribute(tag, "alt") {
                        self.write(description);
                    }
                    self.end_link();
                }
            }
            "img" => {
                if let Some(description) = attribute(tag, "alt") {
                    self.write(description);
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        self.break_around(name);
        match name {
            "td" | "th" => self.space = true,
            "li" => self.bullet = false,
            "pre" => self.pre_depth = self.pre_depth.saturating_sub(1),
            "blockquote" => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            "a" => self.end_link(),
            _ => {}
        }
    }

    /// Start a new line, or a paragraph, before and after some elements.
    fn break_around(&mut self, name: &str) {
        self.breaks = self.breaks.max(breaks_around(name));
    }

    fn write(&mut self, text: &str) {
        for c in text.chars() {
            if !c.is_whitespace() {
                self.write_breaks();
                self.text.push(c);
            } else if self.pre_depth == 0 {
                self.space = true;
            } else if c == '\n' {
                self.breaks = (self.breaks + 1).min(2);
            } else {
                self.write_breaks();
                self.text.push(c);
            }
        }
    }

    fn write_breaks(&mut self) {
        let breaks = std::mem::take(&mut self.breaks);
        let space = std::mem::take(&mut self.space);
        if breaks > 0 || self.text.is_empty() {
            if !self.text.is_empty() {
                self.text.extend((0..breaks).map(|_| '\n'));
            }
            for _ in 0..self.quote_depth.min(MAX_QUOTE_DEPTH) {
                self.text.push_str("> ");
            }
        } else if space {
            self.text.push(' ');
        }
        if std::mem::take(&mut self.bullet) {
            self.text.push_str("- ");
        }
    }

    /// Write where a link leads, unless its text says so. Links that are only
    /// an image have no text.
    fn end_link(&mut self) {
        let Some((target, start)) = self.link.take() else {
            return;
        };
        let text = self.text[start..].trim();
        let is_said = without_scheme(text) == without_scheme(&target);
        let is_long = target.chars().count() > MAX_LINK_CHARS;
        let target = if self.shorten_links && is_long {
            link_host(&target).unwrap_or_else(|| "long link".into())
        } else {
            target
        };
        if text.is_empty() {
            self.write(&target);
            self.space = true;
        } else if !is_said {
            self.text.push_str(&format!(" ({target})"));
        }
        self.links.push(start..self.text.len());
    }
}

/// How many lines to break before and after an element.
fn breaks_around(name: &str) -> u8 {
    match name {
        "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote"
        | "pre" | "hr" => 2,
        "address" | "article" | "aside" | "body" | "center" | "dd" | "div"
        | "dl" | "dt" | "figcaption" | "figure" | "footer" | "form"
        | "header" | "li" | "main" | "nav" | "ol" | "section" | "table"
        | "tr" | "ul" => 1,
        _ => 0,
    }
}

/// Whether an element isn't shown, such as a text that is only for previews.
fn is_hidden(tag: &Tag) -> bool {
    let style = attribute(tag, "style").unwrap_or_default();
    let style = without_spaces(style).to_ascii_lowercase();
    attribute(tag, "hidden").is_some()
        || style
            .split(';')
            .any(|rule| rule.trim_end_matches("!important") == "display:none")
}

fn attribute<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    let is_named = |attribute: &&Attribute| &*attribute.name.local == name;
    tag.attrs
        .iter()
        .find(is_named)
        .map(|attribute| &*attribute.value)
}

/// Where a link leads, unless that is in the email itself or nowhere.
fn link_target(href: &str) -> Option<String> {
    let target = without_spaces(href);
    if target.is_empty() || target.starts_with('#') {
        return None;
    }
    let is_scheme = |scheme: &str| {
        !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    };
    match target.split_once(':') {
        Some((scheme, _)) if is_scheme(scheme) => {
            let is_code = ["javascript", "data", "cid"]
                .iter()
                .any(|code| scheme.eq_ignore_ascii_case(code));
            (!is_code).then_some(target)
        }
        _ => Some(target),
    }
}

/// The host that a link really leads to. The start of a link can look like
/// another one, such as in `https://bank.example%2F@evil.example`.
fn link_host(target: &str) -> Option<String> {
    let url = if target.starts_with("//") {
        Url::parse(&format!("https:{target}"))
    } else {
        Url::parse(target)
    };
    let url = url.ok()?;
    let host = url.host_str()?;
    matches!(url.scheme(), "https" | "http").then(|| host.into())
}

fn without_spaces(href: &str) -> String {
    href.split_whitespace().collect()
}

fn without_scheme(link: &str) -> &str {
    ["https://", "http://", "mailto:"]
        .iter()
        .find_map(|scheme| link.strip_prefix(scheme))
        .unwrap_or(link)
        .trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const MAX_TIME: Duration = Duration::from_secs(2);

    fn text_of(html: &str) -> String {
        to_text(html, Instant::now() + MAX_TIME, false).text
    }

    #[test]
    fn html_becomes_text() {
        for (html, text) in [
            ("a \n b<br>c<br><br><br>d", "a b\nc\n\nd"),
            ("<div>a</div><div><br></div><div>b</div>", "a\n\nb"),
            (
                "<p>a<b>b</b> <i>c</i></p>\n<p>d &amp; &lt;e&gt;</p>",
                "ab c\n\nd & <e>",
            ),
            (
                "x<ul><li>a<li><p>b</p></li><li></li></ul>c",
                "x\n- a\n\n- b\n\nc",
            ),
            (
                "<table><tr><td>Total</td><td>$1</td></tr><tr><td>x",
                "Total $1\nx",
            ),
            ("<pre>a  b\n  c\n</pre>d", "a  b\n  c\n\nd"),
            (
                "Hi<blockquote>a<blockquote>b</blockquote></blockquote>c",
                "Hi\n\n> a\n\n> > b\n\nc",
            ),
            (
                "<title>t</title><style>p{}</style><script>'<p>'</script>a<!-- b -->",
                "a",
            ),
            ("a<style>never closed <p>b", "a"),
            ("<svg><style/><title/></svg><p>a</p>", "a"),
        ] {
            assert_eq!(text_of(html), text, "{html}");
        }
    }

    #[test]
    fn hidden_elements_are_left_out() {
        for (html, text) in [
            (
                "<div style='color:red; Display: none !important'>a<div>b<br>\
                 </div><img alt=c></div>d",
                "d",
            ),
            ("<span hidden>a<b>b</span>c", "c"),
            ("<div hidden><style>x</style>a</div>b", "b"),
            // Without their end tags
            ("<p hidden>a<b>b</b><p>c", "c"),
            ("<table><tr><td hidden>a<td>b</table>c", "b\nc"),
            ("<table><tr><td hidden>a<tr><td>b</table>c", "b\nc"),
            ("<div><i hidden>a</div>b", "b"),
            ("<p style='display:block'>a", "a"),
        ] {
            let deadline = Instant::now() + MAX_TIME;
            let found = to_text(html, deadline, false);
            assert_eq!((&*found.text, found.is_all), (text, true), "{html}");
        }
        let deadline = Instant::now() + MAX_TIME;
        assert!(!to_text("a<div hidden>b", deadline, false).is_all);
    }

    #[test]
    fn links_show_where_they_lead() {
        for (html, text) in [
            (
                "<a href='https://a.b/c?d=1&amp;e=2'>here</a>.",
                "here (https://a.b/c?d=1&e=2).",
            ),
            (
                "<a href='https://a.b/'>a.b</a> <a href='mailto:x@y.z'>x@y.z</a>",
                "a.b x@y.z",
            ),
            (
                "<a href='https://evil.example'>https://bank.example</a>",
                "https://bank.example (https://evil.example)",
            ),
            ("<a href='#top'>a</a><a href='javascript:x'>b</a>", "ab"),
            (
                "<a href='https://evil.example'>https://bank.example",
                "https://bank.example (https://evil.example)",
            ),
            ("<a href='//evil.example'>a</a>", "a (//evil.example)"),
            (
                "<a href='https://a.b'><div><img alt='Open it'></div></a>c",
                "Open it (https://a.b)\nc",
            ),
            ("<a href='https://a.b'><img src='x'></a>c", "https://a.b c"),
            ("<area alt='a' href='//b.c'>d", "a (//b.c)d"),
            ("<svg><a xlink:href='//b.c'>a</a></svg>", "a (//b.c)"),
        ] {
            assert_eq!(text_of(html), text, "{html}");
        }
    }

    #[test]
    fn short_links_show_the_real_host() {
        let path = "x".repeat(MAX_LINK_CHARS);
        for (link, short) in [
            (
                "https://www.bank.example%2Fsignin@evil.example/",
                "evil.example",
            ),
            ("https://bank.example:x@evil.example:81/", "evil.example"),
            ("HTTPS://evil.example\\@bank.example/", "evil.example"),
            ("//evil.example/bank.example/", "evil.example"),
            ("https://b\u{e4}nk.example/", "xn--bnk-qla.example"),
            ("https://[bank.example/", "long link"),
            ("bank.example/", "long link"),
            ("mailto:a@bank.example?subject=", "long link"),
            ("app://bank.example%2F/", "long link"),
        ] {
            let html = format!("<a href='{link}{path}'>a</a>");
            let deadline = Instant::now() + MAX_TIME;
            let text = to_text(&html, deadline, true).text;
            assert_eq!(text, format!("a ({short})"), "{link}");
        }
        let html = "<a href='https://a.b/c'>a</a>";
        let deadline = Instant::now() + MAX_TIME;
        assert_eq!(to_text(html, deadline, true).text, "a (https://a.b/c)");
    }

    #[test]
    fn crafted_html_takes_little_time() {
        let attributes = (0..).map(|n| format!(" a{n}")).take(100_000);
        for html in [
            "<div><blockquote>".repeat(50_000),
            "<b><p>".repeat(100_000),
            "<a href=https://a.b>x".repeat(50_000),
            "<table><tr><td>".repeat(50_000),
            format!("<div hidden>{}", "<b><i></u></i>".repeat(50_000)),
            format!("<a{}>", attributes.collect::<String>()),
            "&".repeat(1_000_000),
            "<!--".repeat(250_000),
        ] {
            let start = std::time::Instant::now();
            text_of(&html);
            let elapsed = start.elapsed();
            assert!(elapsed < MAX_TIME * 2, "{elapsed:?} {}", &html[..20]);
        }
    }
}
