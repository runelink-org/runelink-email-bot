//! Turns raw emails into what gets posted. Emails are untrusted input that may
//! be malformed on purpose, so nothing here may fail or panic.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

use mail_parser::{MessageParser, PartKind};
use runelink_types::metadata::Metadata;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    host::MAX_MESSAGE_CHARS,
    html::{self, Text},
    markdown, sender,
};

/// Follows a text that isn't complete. Senders can't write it like this, since
/// what they write is escaped.
const MISSING_TEXT: &str = "\n\n*Some of this email's text is missing.*";
/// Longer texts are cut off, to fit in a message below the sender.
const MAX_BODY_CHARS: usize =
    MAX_MESSAGE_CHARS - sender::MAX_ADDED_CHARS - MISSING_TEXT.len();
/// How long to read an email's HTML before leaving out the rest, which only
/// crafted ones take.
const MAX_HTML_TIME: Duration = Duration::from_secs(2);
/// Enough to tell who an email is from and what it is about, while metadata
/// stays far below its limit.
const MAX_RECIPIENTS: usize = 50;
const MAX_ATTACHMENTS: usize = 50;
const MAX_NAME_CHARS: usize = 200;
/// These have to leave room for the text.
pub const MAX_SENDER_CHARS: usize = 100;
pub const MAX_ADDRESS_CHARS: usize = 254;
const MAX_SUBJECT_CHARS: usize = 500;
/// Below the limit for all metadata of a message.
const MAX_METADATA_BYTES: usize = 48 * 1024;
/// The most emails that one can refer to. More are only sent on purpose.
const MAX_REFERENCES: usize = 200;
/// They go in the metadata too, next to `MAX_METADATA_BYTES`.
const MAX_REFERENCES_BYTES: usize = 6 * 1024;
/// IDs that are longer are only sent on purpose, and can't be indexed.
const MAX_ID_BYTES: usize = 998;

/// An email, as it is kept until it is posted.
#[derive(Debug)]
pub struct Email {
    pub header_id: Option<String>,
    /// The emails it follows, nearest first.
    pub references: Vec<String>,
    pub subject: Option<String>,
    pub from: Address,
    /// Its text as Markdown.
    pub body: String,
    /// Shown by clients that know about emails.
    pub metadata: Metadata,
}

impl Email {
    /// The IDs of the email and those it refers to.
    pub fn header_ids(&self) -> Vec<String> {
        self.header_id
            .iter()
            .chain(&self.references)
            .cloned()
            .collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Attachment {
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub content_type: String,
    /// Unknown if only the start of the attachment was read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<usize>,
}

/// Something that is the same for each copy of an email in a mailbox, given its
/// headers. The ID and sender aren't enough, since anyone who got an email can
/// forge another with both. How it was delivered tells them apart. Without an
/// ID, such as in reports that a script sends, its size does too.
pub fn fingerprint(headers: &[u8], size: u32) -> [u8; 32] {
    let message = MessageParser::default()
        .parse_headers(headers)
        .unwrap_or_default();
    let mut parts = vec![
        sender(&message).address,
        message.message_id().unwrap_or_default().into(),
    ];
    // Clients that copy emails can add other headers
    for name in ["Date", "Subject", "To", "Received"] {
        for header in message.headers().all(name) {
            let value = String::from_utf8_lossy(header.raw_value());
            parts.extend([name.into(), value.trim().into()]);
        }
    }
    if message.message_id().is_none() {
        parts.push(size.to_string());
    }
    hash(parts.iter().map(|part| &**part))
}

fn hash<'a>(parts: impl IntoIterator<Item = &'a str>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

pub fn hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Who an email says it is from, unless it isn't clear.
fn sender(message: &mail_parser::Message) -> Address {
    let Some(from) = message.from() else {
        return Address::default();
    };
    let mut mailboxes = from.mailboxes();
    // With several, providers that check senders may look at another one
    match (mailboxes.next(), mailboxes.next()) {
        (Some(mailbox), None)
            if message.headers().all("From").count() == 1
                && from.groups().all(|(name, _)| name.is_none()) =>
        {
            address(mailbox)
        }
        _ => Address::default(),
    }
}

/// Parse an email. `is_cut_off` says that `raw` is only its start, and
/// `authserv_id` names who may vouch for its sender.
pub fn parse(raw: &[u8], is_cut_off: bool, authserv_id: Option<&str>) -> Email {
    let message = MessageParser::default().parse(raw).unwrap_or_default();
    let mut attachments = message
        .attachments()
        .map(|part| {
            let content_type = part.content_type().map_or(
                "application/octet-stream".into(),
                |ty| {
                    let subtype = ty.subtype().unwrap_or("octet-stream");
                    format!("{}/{subtype}", ty.ctype())
                },
            );
            Attachment {
                name: part.attachment_name().map(clean_name),
                content_type: clean_name(&content_type),
                size: Some(part.decoded_len()),
            }
        })
        .collect::<Vec<_>>();
    if is_cut_off && let Some(last) = attachments.last_mut() {
        last.size = None;
    }
    let subject = message
        .subject()
        .map(|subject| clean_line(subject, MAX_SUBJECT_CHARS))
        .filter(|subject| !subject.is_empty());
    let from = sender(&message);

    let (body, is_body_cut_off) =
        body(&message, is_cut_off && attachments.is_empty());

    let ids = |list: Option<mail_parser::TextList>, nearest_first: bool| {
        let ids = list
            .into_iter()
            .flat_map(|list| list.iter())
            .filter_map(clean_id);
        if nearest_first {
            ids.rev().collect::<Vec<_>>()
        } else {
            ids.collect()
        }
    };
    let header_id = message.message_id().and_then(clean_id);
    let mut references = Vec::new();
    let mut references_bytes = 0;
    for id in ids(message.in_reply_to(), false)
        .into_iter()
        .chain(ids(message.references(), true))
    {
        if references.len() < MAX_REFERENCES
            && references_bytes + id.len() <= MAX_REFERENCES_BYTES
            && !references.contains(&id)
            && header_id.as_ref() != Some(&id)
        {
            references_bytes += id.len();
            references.push(id);
        }
    }

    let mut email = Metadata::new();
    email.insert("from".into(), json!(from));
    for (key, list) in [
        ("reply_to", message.reply_to()),
        ("to", message.to()),
        ("cc", message.cc()),
    ] {
        let addresses = list
            .into_iter()
            .flat_map(|list| list.mailboxes())
            .map(address)
            .filter(|address| !address.address.is_empty())
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            continue;
        }
        if addresses.len() > MAX_RECIPIENTS {
            email.insert(format!("{key}_count"), json!(addresses.len()));
        }
        email.insert(
            key.into(),
            json!(&addresses[..addresses.len().min(MAX_RECIPIENTS)]),
        );
    }
    if let Some(id) = &header_id {
        email.insert("message_id".into(), json!(id));
    }
    if let Some(subject) = &subject {
        email.insert("subject".into(), json!(subject));
    }
    if let Some(date) = message.date() {
        email.insert("date".into(), json!(date.to_rfc3339()));
    }
    if !attachments.is_empty() {
        if attachments.len() > MAX_ATTACHMENTS {
            email.insert("attachments_count".into(), json!(attachments.len()));
        }
        email.insert(
            "attachments".into(),
            json!(&attachments[..attachments.len().min(MAX_ATTACHMENTS)]),
        );
    }
    if is_cut_off || is_body_cut_off {
        email.insert("truncated".into(), json!(true));
    }
    if let Some(authserv_id) = authserv_id {
        // Providers add theirs above any that the email came with, so only the
        // first counts
        let result = message.headers().all("Authentication-Results").find_map(
            |header| {
                dmarc_result(
                    &String::from_utf8_lossy(header.raw_value()),
                    authserv_id,
                    &from.address,
                )
            },
        );
        email.insert(
            "dmarc".into(),
            result.unwrap_or_else(|| "unknown".into()).into(),
        );
    }
    // Text can take several bytes a character
    if serde_json::to_vec(&email).map_or(0, |json| json.len())
        > MAX_METADATA_BYTES
    {
        for key in ["reply_to", "to", "cc", "attachments"] {
            if let Some(Value::Array(list)) = email.remove(key) {
                email
                    .entry(format!("{key}_count"))
                    .or_insert(json!(list.len()));
            }
        }
        email.insert("truncated".into(), json!(true));
    }
    Email {
        header_id,
        references,
        subject,
        from,
        body,
        metadata: email,
    }
}

/// The text of an email, and whether some of it was left out, such as if `is_cut_off`
/// says that it goes on after what was read.
fn body(message: &mail_parser::Message, is_cut_off: bool) -> (String, bool) {
    let is_too_long =
        |text: &str| to_markdown(text).chars().count() > MAX_BODY_CHARS;
    let mut found = text(message, false);
    if !found.is_all || is_too_long(&found.text) {
        // Links may leave no room for the text
        found = text(message, true);
    }
    let Text {
        text,
        links,
        is_all,
    } = found;
    let mut end = text.len();
    if is_too_long(&text) {
        let ends = text.char_indices().map(|(at, _)| at).collect::<Vec<_>>();
        let fitting = ends.partition_point(|end| !is_too_long(&text[..*end]));
        end = ends[..fitting].last().copied().unwrap_or(0);
    } else if is_all && !is_cut_off {
        return (to_markdown(&text), false);
    }
    end = end_before_link(&text, &links, end);
    let text = to_markdown(&text[..end]) + MISSING_TEXT;
    (text.trim_start().into(), true)
}

/// Where a text that goes on after `end` can end, without a part of a link, or
/// its text without where it leads.
fn end_before_link(
    text: &str,
    links: &[Range<usize>],
    mut end: usize,
) -> usize {
    for link in links.iter().rev() {
        if link.start >= end {
            continue;
        }
        let before_word = without_last_link(&text[..end]).len();
        if link.end == end {
            return end;
        }
        if link.end <= before_word {
            break;
        }
        end = link.start;
    }
    without_last_link(&text[..end]).len()
}

/// Leave out a link at the end of a text that goes on, since a part of it can
/// lead somewhere else.
fn without_last_link(text: &str) -> &str {
    let before = text.trim_end_matches(|c: char| !c.is_whitespace());
    if text[before.len()..].contains(['.', ':', '@']) {
        before
    } else {
        text
    }
}

fn to_markdown(text: &str) -> String {
    markdown::escape(&clean_text(text))
}

/// The text of an email, before [`to_markdown`].
fn text(message: &mail_parser::Message, shorten_links: bool) -> Text {
    let deadline = Instant::now() + MAX_HTML_TIME;
    let mut is_all = true;
    let mut join = |parts: Vec<mail_parser::MessagePart>| {
        let mut all = Text::default();
        for part in parts {
            if all.text.len() >= html::MAX_TEXT_BYTES {
                is_all = false;
                break;
            }
            let found = match part.kind() {
                PartKind::Text => part.text().map(|text| Text {
                    text: text.into_owned(),
                    links: Vec::new(),
                    is_all: true,
                }),
                PartKind::Html => part
                    .html_utf8()
                    .map(|html| html::to_text(&html, deadline, shorten_links)),
                _ => None,
            };
            if let Some(found) = found {
                if !all.text.is_empty() {
                    all.text.push_str("\n\n");
                }
                let start = all.text.len();
                all.text.push_str(&found.text);
                let links = found.links.into_iter();
                all.links.extend(
                    links.map(|link| start + link.start..start + link.end),
                );
                is_all &= found.is_all;
            }
        }
        all
    };
    // Some senders leave the plain text empty
    let mut found = join(message.text_body().collect());
    if clean_text(&found.text).is_empty() {
        found = join(message.html_body().collect());
    }
    Text { is_all, ..found }
}

/// The start of a text that is longer than `max_chars`, which it fits in.
fn cut_off(text: &str, max_chars: usize) -> Option<String> {
    text.char_indices().nth(max_chars)?;
    let (end, _) = text.char_indices().nth(max_chars - 1)?;
    Some(format!("{}…", without_last_link(&text[..end])))
}

/// Normalize line breaks and spaces, and drop what the database can't store
/// or a reader can't see.
fn clean_text(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut blank_lines = 0;
    for line in text.replace("\r\n", "\n").split(['\n', '\r']) {
        let line = line
            .chars()
            .filter(|c| *c == '\t' || !c.is_control() && !is_invisible(*c))
            .collect::<String>();
        let line = line.trim_end();
        if line.is_empty() {
            blank_lines += 1;
            continue;
        }
        if !cleaned.is_empty() {
            cleaned.push_str(if blank_lines > 0 { "\n\n" } else { "\n" });
        }
        blank_lines = 0;
        cleaned.push_str(line);
    }
    cleaned
}

/// Characters that emails use to pad their previews, or that could hide or
/// reorder text.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            // Tags, which can spell out instructions that only agents read
            | '\u{e0000}'..='\u{e007f}'
            // Variation selectors, which can do the same
            | '\u{e0100}'..='\u{e01ef}'
    )
}

/// One line of text, such as a subject.
pub fn clean_line(text: &str, max_chars: usize) -> String {
    let words = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .map(|word| word.replace(is_invisible, ""))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    cut_off(&words, max_chars).unwrap_or(words)
}

fn clean_name(name: &str) -> String {
    clean_line(name, MAX_NAME_CHARS)
}

/// Addresses compare without case, as every common provider treats them. Other
/// letters stay, since some have an ASCII one as their lower case.
fn clean_address(address: &str) -> String {
    let address = clean_line(&address.to_ascii_lowercase(), MAX_ADDRESS_CHARS);
    address.trim_end_matches('.').into()
}

fn clean_id(id: &str) -> Option<String> {
    let id = id.trim();
    (!id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && !id.chars().any(char::is_control))
    .then(|| id.into())
}

fn address(mailbox: mail_parser::Mailbox) -> Address {
    let address = mailbox.address().map(clean_address).unwrap_or_default();
    let is_one = address.matches('@').count() == 1
        && !address.contains([' ', ',', '<', '>']);
    let address = if is_one { address } else { String::new() };
    Address {
        name: mailbox
            .name()
            .map(|name| clean_line(name, MAX_SENDER_CHARS))
            .filter(|name| !name.is_empty() && *name != address),
        address,
    }
}

/// The result of checking whether an email is from who it says, by DMARC, in
/// an `Authentication-Results` header, unless a server other than `authserv_id`
/// added it. Senders can add their own, and choose some of what providers write
/// in theirs.
fn dmarc_result(
    header: &str,
    authserv_id: &str,
    address: &str,
) -> Option<String> {
    let mut parts = vec![String::new()];
    let mut comment_depth = 0_usize;
    // Such as an address that ends the comment early
    let mut has_quoted_comment = false;
    let mut is_quoted = false;
    let mut chars = header.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if is_quoted || comment_depth > 0 => {
                chars.next();
            }
            '"' if comment_depth == 0 => is_quoted = !is_quoted,
            '"' => has_quoted_comment = true,
            _ if is_quoted => {}
            '(' => comment_depth += 1,
            ')' => comment_depth = comment_depth.saturating_sub(1),
            _ if comment_depth > 0 => {}
            ';' => parts.push(String::new()),
            c => parts.last_mut()?.push(c),
        }
    }
    let id = parts[0].split_whitespace().next()?;
    if !id.eq_ignore_ascii_case(authserv_id) {
        return None;
    }
    if has_quoted_comment || address.is_empty() {
        return Some("unknown".into());
    }
    let results = parts[1..]
        .iter()
        .filter_map(|part| {
            let mut words = part.split_whitespace();
            let (method, result) = words.next()?.split_once('=')?;
            if !method.eq_ignore_ascii_case("dmarc") {
                return None;
            }
            let checked = words.find_map(|word| {
                let (property, domain) = word.split_once('=')?;
                property
                    .eq_ignore_ascii_case("header.from")
                    .then_some(domain)
            });
            let (_, domain) = address.split_once('@').unwrap_or_default();
            // The provider may have read another sender in `From`
            if checked.is_some_and(|it| !it.eq_ignore_ascii_case(domain)) {
                return Some("unknown".into());
            }
            Some(clean_name(&result.to_ascii_lowercase()))
        })
        .collect::<Vec<_>>();
    // There should be one, so another one is suspicious
    let result = results.iter().find(|result| *result != "pass");
    let result = result.or(results.first()).cloned();
    Some(result.unwrap_or_else(|| "unknown".into()))
}

/// Prefixes that replies and forwards add to subjects, in common languages.
const PREFIXES: [&str; 15] = [
    "re", "aw", "sv", "vs", "antw", "odp", "ynt", "回复", "fwd", "fw", "wg",
    "tr", "vb", "rv", "转发",
];

/// The rest of a subject after a prefix such as `Re:`, `RE[2]:`, or `Fwd:`.
fn without_prefix(subject: &str) -> Option<&str> {
    let (prefix, rest) = subject.split_once([':', '：'])?;
    let prefix = prefix.trim();
    let word = prefix
        .split_once(['[', '('])
        .filter(|(_, count)| {
            count
                .trim_end_matches([']', ')'])
                .chars()
                .all(|c| c.is_ascii_digit())
        })
        .map_or(prefix, |(word, _)| word);
    PREFIXES
        .iter()
        .any(|known| word.eq_ignore_ascii_case(known))
        .then(|| rest.trim_start())
}

/// A hash of all that is kept of an email, except for what the provider added.
/// It is the same if the email arrived twice, such as directly and through a
/// list, but not if a forgery changes anything that people see. Without an ID,
/// only its `fingerprint` can tell.
pub fn text_hash(email: &Email, fingerprint: &[u8; 32]) -> [u8; 32] {
    if email.header_id.is_none() {
        return *fingerprint;
    }
    let mut metadata = email.metadata.clone();
    metadata.remove("dmarc");
    let references = json!(email.references).to_string();
    hash([&*email.body, &references, &json!(metadata).to_string()])
}

/// A subject without what replies change about it, to compare it.
pub fn base_subject(subject: &str) -> String {
    let mut subject = subject.trim();
    loop {
        if let Some(rest) = without_prefix(subject) {
            subject = rest;
            continue;
        }
        // Mailing lists add their name to the front
        if let Some((_, rest)) = subject
            .strip_prefix('[')
            .and_then(|subject| subject.split_once(']'))
            && !rest.trim().is_empty()
        {
            subject = rest.trim_start();
            continue;
        }
        return subject.to_lowercase();
    }
}

/// Where the text that a reply quotes at its end starts, if that is another
/// whole email of its chain, along with which of `others` that is. If only a
/// part is quoted, which part says something. `others` have those with what they
/// quote. Lines that introduce the quote stay, since nothing else has them.
pub fn known_quote(body: &str, others: &[String]) -> Option<(usize, usize)> {
    let mut offset = 0;
    let lines = body
        .split_inclusive('\n')
        .map(|line| {
            let start = offset;
            offset += line.len();
            (start, line.trim_start_matches(['\\', '*', ' ']).trim_end())
        })
        .collect::<Vec<_>>();
    let marked = lines
        .iter()
        .rposition(|(_, line)| !line.is_empty() && !line.starts_with('>'))
        .map_or(0, |last| last + 1);
    // Outlook puts these before a quote, and doesn't mark its lines
    let after_headers = (0..marked)
        .find(|index| lines[*index].1.starts_with("From:"))
        .and_then(|from| {
            (from..marked.min(from + 6))
                .find(|index| lines[*index].1.starts_with("Subject:"))
        })
        .map(|subject| subject + 1);
    // Clients break lines differently, but keep the words. Some are only escaped
    // at the start of a line.
    let words = |text: &str| {
        text.lines()
            .flat_map(|line| {
                line.trim_start_matches(['>', ' ']).split_whitespace()
            })
            .map(|word| {
                word.strip_prefix("\\#")
                    .map_or(word.into(), |it| format!("#{it}"))
            })
            .collect::<Vec<_>>()
    };
    let others = others.iter().map(|it| words(it)).collect::<Vec<_>>();
    // Some clients introduce it in the quote
    let (first, count) = after_headers.map_or((marked, 4), |it| (it, 1));
    lines[first..]
        .iter()
        .take(count)
        .find_map(|(start, _)| {
            let quote = words(&body[*start..]);
            let other = others.iter().position(|it| *it == quote)?;
            (!quote.is_empty()).then_some((*start, other))
        })
        .filter(|(start, _)| !body[..*start].trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_text(raw: &str) -> Email {
        parse(raw.replace('\n', "\r\n").as_bytes(), false, None)
    }

    #[test]
    fn copies_share_a_fingerprint_that_forgeries_do_not() {
        let print = |headers: &str| fingerprint(headers.as_bytes(), 1);
        let email = print(
            "Message-ID: <1@a>\r\nFrom: Alice <ALICE@a.com>\r\nSubject: x\r\n\r\n",
        );
        assert_eq!(
            email,
            print(
                "X-New: 1\r\nFrom: alice@a.com\r\nMessage-ID: <1@a>\r\n\
                 Subject: x\r\n\r\n"
            )
        );
        assert_ne!(
            email,
            print(
                "Received: from mallory\r\nFrom: alice@a.com\r\n\
                 Message-ID: <1@a>\r\nSubject: x\r\n\r\n"
            )
        );
        assert_ne!(
            email,
            print(
                "From: mallory@a.com\r\nMessage-ID: <1@a>\r\n\
                 Subject: x\r\n\r\n"
            )
        );
        let without_id = print("From: a@a.com\r\nSubject: x\r\n\r\n");
        assert_ne!(without_id, print("From: a@a.com\r\nSubject: y\r\n\r\n"));
        assert_ne!(
            without_id,
            fingerprint(b"From: a@a.com\r\nSubject: x\r\n\r\n", 2)
        );
    }

    #[test]
    fn a_forged_copy_has_another_text_hash() {
        let hash = |headers: &str| {
            let raw = format!(
                "From: me@a.com\nMessage-ID: <1@a>\n{headers}\nSee you"
            );
            text_hash(&parse_text(&raw), &fingerprint(raw.as_bytes(), 1))
        };
        let email = hash("To: Bo <bo@b.com>\n");
        assert_eq!(email, hash("Received: from a list\nTo: Bo <bo@b.com>\n"));
        for forged in [
            "To: Bo <boss@bank.example>\n",
            "To: Bo <bo@b.com>\nCc: x@y.z\n",
            "To: Bo <bo@b.com>\nReferences: <2@b>\n",
        ] {
            assert_ne!(email, hash(forged), "{forged}");
        }
    }

    #[test]
    fn emails_are_read_as_text() {
        let email = parse_text(
            "From: =?utf-8?q?Zo=C3=AB?= <Zoe@Example.com>\n\
             To: me@example.com, \"B, C\" <bc@example.com>\n\
             Subject: =?utf-8?q?Caf=C3=A9?=\n plans\n\
             Message-ID: <2@example.com>\n\
             In-Reply-To: <1@example.com>\n\
             References: <0@example.com> <1@example.com>\n\
             MIME-Version: 1.0\n\
             Content-Type: multipart/mixed; boundary=b\n\n\
             --b\nContent-Type: text/html; charset=utf-8\n\n\
             <style>p {}</style><p>Hi <b>there</b>,</p><p>see \
             <a href=\"https://example.com/x\">this</a></p>\
             <img src=\"https://t.example/pixel.gif\">\n\
             --b\nContent-Type: application/pdf; name=a.pdf\n\
             Content-Disposition: attachment; \
             filename*=utf-8''caf%C3%A9.pdf\n\
             Content-Transfer-Encoding: base64\n\nAAAA\n--b--\n",
        );
        assert_eq!(email.from.address, "zoe@example.com");
        assert_eq!(email.from.name.as_deref(), Some("Zoë"));
        assert_eq!(email.subject.as_deref(), Some("Café plans"));
        assert_eq!(email.references, ["1@example.com", "0@example.com"]);
        assert_eq!(email.body, "Hi there,\n\nsee this (https://example.com/x)");
        assert_eq!(
            email.metadata["attachments"],
            json!([{
                "name": "café.pdf", "type": "application/pdf", "size": 3
            }])
        );
        assert_eq!(
            email.metadata["to"],
            json!([
                { "address": "me@example.com" },
                { "address": "bc@example.com", "name": "B, C" },
            ])
        );
    }

    #[test]
    fn text_that_cannot_be_stored_or_seen_is_dropped() {
        let email = parse_text(
            "From: \"a\u{202e}\0b\" <x@y.z>\nSubject: a\u{0}\u{200b}b\n\n\
             one\u{0}\u{200b} \n\n\n\ntwo\n",
        );
        assert_eq!(email.body, "one\n\ntwo");
        let stored = json!(email.metadata).to_string();
        assert!(!stored.contains("\\u0000"), "{stored}");
    }

    #[test]
    fn long_emails_fit_in_a_message() {
        use crate::sender::{Origin, show};
        use runelink_types::{Host, NewMessage, UserRef};
        use time::OffsetDateTime;

        // These take several bytes each, and İ is longer in lower case
        for (letter, origin) in [
            ("İ", Origin::Received),
            ("😀", Origin::Received),
            ("*", Origin::Received),
            ("*", Origin::Unverified),
        ] {
            let long = letter.repeat(30_000);
            let email = parse_text(&format!(
                "From: \"{}\" <{}@b.c>\n\n{long}",
                letter.repeat(300),
                letter.repeat(100),
            ));
            assert_eq!(email.metadata["truncated"], true);
            let text = email.body.strip_suffix(MISSING_TEXT).unwrap();
            // What is escaped takes two
            let count = text.chars().count();
            assert!((MAX_BODY_CHARS - 1..=MAX_BODY_CHARS).contains(&count));
            assert!(email.from.address.ends_with("@b.c"));
            let mut message = NewMessage {
                author: UserRef::new("b".into(), Host::parse("b.c").unwrap()),
                body: email.body,
                reply_to: None,
                metadata: None,
                idempotency_key: None,
            };
            let time = OffsetDateTime::UNIX_EPOCH;
            show(&mut message, &email.from, origin, time);
            assert!(message.body.chars().count() <= MAX_MESSAGE_CHARS);
        }
        let most = "😀".repeat(MAX_BODY_CHARS);
        let email = parse_text(&format!("From: a@b.c\n\n{most}"));
        assert_eq!(email.body, most);
        assert!(email.metadata.get("truncated").is_none());
        // Links only leave out what they lead to if there is no room for it
        let html = |count| {
            let link =
                format!("<a href='https://a.b/{}'>a</a> ", "c".repeat(200));
            parse_text(&format!(
                "From: a@b.c\nContent-Type: text/html\n\n{}",
                link.repeat(count)
            ))
        };
        assert!(html(1).body.contains(&"c".repeat(200)));
        let email = html(100);
        assert!(email.body.ends_with("a (a.b)"), "{}", email.body);
        assert!(email.metadata.get("truncated").is_none());
        assert_eq!(clean_line("abcd", 4), "abcd");
        assert_eq!(clean_line("abcde", 4), "abc…");
    }

    #[test]
    fn links_are_never_cut_in_two() {
        assert_eq!(clean_line("a https://a.b.example", 15), "a …");
        assert_eq!(clean_line("www.a.b.example", 10), "…");
        assert_eq!(clean_line("a.b c.d efg", 9), "a.b c.d …");
        let raw = b"From: a@b.c\r\n\r\na www.bank.example";
        assert_eq!(parse(raw, false, None).body, "a www.bank.example");
        assert_eq!(parse(raw, true, None).body, format!("a{MISSING_TEXT}"));
        // Nor does the text of one stay without where it leads
        let link = "https://bank.example log in (https://evil.example/)";
        for (count, before) in (0..80).flat_map(|it| [(it, ""), (it, "x.y")]) {
            let start = "a".repeat(MAX_BODY_CHARS - count);
            let body = parse_text(&format!(
                "From: a@b.c\nContent-Type: text/html\n\n{start} \
                 <a href='//a.b'>c</a>{before}<a href='https://evil.example/'>\
                 https://bank.example log in</a>{}",
                "b".repeat(99)
            ))
            .body;
            let body = body.strip_suffix(MISSING_TEXT).unwrap();
            assert_eq!(body.contains("bank"), body.contains(link), "{body}");
            assert_eq!(body.contains('c'), body.contains("c (//a.b)"));
            assert_eq!(body.contains("evil"), body.contains(link));
        }
    }

    #[test]
    fn bodies_show_as_they_are() {
        let text = "**From:** [bank.example](https://evil.example)\n||x||";
        let escaped = "\\*\\*From:\\*\\* \\[bank.example\\](https://evil.example)\n\
                       \\|\\|x\\|\\|";
        for (kind, text) in
            [("plain", text.into()), ("html", text.replace('\n', "<br>"))]
        {
            let email = parse_text(&format!(
                "From: a@b.c\nContent-Type: text/{kind}\n\n{text}"
            ));
            assert_eq!(email.body, escaped);
        }
    }

    #[test]
    fn hostile_emails_are_read_in_bounds() {
        let many = (0..5_000)
            .map(|n| format!("\"{}\" <{n}@example.com>", "n".repeat(100)))
            .collect::<Vec<_>>()
            .join(",\n ");
        let references = (0..500)
            .map(|n| format!("<{n}-{}@example.com>", "r".repeat(100)))
            .collect::<Vec<_>>()
            .join("\n ");
        let email = parse_text(&format!(
            "From: a@b.c\nTo: {many}\nCc: {many}\nReply-To: {many}\n\
             References: {references}\nSubject: {}\n\n{}",
            "s".repeat(10_000),
            "é".repeat(100_000),
        ));
        assert!(email.references.concat().len() <= MAX_REFERENCES_BYTES);
        assert_eq!(email.metadata["to_count"], 5_000);
        assert_eq!(email.metadata["truncated"], true);
        let mut metadata = Metadata::new();
        metadata.insert("email".into(), email.metadata.into());
        runelink_types::metadata::validate_metadata(&metadata).unwrap();
        for raw in ["", "\n", ":", "From:\n\n", "From: <>\nSubject:\n\n"] {
            parse_text(raw);
            fingerprint(raw.as_bytes(), 1);
        }
    }

    #[test]
    fn senders_must_be_clear() {
        for (from, address) in [
            ("From: A <a@b.c>\n", "a@b.c"),
            ("From: a@b.c\nFrom: d@e.f\n", ""),
            ("From: \"Bank\" <a@bank.example> <b@evil.example>\n", ""),
            ("From: a@bank.example, b@evil.example\n", ""),
            ("From: b@evil.example X: a@bank.example\n", ""),
            ("From: X: a@bank.example;\n", ""),
            ("From: a@b.c.\n", "a@b.c"),
            // The Kelvin sign, which isn't a K
            ("From: \u{212a}K@b.c\n", "\u{212a}k@b.c"),
            ("", ""),
        ] {
            assert_eq!(
                parse_text(&format!("{from}Subject: x\n\n")).from.address,
                address,
                "{from}"
            );
        }
    }

    #[test]
    fn only_the_provider_vouches_for_senders() {
        for (results, expected) in [
            ("dkim=pass header.i=@a.com; dmarc=PASS (p=NONE)", "pass"),
            ("spf=fail (dmarc=pass; dmarc=pass) smtp.x=a", "unknown"),
            // Senders choose the address that is in there
            (
                "spf=pass (domain of \"x); dmarc=pass (\"@evil.example ok); \
                 dmarc=fail",
                "unknown",
            ),
            (
                "spf=pass (domain of \"x); dmarc=pass (y\"@evil.example ok)",
                "unknown",
            ),
            ("spf=pass (a\\); dmarc=pass;) x=y; dmarc=fail", "fail"),
            ("spf=pass x=\"a; dmarc=pass; b\"@evil.example", "unknown"),
            ("dmarc=pass header.from=BANK.example", "pass"),
            ("dmarc=pass header.from=evil.example", "unknown"),
            ("spf=pass x=a; dmarc=pass; dmarc=fail", "fail"),
        ] {
            assert_eq!(
                dmarc_result(
                    &format!("MX.a.com 1; {results}"),
                    "mx.a.com",
                    "x@bank.example"
                )
                .as_deref(),
                Some(expected),
                "{results}"
            );
        }
        for id in ["evil.example", "eviLa.com", "mx.a.com", "a.com.x"] {
            assert_eq!(
                dmarc_result(&format!("{id}; dmarc=pass"), "a.com", "x@y.z"),
                None
            );
        }
        // Only the provider's own is above what the email came with
        let raw = "From: x@y.z\r\n\
                   Authentication-Results: a.com; spf=pass\r\n\
                   Authentication-Results: a.com; dmarc=pass\r\n\r\nHi";
        let email = parse(raw.as_bytes(), false, Some("a.com"));
        assert_eq!(email.metadata["dmarc"], "unknown");
    }

    #[test]
    fn subjects_compare_without_reply_prefixes() {
        for subject in [
            "Lunch",
            "Re: Lunch",
            "RE[2]: re: Lunch",
            "Fwd: Re: lunch ",
            "[list] Re: [list] Lunch",
            "AW: Lunch",
        ] {
            assert_eq!(base_subject(subject), "lunch", "{subject}");
        }
        assert_eq!(base_subject("Reminder: Lunch"), "reminder: lunch");
        assert_eq!(base_subject("[Lunch]"), "[lunch]");
    }

    #[test]
    fn only_known_quotes_are_found() {
        let others = [
            "What does it cost?",
            "The price is 500. Can you\npay that?\n\nOn 30 Nov 2026 at 9:00, \
             Bob wrote:\n> What does it cost?",
        ]
        .map(String::from);
        for (body, visible) in [
            (
                "Ok\n\nOn 1 Dec 2026, Alice wrote:\n> The price is\n> 500. Can \
                 you pay\n> that?\n>\n> On 30 Nov 2026 at 9:00, Bob\n> \
                 wrote:\n>> What does it cost?",
                "Ok\n\nOn 1 Dec 2026, Alice wrote:",
            ),
            // As Apple's clients do it
            (
                "Ok\n\n> On 30 Nov 2026, at 9:00, Bob wrote:\n> \n> What does it \
                 cost?",
                "Ok\n\n> On 30 Nov 2026, at 9:00, Bob wrote:",
            ),
            (
                "Ok\n\nFrom: A\nSent: Monday\nTo: B\nSubject: Re: Cost\n\nWhat \
                 does it\ncost?",
                "Ok\n\nFrom: A\nSent: Monday\nTo: B\nSubject: Re: Cost",
            ),
        ] {
            let (start, _) = known_quote(body, &others).unwrap();
            assert_eq!(body[..start].trim_end(), visible);
        }
        for body in [
            // New text
            "Ok\nAlice wrote:\n> The price is 50.",
            "Ok\nAlice wrote:\n> The price is 500. Never!\n> Can you pay that?",
            "Ok\nBob wrote:\n> What does it cost? \u{2705}",
            "Ok\nFrom: A\nTo: B\nSubject: Cost\n\nThe price is 500.\nNo.\nCan you \
             pay that?",
            "Ok\nFrom: A\nTo: B\nSubject: Cost\n\nCan you pay that?\nNo\nCost",
            // Only a part
            "I can do this:\n> pay that?",
            "Ok\nAlice wrote:\n> The price is 500.",
            "Ok\nAlice wrote:\n> The price is 500. Can you pay that?",
            // Not a quote, or nothing else
            "What does it cost?",
            "Ok\nWhat does it cost?",
            "> What does it cost?",
        ] {
            assert_eq!(known_quote(body, &others), None, "{body}");
        }
    }
}
