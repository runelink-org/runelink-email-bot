//! How messages show who an email is from, since the bot is the author of all
//! of them. Once messages can have a profile of their own, this is what changes.

use runelink_types::{NewMessage, metadata::Metadata};
use serde_json::json;
use time::{
    OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339,
};

use crate::{
    markdown,
    parse::{self, Address},
};

const GAP: &str = "\n\n";

/// The most characters that [`show`] adds to a message: a name and an address,
/// where each may be escaped, and some more.
pub const MAX_ADDED_CHARS: usize =
    2 * (parse::MAX_SENDER_CHARS + parse::MAX_ADDRESS_CHARS) + 100;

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

/// Show who an email is from and when it arrived, at the top of its message,
/// whose metadata has the rest of what is known about it. `missing_attachments`
/// is how many it had that the message doesn't have, and `may_miss_more` says
/// that it may have had others.
pub fn show(
    message: &mut NewMessage,
    from: &Address,
    origin: Origin,
    received_at: OffsetDateTime,
    missing_attachments: usize,
    may_miss_more: bool,
) {
    let received_at = received_at.to_offset(UtcOffset::UTC);
    let (date, hour, minute) =
        (received_at.date(), received_at.hour(), received_at.minute());
    let mut is_failed = false;
    let metadata = message.metadata.get_or_insert_default();
    if let Some(email) = metadata
        .entry("email")
        .or_insert_with(|| Metadata::new().into())
        .as_object_mut()
    {
        is_failed = email.get("dmarc").is_some_and(|it| it == "fail");
        if let Ok(received_at) = received_at.format(&Rfc3339) {
            email.insert("received_at".into(), received_at.into());
        }
        match origin {
            Origin::Sent => email.insert("sent".into(), json!(true)),
            Origin::Unverified => {
                email.insert("unverified".into(), json!(true))
            }
            Origin::Received => None,
        };
        if missing_attachments > 0 {
            email.insert(
                "missing_attachments".into(),
                json!(missing_attachments),
            );
        }
    }
    let missing = match missing_attachments {
        0 if may_miss_more => " · Attachments may be missing".into(),
        0 => String::new(),
        count => {
            let least = if may_miss_more { "At least " } else { "" };
            let are = if count == 1 { " is" } else { "s are" };
            format!(" · {least}{count} attachment{are} missing")
        }
    };
    message.body = format!(
        "{} · {date} {hour:02}:{minute:02} UTC{missing}{GAP}{}",
        name(from, origin, is_failed),
        message.body
    );
}

/// The text of an email's message, without what [`show`] added.
pub fn text_of(body: &str) -> &str {
    body.split_once(GAP).map_or("", |(_, text)| text)
}

/// The name for a sender. It always shows the address, since anyone can send
/// an email with any name. `is_failed` says that the provider found that it isn't
/// from there.
fn name(from: &Address, origin: Origin, is_failed: bool) -> String {
    let address = markdown::escape_name(&from.address);
    if origin == Origin::Unverified {
        return format!("Unverified: {address}");
    }
    if is_failed {
        return format!("Failed sender check: {address}");
    }
    if address.is_empty() {
        return "Unknown sender".into();
    }
    if !address.is_ascii() {
        // Such as with a Cyrillic "а", to look like another address
        return format!("Not only ASCII: {address}");
    }
    match &from.name {
        // One with an `@` would look like the address
        Some(name)
            if origin != Origin::Sent && !name.contains(['@', '＠', '﹫']) =>
        {
            format!("{} <{address}>", markdown::escape_name(name))
        }
        _ => address,
    }
}

#[cfg(test)]
mod tests {
    use runelink_types::{Host, UserRef};

    use super::*;

    #[test]
    fn messages_show_senders_whose_text_can_be_read_back() {
        let show = |name: &str, address: &str, origin, dmarc: &str, missing| {
            let host = Host::parse("example.com").unwrap();
            let mut message = NewMessage {
                author: UserRef::new("bot".into(), host),
                body: "Hi\n\nthere".into(),
                reply_to: None,
                metadata: Some(Metadata::from_iter([(
                    "email".into(),
                    json!({ "dmarc": dmarc }),
                )])),
                attachments: Vec::new(),
                idempotency_key: None,
                profile_id: None,
                displayed_created_at: None,
            };
            let from = Address {
                address: address.into(),
                name: Some(name.into()),
            };
            let time = OffsetDateTime::from_unix_timestamp(1_767_225_600);
            let time = time.unwrap();
            super::show(&mut message, &from, origin, time, missing, false);
            assert_eq!(text_of(&message.body), "Hi\n\nthere");
            message.body.lines().next().unwrap().to_string()
        };
        use Origin::*;
        for (name, address, origin, expected) in [
            ("Al", "al@b.com", Received, "Al <al@b.com>"),
            ("ceo@bank.example", "al@b.com", Received, "al@b.com"),
            ("Me", "me@b.com", Sent, "me@b.com"),
            ("Me", "me@b.com", Unverified, "Unverified: me@b.com"),
            ("Al", "", Received, "Unknown sender"),
            ("Al", "аl@b.com", Received, "Not only ASCII: аl@b.com"),
            ("||A", "a*@b.com", Received, r"\|\|A <a\*@b.com>"),
        ] {
            assert_eq!(
                show(name, address, origin, "none", 0),
                format!("{expected} · 2026-01-01 00:00 UTC")
            );
        }
        for (origin, expected) in [
            (Received, "Failed sender check: al@b.com"),
            (Unverified, "Unverified: al@b.com"),
        ] {
            assert_eq!(
                show("Al", "al@b.com", origin, "fail", 0),
                format!("{expected} · 2026-01-01 00:00 UTC")
            );
        }
        assert_eq!(
            show("a@b.c", "al@b.com", Received, "pass", 2),
            "al@b.com · 2026-01-01 00:00 UTC · 2 attachments are missing"
        );
    }
}
