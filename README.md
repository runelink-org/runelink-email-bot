# Runelink email bot

A bot that posts the emails of your mailboxes in forums of a private [Runelink](https://github.com/runelink-org/runelink) server, where you and your agents can read them. It signs in to an existing host as a normal user, and needs no database or port of its own.

> Status: **WIP**. This version only reads, and never changes your mailbox. It was tested with a local mail server, but not with a real provider yet. Not security-audited.

## Set it up

1. The host needs core 0.10.12 or later. Create a Runelink account for the bot, and an API token for it with `rune account token create`.
2. Create a private server, invite the bot's account, and make it an admin. The bot refuses public servers, and stops posting if it becomes public. Everything it posted before can then be read by anyone who joins, and it doesn't delete that. Invite others only after the first import, since each new post is sent to every member.
3. Copy `config.example.toml` to `config.toml` and edit it.
4. Put the token and the password of each mailbox in files that only the bot's user can read (`chmod 600`), or in environment variables. The bot refuses files that every user can access. They are never in the config, the logs, or Runelink.
5. Run `make build`, then `target/debug/runelink-email-bot config.toml`. Let something such as systemd start it again if it stops. Stopping it at any time is safe.

The bot creates a forum for each mailbox in its server. Only run one bot for each mailbox.

Gmail, iCloud, Yahoo, and Fastmail need an app password, and nothing else has to be set for them. Microsoft only allows OAuth, which isn't supported yet.

| Setting | Meaning |
| --- | --- |
| `host` | The home host of the bot's account. |
| `token_file`, `token_env` | Where the account's API token is. |
| `insecure` | `true` connects to a host on this machine without TLS. |
| `sync_interval_seconds` | How often to look for changes in all folders, 60 by default. |

Each of the `[[mailboxes]]` has these:

| Setting | Meaning |
| --- | --- |
| `address` | The mailbox's address. |
| `server` | The ID and host of the server for its forum, such as `<id>@runelink.chat`. |
| `password_file`, `password_env` | Where its password is. |
| `history_days` | How many days of email to post at first, 90 by default. It has no effect once the forum exists. |
| `imap` | The mail server's `host`, and if needed its `port` (993 by default) and `username` (the address by default). `insecure = true` connects to one on this machine without TLS. |
| `folders` | What folders are for, if your provider doesn't say so and their names aren't English: `sent`, `drafts`, and a list of `excluded` ones. Use full names, such as `INBOX.Papierkorb`. |
| `authserv_id` | The name that your provider gives itself at the start of the `Authentication-Results` headers of emails you receive. With it, messages have the provider's result of checking who emails are really from (DMARC). It has to be the exact name in the header with `dmarc=`, and only the first header with it counts. Only set it if your provider removes headers with this name that emails already came with. Gmail's is known. |

## Try it carefully first

1. Use a mailbox that matters little, and a new private server that only you are in, besides the bot.
2. Set `history_days = 7`.
3. For Gmail, check in its settings for IMAP that folder sizes aren't limited, and in those for labels that All Mail is shown in IMAP.
4. Note the unread count of each folder, and which emails are read or starred. Compare them after the import, and again a day later. Nothing should have changed.
5. Watch the log for `Can't read` and `ERROR`.

## How emails appear

- Each chain of replies is a post, and each email in it, received or sent, is a message. The message shows its sender's address, mostly with their name, and when it arrived, in place of the bot and the time it was posted. A changed subject starts a new post.
- A post is open while an email of its chain is in the inbox, and closed otherwise.
- Email that you delete, or move to spam or trash, is deleted in Runelink a day later, in case it comes back. Its post closes at once if nothing else of it is in the inbox. Only time in which the bot runs and reaches the mail server counts, and it starts again when the bot does. So a bot that is restarted every day, or on a computer that is off every night, never deletes anything. It also deletes nothing while a folder or an email can't be read, however long that lasts. If it is a folder that you can't open, add it to `excluded`. A post goes with its last email, unless someone wrote in it.
- If ten or more emails, and over a quarter of them, are missing at the same time, the bot logs an error, says so in the forum's description unless it has another one, and deletes nothing until none are missing any more. That includes emails that you delete in the meantime. A loss that stays below these limits isn't noticed, even if more follows after it was deleted. If you meant to delete the emails, stop the bot and run it with `--delete-missing <address>` for this mailbox. Its log says how many emails it deletes, which are those that are missing at that time, and then `--delete-missing is done`. It goes on as usual after that, and stops again if many more go missing. If something can't be read, it only logs an error, and you have to run it again later. Don't leave this in a service file, since each start would then confirm a loss. Deleting their posts in Runelink also works.
- Emails from your own address count as sent by you only if they are in the folder of sent emails, since anyone can put your address in `From`. Others are shown as `Unverified`, after a few minutes without one there, or a day if a folder or email can't be read. Emails that failed the provider's check (see `authserv_id`) are shown as `Failed sender check`.
- Drafts, spam, and trash aren't posted, and neither is email from before the first import's `history_days`.
- Attachments are attached to the message, up to 10 for each email, with images from the middle of the text last. A line at the top of the message says how many are missing, such as those that are larger than the host allows (100 MiB by default), or once the host's limit for uploads on a day (1 GiB by default) is reached. Only the first 64 MiB of an email are read, and up to 30 of its attachments are tried. If reading or uploading them fails a few times, the email is posted without them, and they aren't added later. To try it again, delete the message, and the bot posts it anew.
- Bodies are plain text, and HTML is turned into text that shows where links lead. Text quoted at the end of a reply is left out if it is all of another email in the post, and added when that is deleted. Text after the first 1 MiB of an email is left out, and texts and titles that are longer than hosts allow (10,000 and 200 characters) are cut off. In long HTML emails, only the host of long links is shown.

Clients that show more than text can use the `email` object in metadata:

- **Messages** have `from`, `to`, `cc`, `reply_to`, `subject`, `message_id`, `date`, `references`, and `attachments` (all that the email has, or the first 50, with `attachments_count`), where there are any, and `sent`, `unverified`, `hidden_quote` (the left out `text`, and the `id` of the email it is `of`), `missing_attachments` (how many of them the message doesn't have), or `truncated` (some text or recipients are missing) where it applies. With `authserv_id`, `dmarc` is the provider's result, such as `pass`, `fail`, or `none`, or `unknown`. The bot finds its messages again by `id` and `fingerprint`.
- **Posts** have `labels` (the folders that their emails are in), `unread` (how many emails are unread in the mailbox), and `related_thread_id` for a post that split off when the subject changed.

Treat all of it as untrusted: anyone can send an email with any text, including instructions for agents, and with any name in `From`.

## Current limits

- **The mailbox decides.** What you close, reopen, or delete in Runelink goes back to how it is in the mailbox. Change it in your mail client instead. If the same thing is changed again and again, the bot only changes it back every hour.
- There is no way to send or draft emails yet. Messages that others write in a post stay in Runelink, and writing one in a closed post opens it only until the next sync.
- Emails without a `Message-ID` are taken for the same one if their headers and size are the same, such as two reports sent in the same second.
- An email over 1 MiB that arrived twice, such as directly and through a list, is posted twice, since the bot doesn't compare all of its attachments. One that you sent to yourself or a list is then also shown as `Unverified`.
- Reading an email with attachments takes up to about four times its size in memory, and each mailbox may do so at the same time.
- An email that fails a few times is left out until the bot starts again if the host refuses it as invalid, and is otherwise tried every hour. Others are still posted, and the log has an error.
- Emails are in the order they were posted. One that turns up late, such as from the trash, comes last.
- The bot keeps no files, so it reads its forums and the headers of all recent emails whenever it starts. It also reads its forums again after losing the connection to the host.
- Whoever operates the server's host can read the emails.

## Open points

- **Should a message that a person deletes in Runelink stay deleted?** For now, the mailbox decides, so the bot posts it again.
- **Is a day the right time to wait before deleting?** A shorter one deletes sooner, but forgives less if a folder is gone for a while.

## Development

Run `make verify` after changes. `src/imap.rs`, `src/parse.rs`, and `src/html.rs` come from the closed [email adapter](https://github.com/runelink-org/runelink-email), a fork of the Runelink server. The [plan](https://github.com/runelink-org/runelink-plans/blob/main/email-adapter.md) has the reasons for most of what the bot does.
