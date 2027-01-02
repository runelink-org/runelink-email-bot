//! Turns HTML into Runelink's Markdown. This reads the tags one after the other
//! instead of building a page from them, since a crafted email could make that
//! take very long, or more memory than there is.

use std::{cell::RefCell, collections::HashSet, time::Instant};

use html5ever::{
    Attribute, LocalName,
    tendril::StrTendril,
    tokenizer::{
        BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult,
        Tokenizer, states::RawKind,
    },
};
use url::Url;

use crate::markdown::{self, Markdown};

/// How much to read before looking at the time.
const CHUNK_BYTES: usize = 4 * 1024;
/// How deep clients nest quotes and lists.
const MAX_DEPTH: usize = 5;
/// Quotes and lists that are open at the same time. More are only sent on
/// purpose.
const MAX_BLOCKS: usize = 100;
/// Links that are longer than this are shortened if there is no room for them.
const MAX_LINK_CHARS: usize = 40;
/// Clients don't link longer ones.
const MAX_URL_BYTES: usize = 4096;
/// How much of a word to look at before each mark in it. A crafted line can have
/// thousands of them.
const MAX_WORD_BYTES: usize = 200;
const FENCE: &str = "```";

/// Read HTML until a deadline, or until its Markdown has `max_chars`. Long links
/// only show the host that they lead to once those before them took `link_room`
/// more characters than that would. `is_cut_off` says that the HTML goes on.
pub fn to_markdown(
    html: &str,
    deadline: Instant,
    max_chars: usize,
    link_room: usize,
    is_cut_off: bool,
) -> Markdown {
    let read =
        |named| read(html, deadline, max_chars, link_room, is_cut_off, named);
    let (found, links) = read(HashSet::new());
    let (named, unnamed) =
        links.into_iter().partition::<Vec<_>, _>(|it| it.has_text);
    let named = named
        .into_iter()
        .map(|it| it.target)
        .collect::<HashSet<_>>();
    // The end of one that is cut off can have a link that isn't shown
    if is_cut_off || !unnamed.iter().any(|it| named.contains(&it.target)) {
        return found;
    }
    // Those with text often come after an icon that leads to the same
    let (shorter, _) = read(named);
    // Otherwise, that one may be missing
    if shorter.is_all { shorter } else { found }
}

/// Read HTML, with all of its links. Those without text are left out if `named`
/// has their target.
fn read(
    html: &str,
    deadline: Instant,
    max_chars: usize,
    link_room: usize,
    is_cut_off: bool,
    named: HashSet<String>,
) -> (Markdown, Vec<Link>) {
    let writer = Writer {
        max_chars,
        link_room,
        named,
        ..Default::default()
    };
    let tokenizer =
        Tokenizer::new(Sink(RefCell::new(writer)), Default::default());
    let mut rest = html;
    while !rest.is_empty()
        && Instant::now() < deadline
        && !tokenizer.sink.0.borrow().is_full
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
    let is_cut_off = is_cut_off || !rest.is_empty();
    writer.end_link();
    if is_cut_off && writer.space.is_none() {
        remove_last_link(&mut writer.line);
    }
    writer.end_line();
    writer.end_code();
    let markdown = Markdown {
        // What never ends may hide more than it should
        is_all: rest.is_empty() && !writer.is_full && writer.hidden.is_empty(),
        is_full: writer.is_full,
        has_text: writer.has_text,
        text: writer.markdown,
    };
    (markdown, writer.links)
}

struct Sink(RefCell<Writer>);

#[derive(Default)]
struct Writer {
    markdown: String,
    /// How long that can get.
    max_chars: usize,
    /// See [`Markdown::has_text`].
    has_text: bool,
    /// Whether something is left out because there is no room for it.
    is_full: bool,
    /// The line that is being read, which goes to `markdown` when it ends.
    line: Vec<Piece>,
    line_chars: usize,
    /// Line breaks to write before the line.
    breaks: u8,
    /// The space before the next text, if there is one.
    space: Option<Piece>,
    /// The level of the open heading.
    heading: Option<usize>,
    /// The open quotes and lists.
    blocks: Vec<Block>,
    block_count: usize,
    /// The IDs of those that the last line was in.
    last_blocks: Vec<usize>,
    /// How many elements of each of [`STYLES`], and of code, are open.
    styles: [usize; 4],
    /// How many elements keep spaces and line breaks as they are.
    pre_depth: usize,
    /// Whether a block of code is open, and its first line written.
    is_code: bool,
    has_fence: bool,
    /// Whether the text belongs to an element that isn't HTML.
    is_raw: bool,
    /// The open element that its style hides, and those open in it.
    hidden: Vec<LocalName>,
    links: Vec<Link>,
    link: Option<OpenLink>,
    /// The targets of links that have text.
    named: HashSet<String>,
    /// The last link with its target in `markdown`.
    last_link: Option<usize>,
    /// How much longer links can still get than their short form.
    link_room: usize,
    /// Whether a superscript started after a digit.
    is_raised: bool,
    /// Whether the line has a space that makes it a blank one without text.
    is_blank: bool,
}

/// Where a link leads.
struct Link {
    target: String,
    /// What shows it after the text of the link.
    shown: String,
    /// What clients open, if they would.
    url: Option<String>,
    has_text: bool,
}

struct OpenLink {
    index: usize,
    /// The `link_room` before it.
    room: usize,
}

struct Block {
    id: usize,
    kind: BlockKind,
}

enum BlockKind {
    Quote,
    List {
        /// The number of its next item, if they have any.
        number: Option<usize>,
    },
    Item {
        mark: String,
        is_written: bool,
    },
}

/// How text looks, and which link it is in.
#[derive(Clone, Copy, Default, PartialEq)]
struct Look {
    /// Some of [`STYLES`] and [`CODE`].
    style: u8,
    link: Option<usize>,
}

/// Text that looks the same.
#[derive(Clone)]
struct Piece {
    text: String,
    look: Look,
}

const STRONG: u8 = 1;
const STRIKETHROUGH: u8 = 1 << 1;
const EMPHASIS: u8 = 1 << 2;
const CODE: u8 = 1 << 3;
/// These have marks around them. Clients read three asterisks in this order.
const STYLES: [(u8, &str); 3] =
    [(STRONG, "**"), (STRIKETHROUGH, "~~"), (EMPHASIS, "*")];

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
                    _ if tag.self_closing => None,
                    "script" => Some(RawKind::ScriptData),
                    "style" | "iframe" | "noembed" | "noframes" | "xmp" => {
                        Some(RawKind::Rawtext)
                    }
                    "title" | "textarea" => Some(RawKind::Rcdata),
                    _ => None,
                };
                if let Some(raw) = raw {
                    writer.is_raw = true;
                    return TokenSinkResult::RawData(raw);
                }
                if !writer.start_hidden(&tag) {
                    writer.start(&tag);
                }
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
        // Those that close themselves are in an image
        if has_content(&tag.name) && !tag.self_closing {
            self.hidden.push(tag.name.clone());
        }
        true
    }

    /// Whether an element that ends is hidden. One that wasn't open in there
    /// ends what is hidden, since it is around it.
    fn end_hidden(&mut self, name: &LocalName) -> bool {
        if !has_content(name) {
            return !self.hidden.is_empty();
        }
        let start = self.hidden.iter().rposition(|open| open == name);
        self.hidden.truncate(start.unwrap_or(0));
        start.is_some()
    }

    fn start(&mut self, tag: &Tag) {
        let name = &*tag.name;
        self.break_around(name);
        let style = style_index(name).filter(|_| {
            !matches!(&*style_of(tag, "font-weight"), "normal" | "400")
        });
        if let Some(index) = style {
            self.styles[index] += 1;
        }
        if style.is_some_and(|index| 1 << index == CODE)
            && self.pre_depth > 0
            && self.line.is_empty()
        {
            self.is_code = true;
        }
        match name {
            "br" => self.break_line(),
            "sup" => {
                let is_after_digit = |before: &Piece| {
                    before.text.ends_with(|c: char| c.is_ascii_digit())
                };
                self.is_raised = self.space.is_none()
                    && self.line.last().is_some_and(is_after_digit);
            }
            "a" | "area" => {
                self.start_link(tag);
                if name == "area" {
                    self.write(attribute(tag, "alt").unwrap_or_default());
                    self.end_link();
                }
            }
            "img" => {
                self.end_word();
                self.write(attribute(tag, "alt").unwrap_or_default());
                self.end_word();
            }
            _ if self.is_code => {}
            "h1" => self.heading = Some(1),
            "h2" => self.heading = Some(2),
            "h3" | "h4" | "h5" | "h6" => self.heading = Some(3),
            "blockquote" => self.start_block(BlockKind::Quote),
            "ul" | "ol" => {
                self.break_around_list();
                let start = attribute(tag, "start")
                    .and_then(|start| start.trim().parse().ok());
                self.start_block(BlockKind::List {
                    number: (name == "ol").then(|| start.unwrap_or(1)),
                });
            }
            "li" => self.start_item(),
            "td" | "th" => self.end_cell(),
            "pre" => self.pre_depth += 1,
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        match name {
            "a" => self.end_link(),
            "sup" => self.is_raised = false,
            _ => {}
        }
        self.break_around(name);
        if let Some(index) = style_index(name) {
            self.styles[index] = self.styles[index].saturating_sub(1);
        }
        match name {
            "pre" => {
                self.end_code();
                self.pre_depth = self.pre_depth.saturating_sub(1);
            }
            _ if self.is_code => {}
            "td" | "th" => self.end_cell(),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => self.heading = None,
            "blockquote" => {
                self.end_block(|kind| matches!(kind, BlockKind::Quote));
            }
            "ul" | "ol" => {
                self.end_block(|kind| matches!(kind, BlockKind::List { .. }));
                self.break_around_list();
            }
            "li" => {
                self.end_block(|kind| matches!(kind, BlockKind::Item { .. }));
            }
            _ => {}
        }
    }

    /// Cells may have no end tag, and end the styles in them, but can all be in
    /// one link.
    fn end_cell(&mut self) {
        self.styles = Default::default();
        self.space = None;
        self.add_space(' ', self.look());
    }

    fn start_block(&mut self, kind: BlockKind) {
        if self.blocks.len() < MAX_BLOCKS {
            self.block_count += 1;
            let id = self.block_count;
            self.blocks.push(Block { id, kind });
        }
    }

    /// End the innermost block of a kind, with those that are open in it.
    fn end_block(&mut self, is_kind: impl Fn(&BlockKind) -> bool) {
        if let Some(at) = self.blocks.iter().rposition(|it| is_kind(&it.kind)) {
            self.blocks.truncate(at);
        }
    }

    fn start_item(&mut self) {
        let list = self
            .blocks
            .iter()
            .rposition(|it| matches!(it.kind, BlockKind::List { .. }));
        let mut mark = "- ".to_string();
        if let Some(at) = list {
            // The item before may have no end tag
            self.blocks.truncate(at + 1);
            if let BlockKind::List {
                number: Some(number),
                ..
            } = &mut self.blocks[at].kind
            {
                // Clients only read up to three digits
                if *number < 1000 {
                    mark = format!("{number}. ");
                }
                *number = number.saturating_add(1);
            }
        } else {
            self.end_block(|kind| matches!(kind, BlockKind::Item { .. }));
        }
        self.start_block(BlockKind::Item {
            mark,
            is_written: false,
        });
    }

    /// Start a new line, or a paragraph, before and after some elements.
    fn break_around(&mut self, name: &str) {
        let breaks = breaks_around(name);
        if breaks > 0 {
            self.end_line();
            self.breaks = self.breaks.max(breaks);
        }
    }

    /// Only lists in other lists have no space around them.
    fn break_around_list(&mut self) {
        let is_list = |it: &Block| matches!(it.kind, BlockKind::List { .. });
        if !self.blocks.iter().any(is_list) {
            self.breaks = 2;
        }
    }

    fn break_line(&mut self) {
        self.end_line();
        let most = if self.has_fence { 3 } else { 2 };
        self.breaks = (self.breaks + 1).min(most);
    }

    /// How text looks that is written now.
    fn look(&self) -> Look {
        let open = (0..self.styles.len()).filter(|it| self.styles[*it] > 0);
        let mut style = open.map(|index| 1 << index).sum::<u8>();
        if style & CODE != 0 {
            // Marks in it would show
            style = CODE;
        } else if self.heading.is_some() {
            // They already look like it
            style &= !STRONG;
        }
        Look {
            style,
            link: self.link.as_ref().map(|link| link.index),
        }
    }

    fn write(&mut self, text: &str) {
        // It would become a part of the number
        if std::mem::take(&mut self.is_raised)
            && text.starts_with(|c: char| c.is_ascii_digit())
        {
            self.write("^");
        }
        let has_text = markdown::has_text(text);
        self.has_text |= has_text;
        if let Some(link) = &self.link {
            self.links[link.index].has_text |= has_text;
        }
        let text = text.chars().filter(|c| {
            c.is_whitespace() || !c.is_control() && !markdown::is_invisible(*c)
        });
        let look = self.look();
        for c in text {
            if !c.is_whitespace() {
                self.write_space(look);
                self.push(c, look);
            } else if c == '\n' && self.pre_depth > 0 {
                self.break_line();
            } else {
                self.is_blank |= c == '\u{a0}';
                self.add_space(c, look);
            }
        }
    }

    fn add_space(&mut self, c: char, look: Look) {
        let space = self.space.get_or_insert(Piece {
            text: String::new(),
            look,
        });
        space.look = common_look(space.look, look);
        if self.pre_depth > 0 {
            space.text.push(c);
        } else if space.text.is_empty() {
            space.text.push(' ');
        }
    }

    /// Write the space before text, which only looks like the text around it if
    /// both look the same.
    fn write_space(&mut self, look: Look) {
        let Some(space) = self.space.take() else {
            return;
        };
        let before = self.line.last().map(|piece| piece.look);
        if before.is_none() && self.pre_depth == 0 {
            return;
        }
        let around = common_look(before.unwrap_or_default(), look);
        let look = common_look(space.look, around);
        for c in space.text.chars() {
            self.push(c, look);
        }
    }

    fn push(&mut self, c: char, look: Look) {
        // One more, so that the line is cut off where it can be
        if self.line_chars > self.max_chars {
            self.end_line();
            self.is_full = true;
        }
        if self.is_full {
            return;
        }
        self.line_chars += 1;
        match self.line.last_mut() {
            Some(piece) if piece.look == look => piece.text.push(c),
            _ => self.line.push(Piece {
                text: c.into(),
                look,
            }),
        }
    }

    fn start_link(&mut self, tag: &Tag) {
        self.end_link();
        let target = attribute(tag, "href")
            .or_else(|| attribute(tag, "xlink:href"))
            .and_then(link_target);
        if let Some(target) = target {
            self.link = Some(OpenLink {
                index: self.links.len(),
                room: self.link_room,
            });
            let link = self.read_link(target);
            self.links.push(link);
        }
    }

    fn read_link(&mut self, target: String) -> Link {
        let host = link_host(&target).unwrap_or_else(|| "long link".into());
        let short = format!(" ({host})");
        let long = format!(" ({target})");
        let is_allowed = target.len() <= MAX_URL_BYTES;
        let url = is_allowed.then(|| markdown_url(&target)).flatten();
        let added = if target.chars().count() > MAX_LINK_CHARS {
            url.as_ref().map_or(long.len(), String::len)
        } else {
            0
        };
        let room = self.link_room.checked_sub(added);
        let (shown, url) = match room.filter(|_| is_allowed) {
            Some(room) => {
                self.link_room = room;
                (long, url)
            }
            None => (short, None),
        };
        Link {
            target,
            shown,
            url,
            has_text: false,
        }
    }

    /// Links without text get some, to show where they lead, unless another one
    /// does.
    fn end_link(&mut self) {
        let Some(OpenLink { index, room }) = self.link else {
            return;
        };
        let link = &self.links[index];
        if !link.has_text && self.named.contains(&link.target) {
            self.link_room = room;
            self.end_word();
        } else if !link.has_text {
            let had_text = self.has_text;
            self.end_word();
            self.write("link");
            self.end_word();
            self.has_text = had_text;
            self.links[index].has_text = false;
        }
        self.link = None;
    }

    /// Put a space between texts that would be read as one, such as a URL.
    fn end_word(&mut self) {
        if !self.line.is_empty() && self.space.is_none() {
            self.add_space(' ', self.look());
        }
    }

    fn end_line(&mut self) {
        self.space = None;
        self.line_chars = 0;
        let line = std::mem::take(&mut self.line);
        let is_blank = std::mem::take(&mut self.is_blank);
        if line.is_empty() && is_blank {
            self.breaks = self.breaks.max(2);
        }
        if line.is_empty() || self.is_full {
            return;
        }
        // Text could end the block early, and after a mark that only shows as
        // text, it wouldn't start
        if self.is_code
            && (text_of(&line).contains(FENCE) || self.starts_deep_item())
        {
            self.end_code();
        }
        let mut start = self.start_line();
        let mut room = self.max_chars;
        if self.is_code {
            let indent = self.indent();
            if !self.has_fence {
                start.push_str(&format!("{FENCE}\n{indent}"));
            }
            // For its end
            room = room.saturating_sub("\n".len() + indent.len() + FENCE.len());
        } else if let Some(level) = self.heading {
            start.push_str(&"#".repeat(level));
            start.push(' ');
        }
        let room = room.saturating_sub(
            self.markdown.chars().count() + start.chars().count(),
        );
        let mut text = self.render(&line);
        if text.chars().count() > room {
            self.is_full = true;
            let count = line.iter().map(|it| it.text.chars().count()).sum();
            let ends = (1..=count).collect::<Vec<_>>();
            let render = |end: usize| self.render(&cut_off(&line, end));
            let end = ends
                .partition_point(|end| render(*end).chars().count() <= room);
            text = render(end);
            if text.is_empty() {
                return;
            }
        }
        self.last_link = line.iter().rev().find_map(|it| it.look.link);
        self.markdown.push_str(&start);
        self.markdown.push_str(&text);
        self.has_fence = self.is_code;
    }

    fn end_code(&mut self) {
        self.is_code = false;
        if std::mem::take(&mut self.has_fence) {
            let end = format!("\n{}{FENCE}", self.indent());
            self.markdown.push_str(&end);
        }
    }

    /// The line breaks before a line, and the marks of the blocks it is in.
    fn start_line(&mut self) -> String {
        let mut breaks = std::mem::take(&mut self.breaks);
        if self.starts_next_item() {
            breaks = 1;
        }
        let mut start = String::new();
        if !self.markdown.is_empty() {
            let around = self.indent();
            for _ in 1..breaks {
                start.push('\n');
                start.push_str(around.trim_end());
            }
            start.push('\n');
        }
        self.last_blocks = self.blocks.iter().map(|it| it.id).collect();
        let shown = self.blocks.iter_mut().filter(|block| block.is_shown());
        for (depth, block) in shown.enumerate() {
            let is_nested = depth < MAX_DEPTH;
            let indent = block.indent();
            match &mut block.kind {
                // Those in too much show as text
                BlockKind::Item { mark, is_written } if !*is_written => {
                    *is_written = true;
                    start.push_str(mark);
                }
                _ if is_nested => start.push_str(&indent),
                _ => {}
            }
        }
        start
    }

    /// What a line starts with that goes on in the blocks of the last one.
    fn indent(&self) -> String {
        let shown = self.blocks.iter().filter(|block| block.is_shown());
        shown
            .take(MAX_DEPTH)
            .filter(|block| self.last_blocks.contains(&block.id))
            .map(Block::indent)
            .collect()
    }

    /// Whether the line starts an item that is in too much to be read as one.
    fn starts_deep_item(&self) -> bool {
        let shown = self.blocks.iter().filter(|block| block.is_shown());
        shown.skip(MAX_DEPTH).any(Block::is_new_item)
    }

    /// Whether the line starts an item of a list that has some already.
    fn starts_next_item(&self) -> bool {
        self.blocks.windows(2).any(|it| {
            self.last_blocks.contains(&it[0].id)
                && matches!(it[0].kind, BlockKind::List { .. })
                && it[1].is_new_item()
        })
    }

    /// A line as Markdown, or only as text where clients would misread its
    /// marks.
    fn render(&self, line: &[Piece]) -> String {
        let mut marked = MarkedLine::default();
        // The same without marks
        let mut plain = String::new();
        let mut add_plain = |text: &str| {
            if self.is_code {
                plain.push_str(text);
            } else {
                markdown::escape_piece(text, &mut plain);
            }
        };
        for pieces in line.chunk_by(|a, b| a.look.link == b.look.link) {
            let text = text_of(pieces);
            add_plain(&text);
            // Links that go on in other lines only lead there once
            let link = pieces[0]
                .look
                .link
                .filter(|it| {
                    Some(*it) != self.last_link && !self.is_said(*it, &text)
                })
                .map(|it| &self.links[it]);
            if let Some(link) = link {
                add_plain(&link.shown);
            }
            let url = link
                .filter(|_| !has_address(&text))
                .and_then(|link| link.url.as_deref());
            if url.is_some() {
                marked.close_styles(0);
                marked.mark("[");
            }
            for piece in pieces {
                marked.write(piece);
            }
            if let Some(url) = url {
                marked.close_styles(0);
                marked.end_link(url);
            } else if let Some(link) = link {
                marked.write(&Piece {
                    text: link.shown.clone(),
                    look: Look::default(),
                });
            }
        }
        marked.close_styles(0);
        if self.is_code {
            return plain;
        }
        let mut text = if marked.is_ambiguous {
            plain
        } else {
            marked.text
        };
        markdown::escape_start(&mut text, 0);
        text
    }

    /// Whether the text of a link is where it leads.
    fn is_said(&self, link: usize, text: &str) -> bool {
        let target = &*self.links[link].target;
        let digits = |text: &str| {
            text.replace([' ', '\u{a0}', '+', '-', '.', '(', ')'], "")
        };
        without_scheme(text) == without_scheme(target)
            || target
                .strip_prefix("tel:")
                .is_some_and(|number| digits(number) == digits(text))
    }
}

impl Block {
    /// Lists only show with their items.
    fn is_shown(&self) -> bool {
        !matches!(self.kind, BlockKind::List { .. })
    }

    /// Whether it is an item whose mark isn't written yet.
    fn is_new_item(&self) -> bool {
        matches!(
            self.kind,
            BlockKind::Item {
                is_written: false,
                ..
            }
        )
    }

    /// What the lines in it start with, after the first one.
    fn indent(&self) -> String {
        match &self.kind {
            BlockKind::Quote => "> ".into(),
            BlockKind::List { .. } => String::new(),
            BlockKind::Item { mark, .. } => " ".repeat(mark.len()),
        }
    }
}

/// A line of Markdown that is being written.
#[derive(Default)]
struct MarkedLine {
    text: String,
    /// The open ones of [`STYLES`], outermost first.
    open: Vec<(u8, &'static str)>,
    /// Where the text after the last link starts.
    link_end: usize,
    /// Whether the last word of that has what every URL does.
    may_have_url: bool,
    /// Whether clients may read a mark in another way.
    is_ambiguous: bool,
}

impl MarkedLine {
    fn mark(&mut self, mark: &str) {
        if self.is_ambiguous {
            // Only the plain text is used then
            return;
        }
        let text = &self.text[self.link_end..];
        let start = text.len().saturating_sub(MAX_WORD_BYTES);
        let text = &text[text.ceil_char_boundary(start)..];
        let word = text.rsplit(char::is_whitespace).next().unwrap_or_default();
        // It may be a URL that starts before that
        self.is_ambiguous |= start > 0
            && word.len() == text.len()
            && (self.may_have_url || word.is_ascii());
        // A backslash would escape it, a URL would go on with it, and code
        // would go on with more
        self.is_ambiguous |= word.ends_with('\\')
            || has_open_url(word)
            || mark == "`" && word.ends_with('`');
        self.text.push_str(mark);
        if mark.starts_with('*') {
            let before = self.text.trim_end_matches('*');
            let count = self.text.len() - before.len();
            let count = count - usize::from(before.ends_with('\\'));
            // Two marks for italic would be one for bold
            self.is_ambiguous |= count > 3 || count == 2 && mark == "*";
        }
    }

    /// Close the styles that `style` doesn't have, and those in them.
    fn close_styles(&mut self, style: u8) {
        let kept = self.open.iter().take_while(|it| style & it.0 != 0).count();
        for (_, mark) in self.open.split_off(kept).into_iter().rev() {
            self.mark(mark);
        }
    }

    fn write(&mut self, piece: &Piece) {
        let Look { style, .. } = piece.look;
        self.close_styles(style);
        // A space can't follow an opening mark
        let text = piece.text.trim_start();
        let space = piece.text.len() - text.len();
        self.text.push_str(&piece.text[..space]);
        for it in STYLES {
            if !text.is_empty() && style & it.0 != 0 && !self.open.contains(&it)
            {
                self.mark(it.1);
                self.open.push(it);
            }
        }
        if style & CODE != 0 && !text.contains('`') {
            self.mark("`");
            self.text.push_str(text);
            self.text.push('`');
        } else {
            markdown::escape_piece(text, &mut self.text);
        }
        let mut words = piece.text.rsplit(char::is_whitespace);
        let last = words.next().unwrap_or_default();
        self.may_have_url &= words.next().is_none();
        self.may_have_url |= last.contains('.') || last.contains("//");
    }

    fn end_link(&mut self, url: &str) {
        self.mark("](");
        self.text.push_str(url);
        self.text.push(')');
        self.link_end = self.text.len();
        self.may_have_url = false;
    }
}

/// Whether a word has a URL that goes on with what follows. Clients also find
/// those without a protocol.
fn has_open_url(word: &str) -> bool {
    let mut after_domain = word
        .split('.')
        .skip(1)
        .skip_while(|it| !it.starts_with(char::is_alphabetic));
    after_domain.any(|it| it.contains(['/', '?', '#', ':']))
        || markdown::has_url(word)
}

fn text_of(pieces: &[Piece]) -> String {
    pieces.iter().map(|piece| &*piece.text).collect()
}

/// The start of a line, without a part of a link.
fn cut_off(line: &[Piece], max_chars: usize) -> Vec<Piece> {
    let mut start = Vec::<Piece>::new();
    let mut room = max_chars;
    for piece in line {
        let end = piece.text.char_indices().nth(room).map(|(end, _)| end);
        if let Some(end) = end {
            if let Some(link) = piece.look.link {
                while start.pop_if(|it| it.look.link == Some(link)).is_some() {}
            } else {
                let mut piece = piece.clone();
                piece.text.truncate(end);
                start.push(piece);
            }
            break;
        }
        room -= piece.text.chars().count();
        start.push(piece.clone());
    }
    remove_last_link(&mut start);
    start
}

/// Remove a link at the end of a line that goes on, which can have several
/// styles.
fn remove_last_link(line: &mut Vec<Piece>) {
    let text = text_of(line);
    let mut rest = markdown::without_last_link(&text).trim_end().len();
    for piece in &mut *line {
        piece.text.truncate(rest);
        rest -= piece.text.len();
    }
    line.retain(|piece| !piece.text.is_empty());
}

/// How a space between two texts looks. Styles end where links start.
fn common_look(a: Look, b: Look) -> Look {
    if a.link != b.link {
        return Look::default();
    }
    Look {
        style: a.style & b.style,
        link: a.link,
    }
}

/// Where an element counts in [`Writer::styles`].
fn style_index(name: &str) -> Option<usize> {
    let style = match name {
        "b" | "strong" => STRONG,
        "s" | "strike" | "del" => STRIKETHROUGH,
        "i" | "em" => EMPHASIS,
        "code" | "tt" | "kbd" | "samp" => CODE,
        _ => return None,
    };
    Some(style.trailing_zeros() as usize)
}

/// Whether an element has an end tag.
fn has_content(name: &str) -> bool {
    ![
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link",
        "meta", "source", "track", "wbr",
    ]
    .contains(&name)
}

/// How many lines to break before and after an element.
fn breaks_around(name: &str) -> u8 {
    match name {
        "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote"
        | "pre" | "hr" => 2,
        "address" | "article" | "aside" | "body" | "center" | "dd" | "div"
        | "details" | "dl" | "dt" | "fieldset" | "figcaption" | "figure"
        | "footer" | "form" | "header" | "legend" | "li" | "main" | "nav"
        | "ol" | "option" | "section" | "summary" | "table" | "tr" | "ul" => 1,
        _ => 0,
    }
}

/// Whether an element isn't shown, such as a text that is only for previews.
fn is_hidden(tag: &Tag) -> bool {
    attribute(tag, "hidden").is_some()
        || style_of(tag, "display") == "none"
        || matches!(&*style_of(tag, "max-height"), "0" | "0px")
            && style_of(tag, "overflow") == "hidden"
}

/// What the style of an element says about a property, if it does. The last rule
/// counts, except that important ones go first.
fn style_of(tag: &Tag, property: &str) -> String {
    let style = attribute(tag, "style").unwrap_or_default();
    let style = style.replace(char::is_whitespace, "").to_ascii_lowercase();
    style
        .split(';')
        .filter_map(|rule| rule.strip_prefix(property)?.strip_prefix(':'))
        .max_by_key(|value| value.ends_with("!important"))
        .map(|value| value.trim_end_matches("!important").into())
        .unwrap_or_default()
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
    let mut target = String::new();
    for c in href.trim().chars() {
        if c.is_control() || markdown::is_invisible(c) {
            continue;
        } else if c.is_whitespace() {
            target.push_str("%20");
        } else {
            target.push(c);
        }
    }
    if target.is_empty() || target.starts_with('#') {
        return None;
    }
    let start = target.to_ascii_lowercase();
    let is_code = ["javascript:", "data:", "cid:"]
        .iter()
        .any(|scheme| start.starts_with(scheme));
    (!is_code).then_some(target)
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

fn without_scheme(link: &str) -> &str {
    ["https://", "http://", "mailto:"]
        .iter()
        .find_map(|scheme| link.strip_prefix(scheme))
        .unwrap_or(link)
        .trim_end_matches('/')
}

/// Whether a text could be a link itself. Clients don't link those elsewhere.
fn has_address(text: &str) -> bool {
    // Browsers take these for dots
    let text = text.replace(['。', '．', '｡', '․'], ".");
    let mut after_dots = text.split('.').skip(1);
    after_dots.any(|it| it.starts_with(char::is_alphabetic))
        || text.contains('@')
        || text.contains("//")
}

/// A URL as clients read it in a link, with what could end it encoded.
fn markdown_url(target: &str) -> Option<String> {
    let url = Url::parse(target).ok()?;
    let host = url.host_str()?;
    // Clients don't link those that may lead elsewhere than they seem to
    let is_plain = matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && host.contains('.')
        && !host.ends_with('.')
        && !host.contains('_')
        && !host.contains("xn--");
    let mut encoded = String::new();
    for c in url.as_str().chars() {
        if "()[]{}*|~`'\"<>\\^!".contains(c) {
            encoded.push_str(&format!("%{:02X}", u32::from(c)));
        } else {
            encoded.push(c);
        }
    }
    let ends_it = |c: char| !c.is_ascii_alphanumeric() && !"/=&#_-".contains(c);
    (is_plain
        && encoded.is_ascii()
        && encoded.len() <= MAX_URL_BYTES
        && !encoded.ends_with(ends_it)
        && !encoded.contains(".."))
    .then_some(encoded)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const MAX_TIME: Duration = Duration::from_secs(2);

    fn markdown_of(html: &str) -> String {
        read(html, 10_000, usize::MAX).text
    }

    fn read(html: &str, max_chars: usize, link_room: usize) -> Markdown {
        let deadline = Instant::now() + MAX_TIME;
        to_markdown(html, deadline, max_chars, link_room, false)
    }

    #[test]
    fn html_becomes_markdown() {
        for (html, markdown) in [
            ("a \n b<br>c<br><br><br>d", "a b\nc\n\nd"),
            ("<div>a</div><div><br></div><div>b</div>", "a\n\nb"),
            (
                "<p>a<b>b</b> <i>c</i></p>\n<p>d &amp; &lt;e&gt;</p>",
                "a**b** *c*\n\nd & <e>",
            ),
            (
                "<table><tr><th>Total</th><td>$1</td></tr><tr><td>x",
                "Total $1\nx",
            ),
            ("<h1>a <b>b</b></h1><h5>c</h5>d", "# a b\n\n### c\n\nd"),
            ("#<b>1</b> a<br>#", "#**1** a\n#"),
            ("<b>$19</b><sup>99</sup> 1 <sup>2</sup>", "**$19**^99 1 2"),
            ("a<sup>2</sup> 1<sup>st</sup> 1<sup></sup>2", "a2 1st 12"),
            (
                "<div>a</div><div>&nbsp;</div><div>&nbsp;b</div>c",
                "a\n\nb\nc",
            ),
            ("<pre>a  b\n  c\n</pre>d", "a  b\n  c\n\nd"),
            (
                "<title>t</title><style>p{}</style><script>'<p>'</script>a<!-- b -->",
                "a",
            ),
            ("a<style>never closed <p>b", "a"),
            ("<svg><style/><title/></svg><p>a</p>", "a"),
        ] {
            assert_eq!(markdown_of(html), markdown, "{html}");
        }
    }

    #[test]
    fn quotes_and_lists_nest() {
        for (html, markdown) in [
            (
                "x<ul><li>a<li><p>b</p><p>c</p></li><li></li></ul>d",
                "x\n\n- a\n- b\n\n  c\n\nd",
            ),
            (
                "<ol start=999><li><pre><code>*a*</code></pre><li>b</ol>",
                "999. ```\n     *a*\n     ```\n- b",
            ),
            (
                "<blockquote><blockquote><blockquote><blockquote><blockquote>\
                 <ul><li><pre><code>*a*",
                "> > > > > - `*a*`",
            ),
            (
                "<ol start=9><li>a<ul><li>b</ul><li>c</ol>",
                "9. a\n   - b\n10. c",
            ),
            (
                "Hi<blockquote>a<p>b</p><blockquote>c</blockquote></blockquote>\
                 <blockquote>d</blockquote>e",
                "Hi\n\n> a\n>\n> b\n>\n> > c\n\n> d\n\ne",
            ),
            ("<blockquote><ul><li>a</li></ul></blockquote>", "> - a"),
            // Clients don't nest them deeper
            (
                &format!("{}a<ul><li>b", "<blockquote>".repeat(9)),
                "> > > > > a\n> > > > >\n> > > > > - b",
            ),
            ("<li>a</li></ul></blockquote>b", "- a\n\nb"),
            ("<li>a<li>b", "- a\n- b"),
        ] {
            assert_eq!(markdown_of(html), markdown, "{html}");
        }
    }

    #[test]
    fn styles_only_get_marks_that_clients_read() {
        for (html, markdown) in [
            ("<b> a </b>b", "**a** b"),
            ("<b>a <i>b</i></b><s>c</s>", "**a *b***~~c~~"),
            ("<b>a</b><i>b</i>", "**a***b*"),
            ("<i>a</i><s></s><i>b</i>", "*ab*"),
            ("a<i> <b>b</b> c</i>", "a ***b*** *c*"),
            (
                "<i><a href='https://a.b/'>c<br>d</a>e</i>",
                "[*c*](https://a.b/)\n*de*",
            ),
            ("<b><s>a</b> b</s>", "**~~a~~** ~~b~~"),
            (
                "<i>a <a href='https://a.b/c'>b</a> c</i>",
                "*a* [*b*](https://a.b/c) *c*",
            ),
            // Five asterisks aren't marks
            ("<b>a<i>b</b>c</i>", "abc"),
            ("<b>a<br>b</b>", "**a**\n**b**"),
            ("<b></b>a<b> </b>", "a"),
            ("<pre> <b>a  b</b> c", " **a  b** c"),
            ("<h1>https://a.b/<b>*c*</b></h1>", "# https://a.b/%2Ac%2A"),
            ("<b>a</b> b.c/<b>d</b>", "a b.c/d"),
            ("<b>a b.c</b>", "**a b.c**"),
            ("<b style='font-weight: normal'>a</b>", "a"),
            ("<table><td><b>a<td>b", "**a** b"),
            ("<b>- a</b>", "**- a**"),
            ("<b>*a*</b>_b_", r"**\*a\***\_b_"),
            ("C:\\<b>a</b>", "C:\\a"),
            ("https://a.b/<b>c</b>", "https://a.b/c"),
            ("<code>a*b</code> <code>c`</code>", "`a*b` c\\`"),
            ("<code>a<b>b</b></code>", "`ab`"),
            ("<code>a<a href='//b.c'>b</a></code>", "ab (//b.c)"),
            (
                "x<pre><code class=x>\n\na\n\n\n  *b* &lt;\n</code></pre>c",
                "x\n\n```\na\n\n\n  *b* <\n```\n\nc",
            ),
            (
                "<blockquote><pre><code>a\n\nb</pre></blockquote>",
                "> ```\n> a\n>\n> b\n> ```",
            ),
            (
                "<pre><code>a <b>b</b></code></pre><b>c</b> d",
                "```\na b\n```\n\n**c** d",
            ),
            (
                "<pre><code><div>a</div><div>b</div>c</code></pre>",
                "```\na\nb\nc\n```",
            ),
            (
                "<pre>a <code>b<br><code>c</code></code></pre>d",
                "a `b`\n```\nc\n```\n\nd",
            ),
            (
                "<pre><code>a\nb```\n*c*</code></pre>",
                "```\na\n```\nb\\`\\`\\`\n`*c*`",
            ),
        ] {
            assert_eq!(markdown_of(html), markdown, "{html}");
        }
        // A URL goes on with what follows it, however long it is
        for c in ["c", "\u{e9}"] {
            let url = format!("https://a.b/{}", c.repeat(MAX_WORD_BYTES));
            let html = format!("{url}<b>d</b>");
            assert_eq!(markdown_of(&html), format!("{url}d"));
        }
        // Chinese has no spaces between words
        let text = "\u{4e2d}".repeat(MAX_WORD_BYTES);
        let html = format!("1/2 {text}<b>{text}?</b>");
        assert_eq!(markdown_of(&html), format!("1/2 {text}**{text}?**"));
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
            ("<div hidden>a</br>b<img></img>c</div>d", "d"),
            ("<p style='display:block'>a", "a"),
            ("<p style='display:none;display:block'>a", "a"),
            (
                "<p style='display:none!important;display:block'>a</p>b",
                "b",
            ),
            (
                "<p style='max-height:0;overflow:hidden;max-height:none'>a",
                "a",
            ),
            ("<img alt=a style='display:none' />b", "b"),
            ("<div style='max-height:0;overflow:hidden'>a</div>b", "b"),
            ("<div style='max-height:0'>a</div>b", "a\nb"),
            ("a\u{200b}\u{0}\u{e0041}\u{e0fff}\u{1bca0}\u{13430}b", "ab"),
        ] {
            let found = read(html, 100, usize::MAX);
            assert_eq!((&*found.text, found.is_all), (text, true), "{html}");
        }
        assert!(!read("a<div hidden>b", 100, usize::MAX).is_all);
    }

    #[test]
    fn links_show_where_they_lead() {
        for (html, markdown) in [
            (
                "<a href='https://a.b/c?d=1&amp;e=2'>here</a>.",
                "[here](https://a.b/c?d=1&e=2).",
            ),
            (
                "<a href='https://a.b/(c)_*d*'><b>x</b> [y]</a>",
                r"[**x** \[y\]](https://a.b/%28c%29_%2Ad%2A)",
            ),
            (
                "<a href='https://a.b/'>a.b</a> <a href='mailto:x@y.z'>x@y.z</a>",
                "a.b x@y.z",
            ),
            ("<a href='mailto:x@y.z'>Al</a>", "Al (mailto:x@y.z)"),
            ("<a href='tel:+15551234'>+1 555-1234</a>", "+1 555-1234"),
            ("<a href='tel:123'>12</a>", "12 (tel:123)"),
            ("<a href='tel:*21*5#'>21 5</a>", "21 5 (tel:\\*21\\*5#)"),
            ("<a href='tel:x'>Al</a>", "Al (tel:x)"),
            (
                "<pre><code>x <a href='//b.c'>a.b</a> <a href='//d.e'>d</a>",
                "```\nx a.b (//b.c) d (//d.e)\n```",
            ),
            (
                "<pre><a href='//b.c'><code>a</code></pre>d</a> e",
                "```\na (//b.c)\n```\n\nd e",
            ),
            (
                "<pre><code>``` <a href='https://a.b/'>c</a>*",
                "\\`\\`\\` [`c`](https://a.b/)`*`",
            ),
            // Clients don't take these texts
            (
                "<a href='https://evil.example'>https://bank.example</a>",
                "https://bank.example (https://evil.example)",
            ),
            (
                "<a href='https://evil.example'>bank.example",
                "bank.example (https://evil.example)",
            ),
            // Nor these targets
            (
                "<a href='https://bank.example@evil.example'>a</a>",
                "a (https://bank.example@evil.example)",
            ),
            ("<a href='http://localhost/'>a</a>", "a (http://localhost/)"),
            ("<a href='//evil.example'>a</a>", "a (//evil.example)"),
            ("<a href='#top'>a</a><a href='javascript:x'>b</a>", "ab"),
            (
                "<a href='https://a.b'><div><img alt='Open it'></div>now</a>c",
                "[Open it](https://a.b/)\nnowc",
            ),
            (
                "<a href='https://a.b'><img src='x'></a>c",
                "[link](https://a.b/) c",
            ),
            ("<a href='https://a.b'></a>", "[link](https://a.b/)"),
            // Only if no other one leads there
            (
                "<ul><li><a href='https://a.b'><img></a><li>x\
                 <a href='https://a.b'><img></a> <a href='https://a.b'>c</a>\
                 <a href='https://a.b?d'><img></a></ul>",
                "- x [c](https://a.b/) [link](https://a.b/?d)",
            ),
            (
                "https://a.b<a href='//c.d'><img></a>.e.f <a href='//c.d'>g</a>",
                "https://a.b .e.f g (//c.d)",
            ),
            (
                "https://a.b.<a href='//c.d'><img></a>c",
                "https://a.b. link (//c.d) c",
            ),
            (
                "https://a.b.<a href='//c.d'><img alt='e'></a>f",
                "https://a.b. e (//c.d) f",
            ),
            (
                "<b><a href='https://a.b'>a<img alt='b'>c</a></b>",
                "[**a b c**](https://a.b/)",
            ),
            ("https://a.b<a href='#c'><img></a>.d", "https://a.b .d"),
            (
                "<pre><a href='//c.d'><img></a>a <a href='//c.d'><img></a> \
                 <a href='//c.d'>b",
                "a  b (//c.d)",
            ),
            ("<area alt='a' href='//b.c'>d", "a (//b.c)d"),
            // One that goes on only shows once
            (
                "<a href='//b.c'><table><td>a<td><b>b</b></table></a>",
                "a **b** (//b.c)",
            ),
            (
                "<pre><a href='https://b.c/d'>a  b</a> c",
                "[a  b](https://b.c/d) c",
            ),
            // With what can't be seen or could end it
            (
                "<a href=' //b.c/d e\n\u{202e}\u{1}\u{e0041}'>a</a>",
                "a (//b.c/d%20e)",
            ),
            ("<a href='https://a.b/'>c。d</a>", "c。d (https://a.b/)"),
            (
                "<a href='https://a_b.c.d/'>a...</a>",
                "a... (https://a_b.c.d/)",
            ),
            ("<svg><a xlink:href='//b.c'>a</a></svg>", "a (//b.c)"),
        ] {
            assert_eq!(markdown_of(html), markdown, "{html}");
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
            let text = read(&html, 1000, 0).text;
            assert_eq!(text, format!("a ({short})"), "{link}");
        }
        let html = "<a href='https://a.b/c'>a</a>";
        assert_eq!(read(html, 1000, 0).text, "[a](https://a.b/c)");
        // Icons stay if the link with text has no room
        let long = "a".repeat(50);
        let html =
            format!("<a href='//a.b'></a>c<br><a href='//a.b'>{long}</a>");
        assert_eq!(read(&html, 30, 0).text, "link (//a.b) c");
        // Those that are left out take no room
        let link = format!("https://a.b/{path}");
        let html = format!("<a href='{link}'></a><a href='{link}'>a</a>");
        assert_eq!(read(&html, 1000, link.len()).text, format!("[a]({link})"));
    }

    #[test]
    fn what_does_not_fit_is_cut_off_whole() {
        let html = "<ul><li><b>ab cd</b> <a href='https://a.b/c'>ef</a> gh\
                    <li>x.example/y z</ul>";
        let whole = "- **ab cd** [ef](https://a.b/c) gh\n- x.example/y z";
        for max_chars in 0..whole.len() {
            let found = read(html, max_chars, usize::MAX);
            assert!(!found.is_all, "{max_chars}");
            assert!(found.text.chars().count() <= max_chars);
            for (mark, count) in [("**", 2), ("](https://a.b/c)", 1)] {
                let found = found.text.matches(mark).count();
                assert!(found == 0 || found == count, "{max_chars}");
            }
            assert_eq!(
                found.text.contains("x.ex"),
                found.text.contains("x.example/y"),
                "{max_chars}"
            );
        }
        let found = read(html, whole.len(), usize::MAX);
        assert_eq!((&*found.text, found.is_all), (whole, true));
        // Spaces at the end of lines don't count
        let row = format!("a{}\n", " ".repeat(100));
        let code = format!("<pre><code>{}", row.repeat(9));
        let found = read(&code, 25, usize::MAX);
        assert_eq!(found.text, format!("```\n{}```", "a\n".repeat(9)));
        assert!(found.is_all);
        let code = format!("<pre><code>a{}b\nc", " ".repeat(200));
        assert!(!read(&code, 25, usize::MAX).is_all);
        let code = format!("<pre><code>a{}</code></pre>b", " ".repeat(200));
        let found = read(&code, 25, usize::MAX);
        assert_eq!((&*found.text, found.is_all), ("```\na\n```\n\nb", true));
        let found = read("<pre><code>a\nb\nc", 11, usize::MAX);
        assert_eq!((&*found.text, found.is_all), ("```\na\nb\n```", false));
        for (line, start) in [
            ("abcdefghijklmnopq", "abcdefghijkl"),
            ("ab (bank.example)", "ab"),
            ("\"ab\":\"bank.example", "\"ab\":\""),
        ] {
            let html = format!("<pre><code>{line}\nx");
            let found = read(&html, 20, usize::MAX);
            assert_eq!(found.text, format!("```\n{start}\n```"));
            assert!(!found.is_all);
            let html = format!("<blockquote>{html}");
            let found = read(&html, 26, usize::MAX);
            assert_eq!(found.text, format!("> ```\n> {start}\n> ```"));
        }
    }

    #[test]
    fn links_are_never_cut_in_two() {
        for html in [
            "a <s>bank.example.co",
            "a bank.example<b>.co</b>",
            "a <a href='//b.c'>bank.example</a>",
        ] {
            for max_chars in 0..40 {
                let found = read(&format!("{html}mmm"), max_chars, usize::MAX);
                assert!(found.is_all || !found.text.contains("bank"));
            }
        }
        // Nor does the text of one stay without where it leads
        let link = "https://bank.example log in (https://evil.example/)";
        for (max_chars, before) in
            (0..90).flat_map(|it| [(it, ""), (it, "x.y")])
        {
            let html = format!(
                "a<br><a href='//a.b'>c</a>{before}\
                 <a href='https://evil.example/'>https://bank.example log in</a>\
                 {}",
                "b".repeat(99)
            );
            let text = read(&html, max_chars, usize::MAX).text;
            assert_eq!(text.contains("bank"), text.contains(link), "{text}");
            assert_eq!(text.contains('c'), text.contains("c (//a.b)"));
            assert_eq!(text.contains("evil"), text.contains(link));
        }
    }

    #[test]
    fn crafted_html_takes_little_time() {
        let attributes = (0..).map(|n| format!(" a{n}")).take(100_000);
        for html in [
            "<div><blockquote>".repeat(50_000),
            "<b><p>".repeat(100_000),
            "<a href=https://a.b>x".repeat(50_000),
            "<table><tr><td>".repeat(50_000),
            "<ul><li></ol>".repeat(50_000),
            "<b>a</b><i>b</i>".repeat(50_000),
            format!("<pre><code>{}", "a\n".repeat(400_000)),
            format!("<div hidden>{}", "<b><i></u></i>".repeat(50_000)),
            format!("<a{}>", attributes.collect::<String>()),
            "&".repeat(1_000_000),
            format!(
                "<pre><a href=https://a.b/{}>{}",
                "x".repeat(500_000),
                "a ".repeat(50_000)
            ),
            format!(
                "<a href=//{}>{}",
                "x".repeat(4_000),
                "<td>a".repeat(9_000)
            ),
            "<!--".repeat(250_000),
        ] {
            let start = std::time::Instant::now();
            markdown_of(&html);
            let elapsed = start.elapsed();
            assert!(elapsed < MAX_TIME * 2, "{elapsed:?} {}", &html[..20]);
        }
    }
}
