# Runelink email bot

A bot that posts the emails of your mailboxes in forums of a private [Runelink](https://github.com/runelink-org/runelink) server, where you and your agents can read them. It signs in to an existing host as a normal user, and needs no database or port of its own.

> Status: **WIP**. This version only reads, and never changes your mailbox. It works with Gmail and Google Workspace. Signing in to Microsoft accounts works too, but reading their emails was only tested with a stand-in. Not security-audited.

## Set it up

1. The host needs core 0.10.12 or later. Create a Runelink account for the bot, and an API token for it with `rune account token create`.
2. Create a private server, invite the bot's account, and make it an admin. The bot refuses public servers, and stops posting if it becomes public. Everything it posted before can then be read by anyone who joins, and it doesn't delete that. Invite others only after the first import, since each new post is sent to every member.
3. Run `cargo build --release`, and put `target/release/runelink-email-bot` somewhere in your `PATH`.
4. Run `runelink-email-bot login`. It asks for the ID and host of the server, and for the token.
5. Run `runelink-email-bot`. Let something such as systemd start it again if it stops. Stopping it at any time is safe.
6. The bot creates the channels below. In `commands`, send `/add you@example.com`.
7. On the bot's machine, run `runelink-email-bot login you@example.com`. It asks for the password, or has you [sign in with Microsoft](#microsoft-accounts), and saves the login once it works. The bot then creates a forum for the account and posts its emails.

Only run one bot for each server and each mailbox.

Gmail, Google Workspace, iCloud, Yahoo, and Fastmail need an app password, and the bot knows their mail servers. For other domains, it looks up what they say their mail server is, or whether Google receives their email, and shows you what it found before it asks for the password. If it finds nothing, or you say no, it asks for the server.

Scripts and agents use flags, with the token or password on stdin, so that it isn't in the command:

```sh
runelink-email-bot login --server <id>@<host> --token-stdin < token.txt
runelink-email-bot login you@example.com --password-stdin < password.txt
```

Without a terminal, or with `--non-interactive`, `login` never asks. If it had to look up the mail server, it only says what it found. Check that, and run it again with `--imap-server`.

### Microsoft accounts

Outlook.com, Hotmail, Live, MSN, and Microsoft 365 take no passwords from mail apps. Instead, `login` prints an address and a code, and waits while you sign in there in any browser. Addresses at work or school are usually recognized by their domain. If yours isn't, add `--microsoft`. Microsoft then sends you to your organization's own sign-in, where you use the name that you have there.

- **With an AI agent:** it can run `login` in the background, pass you the `URL` and `Code` lines, and go on once the command ends. If it was stopped or the code expired, run it again.
- **Turn on IMAP first.** In Outlook.com, it is under Settings > Mail > Forwarding and IMAP, where you have to save it. At work or school, it is usually on, and only the IT can change it.
- **Work or school often doesn't allow it at first.** Most organizations only let their IT approve apps that read email, and many block signing in with a code. Send the IT the error from Microsoft's page with its code, such as `AADSTS90094`, and the app's client ID. They have to approve its delegated permission `IMAP.AccessAsUser.All`, and allow the device code flow for you.
- **Signing in again** is needed if the bot is off for about 90 days, or often after you change your password. The `status` document then says so.

The bot comes with an app registration at Microsoft called "RuneLink Email Bridge", with the client ID `d1328d0f-6fb6-443a-b538-fc4810a112e2`. To use your own instead:

1. Sign in to the [Microsoft Entra admin center](https://entra.microsoft.com). Microsoft only allows registrations in a directory, which a personal account gets by [signing up for Azure](https://azure.microsoft.com/pricing/purchase-options/azure-account).
2. Under Entra ID > App registrations > New registration, enter a name, and select "Any Entra ID Tenant + Personal Microsoft accounts". It needs no redirect URI.
3. Under Authentication, in the advanced settings, set "Allow public client flows" to Yes, and save.
4. For work or school, go to API permissions > Add a permission > APIs my organization uses > Office 365 Exchange Online > Delegated permissions, and add `IMAP.AccessAsUser.All`. Otherwise an IT that approves the app doesn't approve that. New directories may not list it. You can still sign in then, unless your IT has to approve the app.
5. Set the environment variable `RUNELINK_EMAIL_BOT_MICROSOFT_CLIENT_ID` to the "Application (client) ID" from the Overview page, both for `login` and for the bot itself. Logins only work with the app that they were made with.

## Use it

The bot has these channels in its server, besides a category called `Mailboxes`, where it makes a forum for each account. You can rename and move all of them, but the bot puts forums of accounts back if they leave that category. They have the same order as the accounts in `settings`, and changing one changes the other. If they differ when the bot starts, the settings count.

- **`settings`** is a document with the accounts as JSON, and nothing else. Admins can edit it, or use commands instead. The bot follows changes within seconds, and says in `commands` what changed, or why it can't use them. In that case, it goes on with the last settings that worked, and saves those in a document called `settings backup`, which goes away once the settings work again. Settings that only broke while the bot was off have no backup, so it waits until they are fixed.
- **`status`** is a document that shows how syncing each account goes, such as whether it is logged in yet, when it was last checked, and why it stopped.
- **`commands`** is a text channel where admins can send these:

| Command | What it does |
| --- | --- |
| `/add <address>` | Post the emails of an account. |
| `/remove <address>` | Stop that. What was posted stays until you delete it, and the login until you remove it from the bot's `credentials.toml`. |
| `/set <address> <setting> <value>` | Change a setting of an account. Without a value, it is the default again. |
| `/delete-missing <address> <count>` | Delete posted emails that are gone from the mailbox, if they are so many that the bot doesn't do so without asking. The `status` document has the exact command. |
| `/reload` | Read the settings and logins again, and connect to all accounts anew. |
| `/help [command]` | List the commands, or explain one. |

The bot doesn't follow commands that were sent while it wasn't running or connected. It follows changes to the settings from that time without a message.

Each account has an `address` and these settings, which are all optional:

| Setting | Meaning |
| --- | --- |
| `title` | The name of the account's forum, which is the address by default. Renaming the forum changes this too. |
| `history_days` | How many days of email to post at first, 90 by default. Unread emails in the inbox are posted however old they are. A higher value posts older emails later on, and a lower one deletes nothing. |
| `sent`, `drafts` | The names of these folders, if your provider doesn't say which they are and their names aren't English. Use full names, such as `INBOX.Gesendet`. |
| `excluded` | A list of folders to skip, with those in them, such as `/set you@example.com excluded INBOX.Papierkorb, INBOX.Alt`. |
| `authserv_id` | The name that your provider gives itself at the start of the `Authentication-Results` headers of emails you receive. With it, messages have the provider's result of checking who emails are really from (DMARC). It has to be the exact name in the header with `dmarc=`, and only the first header with it counts. Only set it if your provider removes headers with this name that emails already came with. Gmail's is known. |

`sync_interval_seconds` next to `accounts` is how often to look for changes in all folders, 60 by default, and 5 to 86,400. New emails in the inbox are usually found at once.

```json
{
  "accounts": [
    { "address": "you@gmail.com" },
    {
      "address": "you@example.com",
      "title": "Work",
      "history_days": 365,
      "sent": "Gesendet",
      "excluded": ["Papierkorb"]
    }
  ],
  "sync_interval_seconds": 30
}
```

### What stays on the bot's machine

Only the logins do, in `~/.config/runelink-email-bot/credentials.toml`, or the file that the environment variable `RUNELINK_EMAIL_BOT_CREDENTIALS` names. They are never in Runelink or the logs, and the bot refuses the file if every user of the machine can access it. The `login` commands write it:

- **`bot`** has the bot's `host` and `token`, and the `server` it works in.
- **`mailboxes`** has the mail server, `username`, and `password` of each address, or a `refresh_token` for Microsoft accounts, which the bot replaces about every hour. Mail servers aren't in the settings, since an admin of the server could otherwise have your password sent to another one.

For tests, `insecure = true` in one of them connects to a host or mail server on the same machine without TLS.

To move the bot to another machine, stop it, and copy this file or run the `login` commands there. Use the same account for the bot, and it goes on where it stopped, since everything else is in the server.

## Try it carefully first

1. Use a mailbox that matters little, and a new private server that only you are in, besides the bot.
2. After `/add`, send `/set you@example.com history_days 7`, and only then run `login you@example.com`. Old unread emails in the inbox are still posted, so mark them as read before if there are many.
3. For Gmail, check in its settings for IMAP that folder sizes aren't limited, and in those for labels that All Mail is shown in IMAP.
4. Note the unread count of each folder, and which emails are read or starred. Compare them after the import, and again a day later. Nothing should have changed.
5. Watch the `status` document, and the log for `Can't read` and `ERROR`.

## How emails appear

- Each chain of replies is a post, and each email in it, received or sent, is a message. The message shows its sender's address, mostly with their name, and when it arrived, in place of the bot and the time it was posted. A changed subject starts a new post.
- A post is open while an email of its chain is in the inbox, and closed otherwise.
- Email that you delete, or move to spam or trash, is deleted in Runelink a day later, in case it comes back. Its post closes at once if nothing else of it is in the inbox. Only time in which the bot runs and reaches the mail server counts, and it starts again when the bot does, or when you change the settings of the account. So a bot that is restarted every day, or on a computer that is off every night, never deletes anything. It also deletes nothing while a folder or an email can't be read, however long that lasts. If it is a folder that you can't open, add it to `excluded`. A post goes with its last email, unless someone wrote in it.
- If ten or more emails, and over a quarter of them, are missing at the same time, the bot says so in the `status` document, and deletes nothing until none are missing any more. That includes emails that you delete in the meantime. A loss that stays below these limits isn't noticed, even if more follows after it was deleted. If you meant to delete the emails, send the command that the `status` document shows. If more are missing by the next check, or something can't be read, the bot deletes nothing and waits for a new one. Deleting their posts in Runelink also works.
- Emails from your own address count as sent by you only if they are in the folder of sent emails, since anyone can put your address in `From`. Others are shown as `Unverified`, after a few minutes without one there, or a day if a folder or email can't be read. Emails that failed the provider's check (see `authserv_id`) are shown as `Failed sender check`.
- Drafts, spam, and trash aren't posted, and neither is email from before `history_days`, except what is unread in the inbox, however old it is. Such an old email stays after you read or archive it, but if its message is deleted in Runelink then, it isn't posted anew.
- Attachments are attached to the message, up to 10 for each email, with images from the middle of the text last. A line at the top of the message says how many are missing, such as those that are larger than the host allows (100 MiB by default), or once the host's limit for uploads on a day (1 GiB by default) is reached. Only the first 64 MiB of an email are read, and up to 30 of its attachments are tried. If reading or uploading them fails a few times, the email is posted without them, and they aren't added later. To try it again, delete the message, and the bot posts it anew.
- HTML is turned into Markdown, with headings, lists, quotes, links, code, and bold, italic, and struck text. Tables become lines of text, and images their descriptions. Text in elements with `hidden`, or whose own style has `display: none`, or `max-height: 0` with `overflow: hidden`, is left out. Text that is hidden in other ways, such as by its size or color, is shown. An email's plain text is only used if it has no HTML with text, or if the HTML is too long or only partly read and the plain text is all there.
- Links that Runelink wouldn't open show where they lead after their text. Those without text, such as icons, show as `link`, and are left out if another one with text leads to the same address. If an email is too long with all of its links, those at the top get the room that its text leaves, and the other long ones only show their host.
- Text quoted at the end of a reply is left out if it is all of another email in the post, and added when that is deleted. Text after the first 1 MiB of an email is left out, and texts and titles that are longer than hosts allow (10,000 and 200 characters) are cut off. The end of the message then says that some text is missing.

Clients that show more than text can use the `email` object in metadata:

- **Messages** have `from`, `to`, `cc`, `reply_to`, `subject`, `message_id`, `date`, `references`, and `attachments` (all that the email has, or the first 50, with `attachments_count`), where there are any, and `sent`, `unverified`, `hidden_quote` (the left out `text`, and the `id` of the email it is `of`), `missing_attachments` (how many of them the message doesn't have), or `truncated` (some text or recipients are missing) where it applies. With `authserv_id`, `dmarc` is the provider's result, such as `pass`, `fail`, or `none`, or `unknown`. The bot finds its messages again by `id` and `fingerprint`.
- **The settings document** has the `version` of how the bot keeps everything in its server. It goes up when a later bot changes that, which then migrates what is there, and older ones refuse to run.
- **Forums** have the `address` of their mailbox, and the `title` that the settings last gave them.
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
- The bot keeps no files, so it reads its forums and the headers of all recent emails whenever it starts, and the `Message-ID`s of all others since the oldest email it posted. It also reads its forums again after losing the connection to the host.
- Whoever operates the server's host can read the emails.

## Open points

- **Should a message that a person deletes in Runelink stay deleted?** For now, the mailbox decides, so the bot posts it again.
- **Is a day the right time to wait before deleting?** A shorter one deletes sooner, but forgives less if a folder is gone for a while.

## Development

Run `make verify` after changes. `src/imap.rs`, `src/parse.rs`, and `src/html.rs` come from the closed [email adapter](https://github.com/runelink-org/runelink-email), a fork of the Runelink server. The [plan](https://github.com/runelink-org/runelink-plans/blob/main/email-adapter.md) has the reasons for most of what the bot does.
