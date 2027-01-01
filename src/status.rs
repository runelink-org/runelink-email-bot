//! How syncing the accounts goes, which a document in the server shows.

use std::sync::{Mutex, MutexGuard, PoisonError};

use time::{OffsetDateTime, macros::format_description};

use crate::markdown;

const MAX_ERROR_CHARS: usize = 300;

/// What the task that syncs an account shares with the rest of the bot.
#[derive(Default)]
pub struct Shared(Mutex<Status>);

impl Shared {
    pub fn status(&self) -> MutexGuard<'_, Status> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_state(&self, state: State) {
        self.status().state = state;
    }
}

/// Counts are from the last time that the mailbox was checked.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub state: State,
    pub checked_at: Option<OffsetDateTime>,
    pub emails: usize,
    pub posts: usize,
    /// How many emails wait to be posted, such as after a failure.
    pub waiting: usize,
    /// Whether a folder or an email can't be read.
    pub has_unreadable: bool,
    /// How many emails are missing, if that is so many that nothing is deleted.
    pub held: Option<usize>,
    /// How many of them someone said to delete.
    pub confirmed: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Connecting,
    /// Nobody logged in to it yet.
    NoLogin,
    /// Reading the mailbox for the first time since it connected.
    Reading,
    Posting {
        left: usize,
    },
    InSync,
    Failed {
        error: String,
        retry_at: OffsetDateTime,
    },
}

/// The text of the status document. `problem` is why the settings aren't used
/// as they are. Each account has its address, its title, and its status.
pub fn document<'a>(
    now: OffsetDateTime,
    problem: Option<&str>,
    accounts: impl Iterator<Item = (&'a str, &'a str, Status)>,
) -> String {
    let mut text = format!(
        "Updated {}. The bot updates this every minute, so if that is longer \
         ago, it isn't running.\n",
        time(now)
    );
    if let Some(problem) = problem {
        text.push_str(&format!(
            "\n🔴 **The settings can't be used:** {}\n",
            one_line(problem)
        ));
    }
    let mut is_empty = true;
    for (address, title, status) in accounts {
        is_empty = false;
        text.push_str(&format!("\n## {}", markdown::escape(address)));
        // The title is the address if the account has none.
        if title != address {
            text.push_str(&format!(" ({})", markdown::escape(title)));
        }
        text.push_str("\n\n");
        text.push_str(&status.list(address));
    }
    if is_empty && problem.is_none() {
        text.push_str(
            "\nThere are no accounts yet. Add one with `/add you@example.com` in \
             the channel for commands.\n",
        );
    }
    text
}

impl Status {
    fn list(&self, address: &str) -> String {
        let state = match &self.state {
            State::Connecting => "🟡 Connecting".into(),
            State::NoLogin => {
                format!("🔴 **Not logged in yet.** {}", login_hint(address))
            }
            State::Reading => "🟡 Reading the mailbox".into(),
            State::Posting { left } => {
                format!("🟡 Posting emails ({left} left)")
            }
            State::InSync => "🟢 In sync".into(),
            State::Failed { error, retry_at } => format!(
                "🔴 **Stopped:** {}. Next try at {}",
                one_line(error),
                time(*retry_at)
            ),
        };
        let mut lines = vec![state];
        if let Some(checked_at) = self.checked_at {
            lines.push(format!("Last checked: {}", time(checked_at)));
            lines.push(format!(
                "Emails: {}, in posts: {}",
                self.emails, self.posts
            ));
        }
        if self.waiting > 0 {
            lines.push(format!("Emails not posted yet: {}", self.waiting));
        }
        if self.has_unreadable {
            lines.push(
                "⚠️ A folder or an email can't be read, so nothing is deleted. \
                 The bot's log says which"
                    .into(),
            );
        }
        if let Some(held) = self.held {
            lines.push(format!(
                "⚠️ **{held} emails are missing from the mailbox**, so nothing is \
                 deleted until they are back. If they are meant to be gone, send \
                 `/delete-missing {address} {held}`"
            ));
        }
        lines.iter().map(|line| format!("- {line}\n")).collect()
    }
}

/// How to log in to an account for the first time.
pub fn login_hint(address: &str) -> String {
    format!("Run `{}` on the bot's machine", login_command(address))
}

/// What to run on the bot's machine to log in to an account.
pub fn login_command(address: &str) -> String {
    format!("runelink-email-bot login {address}")
}

/// An error that may have text from a mail server in it.
fn one_line(error: &str) -> String {
    let words = error.split_whitespace().collect::<Vec<_>>().join(" ");
    let start = words.chars().take(MAX_ERROR_CHARS).collect::<String>();
    markdown::escape(start.trim_end_matches('.'))
}

fn time(time: OffsetDateTime) -> String {
    time.to_offset(time::UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .expect("times have what the format needs")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_document_says_what_to_do() {
        let now = OffsetDateTime::UNIX_EPOCH;
        let accounts = [
            (
                "a_b@c.d",
                "My *work*",
                Status {
                    state: State::InSync,
                    checked_at: Some(now),
                    emails: 3,
                    posts: 2,
                    held: Some(12),
                    ..Default::default()
                },
            ),
            (
                "e@c.d",
                "e@c.d",
                Status {
                    state: State::NoLogin,
                    ..Default::default()
                },
            ),
            (
                "f@c.d",
                "f@c.d",
                Status {
                    state: State::Failed {
                        error: "no\n# *really*.".into(),
                        retry_at: now,
                    },
                    ..Default::default()
                },
            ),
        ];
        let text = document(now, None, accounts.into_iter());
        assert_eq!(
            text.split_once("\n\n").unwrap().1,
            "## a_b@c.d (My \\*work\\*)\n\n\
             - 🟢 In sync\n\
             - Last checked: 1970-01-01 00:00 UTC\n\
             - Emails: 3, in posts: 2\n\
             - ⚠️ **12 emails are missing from the mailbox**, so nothing is \
             deleted until they are back. If they are meant to be gone, send \
             `/delete-missing a_b@c.d 12`\n\
             \n\
             ## e@c.d\n\n\
             - 🔴 **Not logged in yet.** Run `runelink-email-bot login e@c.d` on \
             the bot's machine\n\
             \n\
             ## f@c.d\n\n\
             - 🔴 **Stopped:** no # \\*really\\*. Next try at 1970-01-01 \
             00:00 UTC\n"
        );
        let none = document(now, None, std::iter::empty());
        assert!(none.contains("/add"));
        let wrong = document(now, Some("x"), std::iter::empty());
        assert!(
            wrong.contains("can't be used:** x") && !wrong.contains("/add")
        );
    }
}
