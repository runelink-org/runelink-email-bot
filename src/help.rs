//! What the bot answers to `/help`.

struct Command {
    usage: &'static str,
    summary: &'static str,
    details: &'static str,
}

const COMMANDS: [Command; 5] = [
    Command {
        usage: "/add <address>",
        summary: "add an email account",
        details: "\
It gets its own forum, once its password is set. Never send that here. Run \
`runelink-email-bot login <address>` on the bot's machine instead.

Example: `/add you@example.com`",
    },
    Command {
        usage: "/remove <address>",
        summary: "stop syncing an account",
        details: "\
Its forum and password stay until you delete them. Add it again to go on in the \
same forum, with the default settings.

Example: `/remove you@example.com`",
    },
    Command {
        usage: "/set <address> <setting> <value>",
        summary: "change a setting of an account",
        details: "\
Settings:

- `title`: name of its forum. Renaming the forum works too
- `history_days`: how many days of email to post, besides all unread emails in \
the inbox. Lowering it deletes nothing
- `sent`, `drafts`: names of these folders, if the bot doesn't find them
- `excluded`: folders to skip, separated by commas
- `authserv_id`: for checking senders. The README has more

Leave out the value to go back to the default.

Examples:

- `/set you@example.com title Work`
- `/set you@example.com history_days 365`",
    },
    Command {
        usage: "/delete-missing <address> <count>",
        summary: "confirm that many emails are gone from a mailbox",
        details: "\
Emails that you delete are deleted here a day later. If many are gone at once, \
the bot waits for this, in case something is wrong with the mailbox. The \
`status` document shows the exact command to send.",
    },
    Command {
        usage: "/reload",
        summary: "reconnect everything",
        details: "\
Changes are followed without it. Use it to try again at once after a problem, \
or to get a new forum after deleting one.",
    },
];

/// A list of all commands.
pub fn list() -> String {
    let lines = COMMANDS
        .iter()
        .map(|command| format!("- `{}`: {}\n", command.usage, command.summary));
    format!(
        "{}\nFor more about a command, send `/help` and its name, such as `/help \
         set`.",
        lines.collect::<String>()
    )
}

/// How to use a command, unless there is none with this name.
pub fn explain(command: &str) -> Option<String> {
    let name = command.trim_start_matches('/');
    COMMANDS
        .iter()
        .find(|it| it.usage[1..].split(' ').next() == Some(name))
        .map(|it| format!("`{}`: {}\n\n{}", it.usage, it.summary, it.details))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_listed_and_explained() {
        assert!(list().contains("- `/reload`: reconnect"));
        for name in ["/set", "set"] {
            let details = explain(name).unwrap();
            assert!(details.starts_with("`/set <address>"));
            assert!(details.contains("history_days"));
        }
        assert!(explain("nope").is_none() && explain("/").is_none());
    }
}
