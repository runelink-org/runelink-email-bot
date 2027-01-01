//! The settings that the server's admins change, as JSON in a document or with
//! commands. Nothing secret may go here, since the members can read it.

use std::{
    collections::HashSet,
    ops::{Range, RangeInclusive},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use time::{Date, OffsetDateTime};

use crate::{credentials::provider, host::MAX_TITLE_CHARS};

const DEFAULT_HISTORY_DAYS: u16 = 90;
const DEFAULT_SYNC_INTERVAL: u64 = 60;
const SYNC_INTERVALS: RangeInclusive<u64> = 5..=24 * 60 * 60;

const INTRO: &str = "\
The accounts that the email bot posts emails of. It is easiest to change them \
with commands, which `/help` lists. You can also edit the block below, and the \
bot follows within seconds.

Never put a password here, since everyone in this server can read it.";

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub accounts: Vec<AccountSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sync_interval_seconds: Option<u64>,
}

/// A mailbox to sync.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSettings {
    pub address: String,
    /// The name of its forum, instead of the address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    /// How many days of email to post at least.
    #[serde(default = "default_history_days")]
    pub history_days: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authserv_id: Option<String>,
    /// The folders for these, if the mail provider doesn't say so and their
    /// names aren't English.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drafts: Option<String>,
    /// Folders to skip, with those in them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
}

fn default_history_days() -> u16 {
    DEFAULT_HISTORY_DAYS
}

impl AccountSettings {
    pub fn new(address: String) -> Self {
        Self {
            address,
            title: None,
            history_days: DEFAULT_HISTORY_DAYS,
            authserv_id: None,
            sent: None,
            drafts: None,
            excluded: Vec::new(),
        }
    }

    /// What its forum is called.
    pub fn title(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.address)
    }

    /// What is needed to sync it, since its forum can be renamed meanwhile.
    pub fn without_title(&self) -> Self {
        Self {
            title: None,
            ..self.clone()
        }
    }

    /// The day that `history_days` begins on.
    pub fn synced_since(&self) -> Date {
        let history = time::Duration::days(self.history_days.into());
        (OffsetDateTime::now_utc() - history).date()
    }

    /// The name that the mail provider gives itself in headers it adds.
    pub fn authserv_id(&self) -> Option<&str> {
        let known = || provider(&self.address)?.1;
        self.authserv_id.as_deref().or_else(known)
    }
}

impl Settings {
    /// Read the settings from their document, or say what is wrong with them.
    pub fn read(document: &str) -> Result<Self, String> {
        let json = &document[json_block(document)?];
        let mut settings =
            serde_json::from_str::<Self>(json).map_err(|it| describe(&it))?;
        if settings
            .sync_interval_seconds
            .is_some_and(|it| !SYNC_INTERVALS.contains(&it))
        {
            return Err(format!(
                "sync_interval_seconds must be {} to {}",
                SYNC_INTERVALS.start(),
                SYNC_INTERVALS.end()
            ));
        }
        let mut known = HashSet::new();
        for (index, account) in settings.accounts.iter_mut().enumerate() {
            account.address = clean_address(&account.address)
                .map_err(|error| format!("account {}: {error}", index + 1))?;
            let address = &account.address;
            if !known.insert(address.clone()) {
                // It would be synced twice
                return Err(format!("{address} is listed twice"));
            }
            if account.title.as_ref().is_some_and(|title| {
                title.trim().is_empty()
                    || title.contains(char::is_control)
                    || title.chars().count() > MAX_TITLE_CHARS
            }) {
                return Err(format!(
                    "{address}: title must have 1 to {MAX_TITLE_CHARS} \
                     characters in one line"
                ));
            }
            if account.authserv_id.as_ref().is_some_and(|id| {
                id.is_empty() || id.contains(char::is_whitespace)
            }) {
                return Err(format!("{address}: authserv_id must be a name"));
            }
        }
        Ok(settings)
    }

    /// A new document with the settings.
    pub fn document(&self) -> String {
        format!("{INTRO}\n\n```json\n{}\n```\n", self.json())
    }

    /// Replace the settings in a document, and leave the text around them.
    pub fn write(&self, document: &mut String) -> Result<(), String> {
        let block = json_block(document)?;
        document.replace_range(block, &self.json());
        Ok(())
    }

    fn json(&self) -> String {
        serde_json::to_string_pretty(self).expect("settings are valid JSON")
    }

    /// How often to look for changes in all folders.
    pub fn sync_interval_seconds(&self) -> u64 {
        self.sync_interval_seconds.unwrap_or(DEFAULT_SYNC_INTERVAL)
    }

    pub fn add(&mut self, address: &str) -> Result<(), String> {
        let address = clean_address(address)?;
        if self.accounts.iter().any(|it| it.address == address) {
            return Err(format!("{address} is already in the settings"));
        }
        self.accounts.push(AccountSettings::new(address));
        Ok(())
    }

    pub fn remove(&mut self, address: &str) -> Result<(), String> {
        let address = self.get(address)?.address.clone();
        self.accounts.retain(|it| it.address != address);
        Ok(())
    }

    /// Change a setting of an account. Without a value, it is the default again.
    pub fn set(
        &mut self,
        address: &str,
        setting: &str,
        value: &str,
    ) -> Result<(), String> {
        let account = self.get(address)?;
        let text = (!value.is_empty()).then(|| value.to_string());
        match setting {
            "title" => account.title = text,
            "history_days" => {
                account.history_days = match text {
                    Some(text) => text.parse().map_err(|_| {
                        format!("history_days must be 0 to {}", u16::MAX)
                    })?,
                    None => DEFAULT_HISTORY_DAYS,
                };
            }
            "sent" => account.sent = text,
            "drafts" => account.drafts = text,
            "excluded" => {
                account.excluded = value
                    .split(',')
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
                    .collect();
            }
            "authserv_id" => account.authserv_id = text,
            _ => {
                return Err(
                    "the settings are title, history_days, sent, drafts, \
                            excluded, and authserv_id"
                        .into(),
                );
            }
        }
        Ok(())
    }

    pub fn get(
        &mut self,
        address: &str,
    ) -> Result<&mut AccountSettings, String> {
        let address = clean_address(address)?;
        self.accounts
            .iter_mut()
            .find(|it| it.address == address)
            .ok_or_else(|| format!("{address} isn't in the settings"))
    }

    /// What is different from other settings, as Markdown.
    pub fn changes_since(&self, before: &Self) -> Vec<String> {
        let mut changes = Vec::new();
        for account in &before.accounts {
            if self.find(&account.address).is_none() {
                changes.push(format!(
                    "Removed `{}`. Its forum and its password stay until you \
                     delete them",
                    account.address
                ));
            }
        }
        for account in &self.accounts {
            let address = &account.address;
            match before.find(address) {
                None => changes.push(format!("Added `{address}`")),
                Some(before) => changes.extend(
                    changed_values(before, account)
                        .map(|change| format!("`{address}`: {change}")),
                ),
            }
        }
        changes.extend(changed_values(before, self));
        changes
    }

    /// The addresses that other settings don't have.
    pub fn added_since(&self, before: &Self) -> impl Iterator<Item = &str> {
        self.accounts
            .iter()
            .map(|account| &*account.address)
            .filter(|address| before.find(address).is_none())
    }

    fn find(&self, address: &str) -> Option<&AccountSettings> {
        self.accounts.iter().find(|it| it.address == address)
    }
}

/// Describe which values of an account or of the settings changed.
fn changed_values<T: Serialize>(
    before: &T,
    now: &T,
) -> impl Iterator<Item = String> {
    let [before, now] = [json!(before), json!(now)];
    let keys = [
        "title",
        "history_days",
        "authserv_id",
        "sent",
        "drafts",
        "excluded",
        "sync_interval_seconds",
    ];
    keys.into_iter().filter_map(move |key| {
        let [before, now] = [before.get(key), now.get(key)];
        let show = |value: Option<&serde_json::Value>| match value {
            Some(value) => format!("`{value}`"),
            None => "the default".into(),
        };
        (before != now).then(|| {
            format!("`{key}` is now {} (was {})", show(now), show(before))
        })
    })
}

/// Say what is wrong with the JSON without showing any values, since someone may
/// have put a password in the wrong place.
fn describe(error: &serde_json::Error) -> String {
    let message = error.to_string();
    let has_only_names = ["unknown field", "missing field", "duplicate"]
        .iter()
        .any(|known| message.starts_with(known));
    if error.is_data() && !has_only_names {
        let (line, column) = (error.line(), error.column());
        format!("the JSON has a wrong value at line {line} column {column}")
    } else {
        format!("the JSON can't be read: {message}")
    }
}

/// Where the settings are in their document.
fn json_block(document: &str) -> Result<Range<usize>, String> {
    let mut start = None;
    let mut offset = 0;
    for line in document.split_inclusive('\n') {
        let end = offset + line.len();
        match start {
            None if line.trim().eq_ignore_ascii_case("```json") => {
                start = Some(end);
            }
            Some(start) if line.trim() == "```" => {
                let json = document[start..offset].trim_end();
                return Ok(start..start + json.len());
            }
            _ => {}
        }
        offset = end;
    }
    Err(
        "the document needs a block that starts with ```json and ends with ```"
            .into(),
    )
}

/// An address as it is compared with others. It is shown in Markdown and typed
/// in shells, so it can't have characters that mean something there.
pub fn clean_address(address: &str) -> Result<String, String> {
    let address = address.trim().to_lowercase();
    let is_valid = address.split_once('@').is_some_and(|(name, domain)| {
        !name.is_empty() && !domain.is_empty() && !domain.contains('@')
    }) && !address.starts_with('-')
        && address
            .chars()
            .all(|c| c.is_alphanumeric() || "@.+-_=".contains(c));
    if is_valid {
        Ok(address)
    } else {
        Err("that isn't an email address that the bot supports".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_keep_the_text_around_the_settings() {
        let mut settings = Settings::default();
        let empty = settings.document();
        assert_eq!(Settings::read(&empty), Ok(settings.clone()));
        settings.add("Me@Gmail.com").unwrap();
        assert!(
            settings
                .add("me@gmail.com")
                .unwrap_err()
                .contains("already")
        );
        settings.add("a@b.c").unwrap();
        for (setting, value) in [
            ("title", "My work"),
            ("history_days", "7"),
            ("sent", "Gesendete Objekte"),
            ("excluded", "INBOX.Alt, Papierkorb"),
            ("authserv_id", "mx.b.c"),
        ] {
            settings.set("A@b.c", setting, value).unwrap();
        }
        let mut document = format!("Mine\n{empty}\nMore");
        settings.write(&mut document).unwrap();
        assert!(document.starts_with("Mine\n") && document.ends_with("\nMore"));
        assert_eq!(Settings::read(&document), Ok(settings.clone()));

        let [gmail, other] = &settings.accounts[..] else {
            panic!("there are two");
        };
        assert_eq!(gmail.authserv_id(), Some("mx.google.com"));
        assert_eq!(other.authserv_id(), Some("mx.b.c"));
        assert_eq!(other.history_days, 7);
        assert_eq!([gmail.title(), other.title()], ["me@gmail.com", "My work"]);
        assert_eq!(other.excluded, ["INBOX.Alt", "Papierkorb"]);

        for setting in
            ["title", "history_days", "sent", "excluded", "authserv_id"]
        {
            settings.set("a@b.c", setting, "").unwrap();
        }
        settings.remove("me@gmail.com").unwrap();
        let mut new = Settings::default();
        new.add("a@b.c").unwrap();
        assert_eq!(settings, new);
        assert!(settings.set("a@b.c", "history_days", "-1").is_err());
        assert!(settings.set("a@b.c", "password", "x").is_err());
        assert!(settings.remove("me@gmail.com").is_err());
    }

    #[test]
    fn changes_are_described() {
        let mut before = Settings::default();
        before.add("gone@b.c").unwrap();
        before.add("a@b.c").unwrap();
        assert!(before.changes_since(&before).is_empty());
        let mut now = before.clone();
        now.remove("gone@b.c").unwrap();
        now.add("new@b.c").unwrap();
        now.set("a@b.c", "history_days", "7").unwrap();
        now.set("a@b.c", "sent", "Gesendet").unwrap();
        now.sync_interval_seconds = Some(30);
        assert_eq!(
            now.changes_since(&before),
            [
                "Removed `gone@b.c`. Its forum and its password stay until you \
                 delete them",
                "`a@b.c`: `history_days` is now `7` (was `90`)",
                "`a@b.c`: `sent` is now `\"Gesendet\"` (was the default)",
                "Added `new@b.c`",
                "`sync_interval_seconds` is now `30` (was the default)",
            ]
        );
        assert_eq!(now.added_since(&before).collect::<Vec<_>>(), ["new@b.c"]);
    }

    #[test]
    fn wrong_settings_are_refused() {
        let read =
            |json: &str| Settings::read(&format!("```json\n{json}\n```"));
        assert!(read(r#"{"accounts": [{"address": "a@b.c"}]}"#).is_ok());
        for (json, expected) in [
            ("{", "line 1"),
            (r#"{"accounts": [{"address": "a"}]}"#, "address"),
            (r#"{"accounts": [{"address": "a`b@c.d"}]}"#, "address"),
            (
                r#"{"accounts": [{"address": "a@b.c", "password": "hunter2"}]}"#,
                "unknown field `password`",
            ),
            (
                r#"{"accounts": [{"address": "a@b.c", "history_days": "hunter2"}]}"#,
                "wrong value at line 1",
            ),
            (
                r#"{"accounts": [], "sync_interval_seconds": 4}"#,
                "5 to 86400",
            ),
            (
                r#"{"accounts": [{"address": "a@b.c"}, {"address": "A@b.c"}]}"#,
                "twice",
            ),
            (
                r#"{"accounts": [{"address": "a@b.c", "title": " "}]}"#,
                "title",
            ),
            (
                r#"{"accounts": [{"address": "a@b.c", "authserv_id": ""}]}"#,
                "authserv_id",
            ),
        ] {
            let error = read(json).unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
        assert!(Settings::read("nothing").unwrap_err().contains("block"));
        let other = "Mine\r\n```JSON \r\n{\"accounts\": []}\r\n```\r\n";
        assert_eq!(Settings::read(other), Ok(Settings::default()));
    }
}
