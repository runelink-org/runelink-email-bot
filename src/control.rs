//! Runs the accounts that the settings list, and lets the server's admins see
//! and change how that goes: in a document with the settings, one with the
//! status, and a text channel for commands.

use std::{
    collections::HashMap, convert::Infallible, sync::Arc, time::Duration,
};

use runelink_client::ws::HostErrorKind;
use runelink_types::{
    ClientWsReply, ClientWsRequest, ClientWsUpdate, Message, MessagePageQuery,
    NewMessage, NewServerChannel, ServerChannel, ServerChannelId,
    ServerChannelKind, ServerChannelRef, ServerChannelUpdate, ServerRole,
    ServerVisibility, TextChannelRef, UserRef,
    document::{Document, DocumentUpdate},
    metadata::Metadata,
};
use serde_json::json;
use time::OffsetDateTime;
use tokio::{task::JoinSet, time::MissedTickBehavior};

use crate::{
    credentials::{Account, Credentials},
    help,
    host::{
        Host, HostError, HostResult, MAX_MESSAGE_CHARS, MAX_TITLE_CHARS,
        request,
    },
    mailbox::{Error, MailboxConfig, keep_syncing},
    parse,
    settings::{Settings, clean_address},
    status::{self, Shared},
};

/// How often to update the status document, if it changed.
const STATUS_INTERVAL: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(30);

/// How the bot keeps everything in its server: which channels it has for what,
/// their metadata, and that of posts and messages. Raise it when a server that
/// a bot already used has to be migrated. It is in the metadata of the settings
/// document instead of its text, so that nobody changes it by accident.
const VERSION: u32 = 1;

/// The names of the bot's channels, which their metadata has in case someone
/// gives them another title.
const SETTINGS: &str = "settings";
const BACKUP: &str = "settings backup";
const STATUS: &str = "status";
const COMMANDS: &str = "commands";
/// The category that new forums are made in.
const MAILBOXES: &str = "Mailboxes";

/// An account whose emails are synced, until this is dropped.
struct Running {
    config: MailboxConfig,
    shared: Arc<Shared>,
    task: JoinSet<()>,
}

pub struct Control {
    account: Account,
    credentials: Credentials,
    /// The last settings that weren't wrong, and the document that had them.
    settings: Settings,
    last_body: Option<String>,
    /// Why the document's settings aren't used, if they are wrong.
    problem: Option<String>,
    /// Which version of the document was read last.
    read_version: Option<OffsetDateTime>,
    running: HashMap<String, Running>,
}

/// The bot's own channels, while it is signed in.
struct Channels {
    settings: ServerChannelRef,
    /// The last settings that weren't wrong, which is only there while those in
    /// the document are.
    backup: Option<ServerChannelRef>,
    status: ServerChannelRef,
    command_channel: ServerChannelRef,
    /// The text channel of that.
    commands: TextChannelRef,
    /// When the last message there was sent, so that no command is followed
    /// twice.
    last_command_at: Option<OffsetDateTime>,
}

impl Control {
    pub fn new(account: Account, credentials: Credentials) -> Self {
        Self {
            account,
            credentials,
            settings: Settings::default(),
            last_body: None,
            problem: None,
            read_version: None,
            running: HashMap::new(),
        }
    }

    /// Accounts go on syncing while this signs in again.
    pub async fn run(&mut self) -> Infallible {
        loop {
            let Err(error) = self.run_signed_in().await;
            log::error!(
                "Can't follow the settings, and tries again in {} s: {error}",
                RETRY_DELAY.as_secs()
            );
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }

    async fn run_signed_in(&mut self) -> Result<Infallible, Error> {
        let (mut host, mut lost) = Host::sign_in(&self.account).await?;
        let mut channels = self.find_channels(&host).await?;
        self.follow_document(&host, &mut channels).await?;
        log::info!("Signed in as {}, and follows the settings", host.bot);
        let mut status_due = tokio::time::interval(STATUS_INTERVAL);
        status_due.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                update = host.wait_for_update() => {
                    self.apply(&host, &mut channels, update).await?;
                }
                _ = status_due.tick() => {
                    self.show_status(&host, &channels).await?;
                }
                () = lost.wait() => return Err(HostError::Lost.into()),
            }
        }
    }

    /// Find the bot's channels in the server, or create them.
    async fn find_channels(&mut self, host: &Host) -> Result<Channels, Error> {
        let server = host.admin_server(&self.account.server).await?;
        let find = |name: &str| {
            let found = server.channels.iter();
            found
                .filter(|it| {
                    email_value(it, "channel") == Some(name)
                        && match name {
                            COMMANDS => it.is_text(),
                            _ => it.is_document(),
                        }
                })
                .min_by_key(|channel| channel.created_at)
        };
        let settings = match find(SETTINGS) {
            Some(channel) => {
                self.check_version(channel).await?;
                channel.to_ref()
            }
            None => {
                let about = "The accounts that the email bot posts emails of. \
                             Everyone here can read this, so never put a \
                             password in it";
                self.create_document(host, SETTINGS, Some(about)).await?
            }
        };
        let status = match find(STATUS) {
            Some(channel) => channel.to_ref(),
            None => self.create_document(host, STATUS, None).await?,
        };
        let is_new = find(COMMANDS).is_none();
        let command_channel = match find(COMMANDS) {
            Some(channel) => channel.clone(),
            None => {
                let kind = ServerChannelKind::Text;
                self.create_channel(host, COMMANDS, kind, None).await?
            }
        };
        // Accounts would each make their own if they all started without one
        if mailboxes_category(&server.channels).is_none() {
            let kind = ServerChannelKind::Category;
            self.create_channel(host, MAILBOXES, kind, None).await?;
        }
        let commands = command_channel
            .text_channel_ref()
            .ok_or(HostError::Unexpected)?;
        if is_new {
            send(host, &commands, None, help::list()).await?;
        }
        let page = request!(
            host,
            ClientWsRequest::MessagesGetByTextChannel {
                text_channel_ref: commands.clone(),
                page: MessagePageQuery {
                    cursor: None,
                    limit: Some(1),
                },
                allow_deferred_asset_urls: true,
            },
            ClientWsReply::MessagesGetByTextChannel(page) => page.content
        )?;
        Ok(Channels {
            settings,
            backup: find(BACKUP).map(ServerChannel::to_ref),
            status,
            command_channel: command_channel.to_ref(),
            commands,
            last_command_at: page.messages.last().map(|it| it.created_at),
        })
    }

    /// Stop everything if another version of the bot uses the server.
    async fn check_version(
        &mut self,
        settings: &ServerChannel,
    ) -> Result<(), Error> {
        let metadata = settings.metadata.as_ref();
        let version = metadata.and_then(|it| it.get("email")?.get("version"));
        if version == Some(&json!(VERSION)) {
            return Ok(());
        }
        self.stop_accounts().await;
        // So that they start again once this is fixed
        self.read_version = None;
        Err(Error::Setup(format!(
            "the metadata of the settings document doesn't have version \
             {VERSION}. If a newer bot used this server, update this one"
        )))
    }

    async fn stop_accounts(&mut self) {
        for (_, mut running) in self.running.drain() {
            running.task.shutdown().await;
        }
    }

    async fn create_document(
        &self,
        host: &Host,
        name: &str,
        description: Option<&str>,
    ) -> HostResult<ServerChannelRef> {
        let kind = ServerChannelKind::Document;
        let channel =
            self.create_channel(host, name, kind, description).await?;
        Ok(channel.to_ref())
    }

    async fn create_channel(
        &self,
        host: &Host,
        name: &str,
        kind: ServerChannelKind,
        description: Option<&str>,
    ) -> HostResult<ServerChannel> {
        let mut email = json!({ "channel": name });
        if name == SETTINGS {
            email["version"] = json!(VERSION);
        }
        request!(
            host,
            ClientWsRequest::ChannelsCreate {
                server_ref: self.account.server.clone(),
                new_channel: NewServerChannel {
                    kind,
                    title: name.into(),
                    description: description.map(Into::into),
                    metadata: Some(Metadata::from_iter([("email".into(), email)])),
                    parent_channel_id: None,
                },
            },
            ClientWsReply::ChannelsCreate(channel) => channel
        )
    }

    async fn apply(
        &mut self,
        host: &Host,
        channels: &mut Channels,
        update: ClientWsUpdate,
    ) -> Result<(), Error> {
        let is_gone = |id: ServerChannelId| {
            [
                &channels.settings,
                &channels.status,
                &channels.command_channel,
            ]
            .iter()
            .any(|channel| channel.id == id)
        };
        match update {
            ClientWsUpdate::ServerUpserted(server)
                if server.id == self.account.server.id
                    && server.visibility != ServerVisibility::Private =>
            {
                Err(HostError::Public.into())
            }
            ClientWsUpdate::ChannelUpserted(channel)
                if channel.to_ref() == channels.settings =>
            {
                self.check_version(&channel).await?;
                self.follow_document(host, channels).await
            }
            ClientWsUpdate::ChannelUpserted(channel)
                if channel.server_id == self.account.server.id
                    && email_value(&channel, "address").is_some() =>
            {
                self.sync_titles(host, channels).await
            }
            ClientWsUpdate::ChannelDeleted { channel_id, .. }
                if is_gone(channel_id) =>
            {
                Err(Error::Setup("one of its channels was deleted".into()))
            }
            ClientWsUpdate::ChannelDeleted { channel_id, .. }
                if channels
                    .backup
                    .as_ref()
                    .is_some_and(|backup| backup.id == channel_id) =>
            {
                channels.backup = None;
                Ok(())
            }
            ClientWsUpdate::MessageUpserted(message)
                if message.text_channel_id == channels.commands.id
                    && channels.last_command_at < Some(message.created_at) =>
            {
                channels.last_command_at = Some(message.created_at);
                match self.answer(host, channels, &message).await {
                    // Others can still be followed
                    Err(Error::Host(error)) if error.refusal().is_some() => {
                        log::error!("Can't follow a command: {error}");
                        Ok(())
                    }
                    answered => answered,
                }
            }
            _ => Ok(()),
        }
    }

    /// Follow the settings after someone changed them, and say how that went.
    async fn follow_document(
        &mut self,
        host: &Host,
        channels: &mut Channels,
    ) -> Result<(), Error> {
        if let Some(result) = self.read_settings(host, channels).await? {
            let text = result.unwrap_or_else(|problem| problem);
            send(host, &channels.commands, None, text).await?;
        }
        self.sync_titles(host, channels).await
    }

    /// Put the names that people gave forums in the settings, and name the
    /// others as the settings say. Their metadata has the last name from there,
    /// which tells both apart.
    async fn sync_titles(
        &mut self,
        host: &Host,
        channels: &mut Channels,
    ) -> Result<(), Error> {
        if self.problem.is_some() {
            return Ok(());
        }
        let server = host.admin_server(&self.account.server).await?;
        for account in self.settings.accounts.clone() {
            let address = &*account.address;
            let forum = server
                .channels
                .iter()
                .filter(|it| {
                    it.is_forum() && email_value(it, "address") == Some(address)
                })
                // The same that its emails are posted in
                .min_by_key(|it| it.created_at);
            let Some(forum) = forum else {
                continue;
            };
            let last = email_value(forum, "title").unwrap_or(address);
            let mut title = account.title().to_string();
            if forum.title != last {
                let name = parse::clean_line(&forum.title, MAX_TITLE_CHARS);
                title = if name.is_empty() {
                    address.into()
                } else {
                    name
                };
            }
            if title != account.title() {
                let value = if title == address { "" } else { &title };
                let set = |it: &mut Settings| it.set(address, "title", value);
                match self.change(host, channels, set).await? {
                    Ok(changes) => {
                        send(host, &channels.commands, None, changes).await?;
                    }
                    // This is tried again once the document changes
                    Err(problem) => {
                        log::warn!("Can't save the name of a forum: {problem}");
                        continue;
                    }
                }
            }
            if forum.title != title || last != title {
                rename_forum(host, forum, title).await?;
            }
        }
        Ok(())
    }

    /// Follow the settings in their document, and return what changed or why
    /// they can't be used, unless nothing is new. If they are wrong, the last
    /// ones stay, and a backup of them is there until this is fixed.
    async fn read_settings(
        &mut self,
        host: &Host,
        channels: &mut Channels,
    ) -> Result<Option<Result<String, String>>, Error> {
        let document = get_document(host, &channels.settings).await?;
        if self.last_body.is_none() {
            self.load_backup(host, channels).await?;
        }
        if document.body.trim().is_empty() {
            let last = self.last_body.clone();
            let body = last.unwrap_or_else(|| self.settings.document());
            // An update says when this is done
            update_document(host, &channels.settings, &document, body).await?;
            return Ok(None);
        }
        let version = Some(document.updated_at);
        if self.read_version == version {
            return Ok(None);
        }
        let result = match Settings::read(&document.body) {
            Ok(settings) => {
                if let Some(backup) = &channels.backup {
                    delete_channel(host, backup).await?;
                    channels.backup = None;
                }
                let before = std::mem::replace(&mut self.settings, settings);
                self.last_body = Some(document.body);
                let was_wrong = self.problem.take().is_some();
                let changes = self.describe_changes(&before, was_wrong);
                let is_first = self.read_version.is_none();
                changes.filter(|_| !is_first).map(Ok)
            }
            Err(problem) => {
                log::error!("The settings can't be used: {problem}");
                self.save_backup(host, channels).await?;
                let meanwhile = if self.last_body.is_some() {
                    "The last ones stay in use, and the document \"settings \
                     backup\" has them until this is fixed"
                } else {
                    "Nothing is synced until this is fixed"
                };
                let problem = format!("{problem}. {meanwhile}");
                self.problem = Some(problem.clone());
                Some(Err(format!("The settings can't be used: {problem}")))
            }
        };
        self.run_accounts().await;
        self.read_version = version;
        Ok(result)
    }

    /// Use the settings that an earlier run saved, if there are any.
    async fn load_backup(
        &mut self,
        host: &Host,
        channels: &Channels,
    ) -> HostResult<()> {
        if let Some(backup) = &channels.backup {
            let body = get_document(host, backup).await?.body;
            if let Ok(settings) = Settings::read(&body) {
                self.settings = settings;
                self.last_body = Some(body);
            }
        }
        Ok(())
    }

    async fn save_backup(
        &self,
        host: &Host,
        channels: &mut Channels,
    ) -> HostResult<()> {
        let Some(body) = &self.last_body else {
            return Ok(());
        };
        let backup = match &channels.backup {
            Some(backup) => backup.clone(),
            None => {
                let about = "The last settings that worked. To go back to them, \
                             copy all of this to the settings. This goes away \
                             once those work again";
                self.create_document(host, BACKUP, Some(about)).await?
            }
        };
        channels.backup = Some(backup.clone());
        // It may be empty if the connection was lost after creating it
        let saved = get_document(host, &backup).await?;
        if saved.body != *body {
            update_document(host, &backup, &saved, body.clone()).await?;
        }
        Ok(())
    }

    fn describe_changes(
        &self,
        before: &Settings,
        was_wrong: bool,
    ) -> Option<String> {
        let mut changes = self.settings.changes_since(before);
        for address in self.settings.added_since(before) {
            if let Ok(None) = self.credentials.mailbox(address) {
                changes.push(format!(
                    "`{address}` has no password yet. Run `{}` on the bot's \
                     machine",
                    status::login_command(address)
                ));
            }
        }
        let start = match (was_wrong, changes.is_empty()) {
            (true, true) => "The settings work again",
            (true, false) => "The settings work again, with these changes:",
            (false, true) => return None,
            (false, false) => "The settings changed:",
        };
        let changes = changes.iter().map(|change| format!("\n- {change}"));
        let gap = if changes.len() > 0 { "\n" } else { "" };
        Some(format!("{start}{gap}{}", changes.collect::<String>()))
    }

    /// Start, stop, and restart accounts, so that those in the settings run.
    async fn run_accounts(&mut self) {
        let interval =
            Duration::from_secs(self.settings.sync_interval_seconds());
        let mut before = std::mem::take(&mut self.running);
        for account in &self.settings.accounts {
            let config = MailboxConfig {
                account: account.without_title(),
                sync_interval: interval,
            };
            let running = match before.remove(&account.address) {
                Some(running) if running.config == config => running,
                changed => {
                    if let Some(mut changed) = changed {
                        changed.task.shutdown().await;
                    }
                    let shared = Arc::<Shared>::default();
                    let mut task = JoinSet::new();
                    task.spawn(keep_syncing(
                        self.account.clone(),
                        self.credentials.clone(),
                        config.clone(),
                        shared.clone(),
                    ));
                    Running {
                        config,
                        shared,
                        task,
                    }
                }
            };
            self.running.insert(account.address.clone(), running);
        }
        for (address, mut removed) in before {
            removed.task.shutdown().await;
            log::info!("Stopped syncing {address}");
        }
    }

    async fn show_status(
        &self,
        host: &Host,
        channels: &Channels,
    ) -> Result<(), Error> {
        let accounts = self.settings.accounts.iter().filter_map(|account| {
            let running = self.running.get(&account.address)?;
            let status = running.shared.status().clone();
            Some((&*account.address, account.title(), status))
        });
        let now = OffsetDateTime::now_utc();
        let body = status::document(now, self.problem.as_deref(), accounts);
        let document = get_document(host, &channels.status).await?;
        if document.body != body {
            update_document(host, &channels.status, &document, body).await?;
        }
        Ok(())
    }

    /// Follow a command, if a message is one.
    async fn answer(
        &mut self,
        host: &Host,
        channels: &mut Channels,
        message: &Message,
    ) -> Result<(), Error> {
        let (Some(body), Some(author)) =
            (message.content.body(), &message.author)
        else {
            return Ok(());
        };
        let author = author.as_ref();
        if !body.starts_with('/') || author == host.bot {
            return Ok(());
        }
        let answer = if self.is_admin(host, author).await? {
            match self.follow(host, channels, body).await? {
                Ok(answer) => answer,
                Err(problem) => format!("That didn't work: {problem}"),
            }
        } else {
            "Only admins of this server can use commands".into()
        };
        send(host, &channels.commands, Some(message), answer).await?;
        Ok(())
    }

    async fn is_admin(
        &self,
        host: &Host,
        user_ref: UserRef,
    ) -> HostResult<bool> {
        match host.role(&self.account.server, user_ref).await {
            Ok(role) => Ok(role == ServerRole::Admin),
            // Such as if they left already
            Err(error) if error.refusal().is_some() => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Do what a command says, and return what to answer, or what is wrong with
    /// it.
    async fn follow(
        &mut self,
        host: &Host,
        channels: &mut Channels,
        command: &str,
    ) -> Result<Result<String, String>, Error> {
        let (name, rest) = split_word(command);
        let (address, more) = split_word(rest);
        let (setting, value) = split_word(more);
        let no_command = || "there is no such command. Try `/help`".to_string();
        match name {
            "/help" if rest.is_empty() => Ok(Ok(help::list())),
            "/help" => Ok(help::explain(address).ok_or_else(no_command)),
            "/reload" => {
                let changes = self.read_settings(host, channels).await?;
                self.stop_accounts().await;
                self.run_accounts().await;
                let done = "Reloaded. The `status` document shows how it goes";
                Ok(match (&self.problem, changes) {
                    (Some(problem), _) => Err(problem.clone()),
                    (None, Some(Ok(changes))) => {
                        Ok(format!("{done}.\n\n{changes}"))
                    }
                    (None, _) => Ok(done.into()),
                })
            }
            "/add" => self.change(host, channels, |it| it.add(rest)).await,
            "/remove" => {
                self.change(host, channels, |it| it.remove(rest)).await
            }
            "/set" => {
                let set = |it: &mut Settings| it.set(address, setting, value);
                self.change(host, channels, set).await
            }
            "/delete-missing" => Ok(self.delete_missing(address, more)),
            _ => Ok(Err(no_command())),
        }
    }

    /// Change the settings in their document, and follow them.
    async fn change(
        &mut self,
        host: &Host,
        channels: &mut Channels,
        change: impl FnOnce(&mut Settings) -> Result<(), String>,
    ) -> Result<Result<String, String>, Error> {
        let document = get_document(host, &channels.settings).await?;
        let changed =
            Settings::read(&document.body).and_then(|mut settings| {
                change(&mut settings)?;
                let body = settings.document();
                // Such as a name that isn't one
                Settings::read(&body).map(|_| body)
            });
        let body = match changed {
            Ok(body) => body,
            Err(problem) => return Ok(Err(problem)),
        };
        if !update_document(host, &channels.settings, &document, body).await? {
            let problem = "someone else changed the settings. Try again";
            return Ok(Err(problem.into()));
        }
        let changes = self.read_settings(host, channels).await?;
        Ok(changes.unwrap_or_else(|| Ok("Done".into())))
    }

    fn delete_missing(
        &self,
        address: &str,
        count: &str,
    ) -> Result<String, String> {
        let address = clean_address(address)?;
        let running = self
            .running
            .get(&address)
            .ok_or_else(|| format!("{address} isn't in the settings"))?;
        let mut status = running.shared.status();
        let held = status.held.ok_or("nothing waits to be deleted")?;
        if status.has_unreadable {
            return Err("something in the mailbox can't be read, so the bot \
                        can't tell what is missing"
                .into());
        }
        // It may be more than they know of
        if count.parse() != Ok(held) {
            return Err(format!(
                "{held} emails are missing. To delete them here too, send \
                 `/delete-missing {address} {held}`"
            ));
        }
        status.confirmed = Some(held);
        Ok(format!(
            "The {held} missing emails are deleted at the next check, unless \
             more are missing by then"
        ))
    }
}

/// A text that the bot put in a channel's metadata.
/// The category for forums, unless it was deleted since the bot started.
pub fn mailboxes_category(
    channels: &[ServerChannel],
) -> Option<ServerChannelId> {
    channels
        .iter()
        .filter(|it| {
            it.is_category() && email_value(it, "channel") == Some(MAILBOXES)
        })
        .min_by_key(|channel| channel.created_at)
        .map(|channel| channel.id)
}

fn email_value<'a>(channel: &'a ServerChannel, key: &str) -> Option<&'a str> {
    channel.metadata.as_ref()?.get("email")?.get(key)?.as_str()
}

/// Name a forum as the settings say, and remember that in its metadata.
async fn rename_forum(
    host: &Host,
    forum: &ServerChannel,
    title: String,
) -> HostResult<()> {
    let mut metadata = forum.metadata.clone().unwrap_or_default();
    if let Some(email) = metadata.get_mut("email") {
        email["title"] = json!(title);
    }
    let renamed = request!(
        host,
        ClientWsRequest::ChannelsUpdate {
            channel_ref: forum.to_ref(),
            channel_update: ServerChannelUpdate {
                expected_updated_at: forum.updated_at,
                title: Some(title),
                description: None,
                metadata: Some(Some(metadata)),
            },
        },
        ClientWsReply::ChannelsUpdate(_) => ()
    );
    match renamed {
        // If it changed meanwhile, an update about it follows
        Err(error) if error.refusal().is_some() => {
            log::warn!("Can't rename a forum: {error}");
            Ok(())
        }
        renamed => renamed,
    }
}

/// The first word of a text, and the rest.
fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim();
    let (word, rest) =
        text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (word, rest.trim())
}

async fn send(
    host: &Host,
    text_channel_ref: &TextChannelRef,
    reply_to: Option<&Message>,
    body: String,
) -> HostResult<()> {
    request!(
        host,
        ClientWsRequest::MessagesCreate {
            text_channel_ref: text_channel_ref.clone(),
            new_message: NewMessage {
                author: host.bot.clone(),
                body: body.chars().take(MAX_MESSAGE_CHARS).collect(),
                reply_to: reply_to.map(|message| message.id),
                metadata: None,
                attachments: Vec::new(),
                idempotency_key: None,
                profile_id: None,
                displayed_created_at: None,
            },
            mark_read: false,
        },
        ClientWsReply::MessagesCreate(_) => ()
    )
}

async fn get_document(
    host: &Host,
    channel_ref: &ServerChannelRef,
) -> HostResult<Document> {
    request!(
        host,
        ClientWsRequest::ChannelsGetDocument {
            channel_ref: channel_ref.clone(),
        },
        ClientWsReply::ChannelsGetDocument(document) => document
    )
}

/// Replace a document's text, unless it changed since it was read.
async fn update_document(
    host: &Host,
    channel_ref: &ServerChannelRef,
    before: &Document,
    body: String,
) -> HostResult<bool> {
    let updated = request!(
        host,
        ClientWsRequest::ChannelsUpdateDocument {
            channel_ref: channel_ref.clone(),
            document_update: DocumentUpdate {
                expected_updated_at: before.updated_at,
                body,
            },
        },
        ClientWsReply::ChannelsUpdateDocument(_) => ()
    );
    match updated {
        Err(error) if error.refusal() == Some(&HostErrorKind::Conflict) => {
            Ok(false)
        }
        updated => updated.map(|()| true),
    }
}

async fn delete_channel(
    host: &Host,
    channel_ref: &ServerChannelRef,
) -> HostResult<()> {
    let deleted = request!(
        host,
        ClientWsRequest::ChannelsDelete {
            channel_ref: channel_ref.clone(),
        },
        ClientWsReply::ChannelsDelete => ()
    );
    match deleted {
        // Someone else was faster
        Err(error) if error.refusal() == Some(&HostErrorKind::NotFound) => {
            Ok(())
        }
        deleted => deleted,
    }
}
