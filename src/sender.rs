//! How messages show who an email is from and when it arrived, in place of the
//! bot, which is the author of all of them.

use crate::parse::{Address, Email};

const UNDERLINE: &str = "__";
const GAP: &str = "\n\n";

/// The most characters that [`with_note`] adds to a message.
pub const MAX_ADDED_CHARS: usize = 100;
/// The most characters that hosts take in the name of a message's profile.
const MAX_NAME_CHARS: usize = 256;
/// Clients cut off long ones, but the address after it matters more.
const MAX_SENDER_CHARS: usize = 40;

/// Whether an email is from the mailbox itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// It is in the folder of sent emails.
    Sent,
    /// It only says so, which anyone can do.
    Unverified,
    /// It is from someone else.
    Received,
}

/// Say at the top of an email's message if attachments are missing. `missing` is
/// how many the message doesn't have, and `may_miss_more` says that the email may
/// have had others.
pub fn with_note(text: &str, missing: usize, may_miss_more: bool) -> String {
    let note = match missing {
        0 if may_miss_more => "Attachments may be missing".into(),
        0 => return text.into(),
        count => {
            let least = if may_miss_more { "At least " } else { "" };
            let are = if count == 1 { " is" } else { "s are" };
            format!("{least}{count} attachment{are} missing")
        }
    };
    format!("{UNDERLINE}{note}{UNDERLINE}{GAP}{text}")
}

/// The text of an email's message, without what [`with_note`] added. Senders
/// can't underline text, since what they write is escaped.
pub fn text_of(body: &str) -> &str {
    if body.starts_with(UNDERLINE) {
        body.split_once(GAP).map_or("", |(_, text)| text)
    } else {
        body
    }
}

/// The name that an email's message shows. It always has the address, since
/// anyone can send an email with any name.
pub fn name(email: &Email, origin: Origin) -> String {
    let is_failed = email.metadata.get("dmarc").is_some_and(|it| it == "fail");
    let Address { address, name } = &email.from;
    let shown = match origin {
        _ if address.is_empty() => "Unknown sender".into(),
        // Nobody checks these
        Origin::Sent => address.clone(),
        Origin::Unverified => format!("Unverified: {address}"),
        Origin::Received if is_failed => {
            format!("Failed sender check: {address}")
        }
        // Such as with a Cyrillic "а", to look like another address
        Origin::Received if !address.is_ascii() => {
            format!("Not only ASCII: {address}")
        }
        // A name with an `@` would look like the address
        Origin::Received => name
            .as_ref()
            .filter(|name| !name.contains(['@', '＠', '﹫']))
            .map(|name| {
                format!("{} <{address}>", shorten(name, MAX_SENDER_CHARS))
            })
            .filter(|shown| shown.chars().count() <= MAX_NAME_CHARS)
            .unwrap_or_else(|| address.clone()),
    };
    shorten(&shown, MAX_NAME_CHARS)
}

fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.into();
    }
    let start = text.chars().take(max_chars - 1).collect::<String>();
    format!("{}…", start.trim_end())
}

/// A name that hosts take, if they refuse one for a character in it.
pub fn plain_name(name: &str) -> String {
    name.replace(|c: char| !(' '..='~').contains(&c), "?")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{markdown, parse};

    #[test]
    fn names_say_who_emails_are_from() {
        let name = |name: &str, address: &str, origin, dmarc: &str| {
            let raw = b"Subject: x\r\n\r\n";
            let mut email = parse::parse(raw, false, None);
            email.from = Address {
                address: address.into(),
                name: Some(name.into()),
            };
            email.metadata.insert("dmarc".into(), json!(dmarc));
            super::name(&email, origin)
        };
        use Origin::*;
        for (from, address, origin, expected) in [
            ("Al", "al@b.com", Received, "Al <al@b.com>"),
            ("ceo@bank.example", "al@b.com", Received, "al@b.com"),
            ("Me", "me@b.com", Sent, "me@b.com"),
            ("Me", "mé@b.com", Sent, "mé@b.com"),
            ("Me", "me@b.com", Unverified, "Unverified: me@b.com"),
            ("Al", "", Received, "Unknown sender"),
            ("Al", "аl@b.com", Received, "Not only ASCII: аl@b.com"),
            ("||A", "a*@b.com", Received, "||A <a*@b.com>"),
        ] {
            assert_eq!(name(from, address, origin, "none"), expected);
        }
        for (origin, expected) in [
            (Received, "Failed sender check: al@b.com"),
            (Unverified, "Unverified: al@b.com"),
            (Sent, "al@b.com"),
        ] {
            assert_eq!(name("Al", "al@b.com", origin, "fail"), expected);
        }
        let long = "é".repeat(254);
        assert_eq!(name("Al", &"a".repeat(254), Received, ""), "a".repeat(254));
        let shown = name("Al", &long, Unverified, "");
        assert_eq!(shown.chars().count(), MAX_NAME_CHARS);
        assert!(shown.starts_with("Unverified: é") && shown.ends_with('…'));
        let shown = format!("{}… <al@b.com>", "a".repeat(39));
        assert_eq!(name(&"a".repeat(41), "al@b.com", Received, ""), shown);
        assert_eq!(plain_name("Zoë\u{2800} <z@b.com>"), "Zo?? <z@b.com>");
    }

    #[test]
    fn notes_can_be_told_from_the_text() {
        for (missing, may_miss_more, note) in [
            (0, false, None),
            (0, true, Some("__Attachments may be missing__\n\n")),
            (1, false, Some("__1 attachment is missing__\n\n")),
            (
                100_000,
                true,
                Some("__At least 100000 attachments are missing__\n\n"),
            ),
        ] {
            let note = note.unwrap_or_default();
            assert!(note.chars().count() <= MAX_ADDED_CHARS);
            for text in ["Hi\n\nthere", &markdown::escape("__Hi__\n\nthere")] {
                let body = with_note(text, missing, may_miss_more);
                assert_eq!(body, format!("{note}{text}"));
                assert_eq!(text_of(&body), text);
            }
        }
    }
}
