//! Syncs a mailbox to its forum for as long as the bot runs.

use std::{
    convert::Infallible,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::FutureExt;
use runelink_types::{
    ClientWsReply, ClientWsRequest, NewServerChannel, ServerChannel,
    ServerChannelId, ServerChannelKind, UserRef, metadata::Metadata,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{Date, OffsetDateTime};

use crate::{
    control::mailboxes_category,
    credentials::{Account, Credentials, Login, Secret},
    host::{Host, HostError, request},
    imap::{Connection, FolderKind, ImapError},
    index::Index,
    microsoft::{AccessToken, Microsoft},
    post::Forum,
    settings::AccountSettings,
    status::{Shared, State},
    sync::Mail,
};

/// How long to at least leave the server alone between syncs.
const PAUSE: Duration = Duration::from_secs(1);
/// How long to wait after a failure, which doubles each time.
const MIN_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// Trying a wrong password often can lock the account.
const REFUSED_RETRY_DELAY: Duration = Duration::from_secs(300);
/// How often to look for a new password while there is none, or a wrong one.
const LOGIN_INTERVAL: Duration = Duration::from_secs(5);
const RESTART_DELAY: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("mail server: {0}")]
    Imap(#[from] ImapError),
    #[error("host: {0}")]
    Host(#[from] HostError),
    /// Someone has to change something first.
    #[error("{0}")]
    Setup(String),
}

type Result<T> = std::result::Result<T, Error>;

/// A mailbox to sync.
#[derive(Clone, Debug, PartialEq)]
pub struct MailboxConfig {
    pub account: AccountSettings,
    /// How often to look for changes in all folders.
    pub sync_interval: Duration,
}

impl MailboxConfig {
    pub fn address(&self) -> &str {
        &self.account.address
    }
}

/// Sync a mailbox, starting again if that panics.
pub async fn keep_syncing(
    account: Account,
    credentials: Credentials,
    config: MailboxConfig,
    shared: Arc<Shared>,
) {
    loop {
        let mut syncer = Syncer {
            account: account.clone(),
            credentials: credentials.clone(),
            config: config.clone(),
            shared: shared.clone(),
            login: Ok(None),
            access_token: None,
            forum_id: None,
            mail: Mail::default(),
            may_idle: true,
            retry_delay: MIN_RETRY_DELAY,
        };
        let Err(_) = AssertUnwindSafe(syncer.run()).catch_unwind().await;
        log::error!("Syncing {} starts again after a panic", config.address());
        shared.set_state(State::Failed {
            error: "something went wrong in the bot. Its log says more".into(),
            retry_at: OffsetDateTime::now_utc() + RESTART_DELAY,
        });
        tokio::time::sleep(RESTART_DELAY).await;
    }
}

/// What a forum's metadata says about its mailbox.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mailbox {
    pub address: String,
    /// The bot that posts in it, since another wouldn't know which emails are
    /// there.
    bot: UserRef,
    /// Emails from before this day stay in the mailbox only. It never gets
    /// later, so that emails don't leave the forum as they get older.
    pub synced_since: Date,
    /// Whether so many emails went missing that nothing is deleted until all are
    /// back or someone confirms it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deletions_held: bool,
}

impl Mailbox {
    /// Read the metadata of a forum, unless it is another mailbox's. If it is
    /// damaged, a new forum would have everything twice.
    fn read(email: &Value, address: &str) -> Result<Option<Self>> {
        if email["address"].as_str().is_some_and(|it| it != address) {
            return Ok(None);
        }
        Self::deserialize(email).map(Some).map_err(|error| {
            Error::Setup(format!(
                "the `email` metadata of a forum is damaged: {error}. Repair it, \
                 or delete the forum"
            ))
        })
    }

    pub fn hold_notice(&self) -> String {
        format!(
            "Nothing is deleted until all missing emails are back. If they are \
             meant to be gone, send the command that the status document has \
             for {}",
            self.address
        )
    }
}

struct Syncer {
    account: Account,
    credentials: Credentials,
    config: MailboxConfig,
    shared: Arc<Shared>,
    /// What was last read from the credentials.
    login: std::result::Result<Option<Login>, String>,
    /// The last one of a Microsoft account, with the login it is from.
    access_token: Option<(Login, AccessToken)>,
    /// Once it was found.
    forum_id: Option<ServerChannelId>,
    mail: Mail,
    may_idle: bool,
    retry_delay: Duration,
}

impl Syncer {
    async fn run(&mut self) -> Infallible {
        loop {
            let Err(error) = self.run_signed_in().await;
            self.wait_after(&error).await;
        }
    }

    async fn wait_after(&mut self, error: &Error) {
        let delay = match error {
            Error::Setup(_)
            | Error::Host(
                HostError::SignIn(_)
                | HostError::Public
                | HostError::NoAdmin { .. },
            )
            | Error::Imap(ImapError::Login(_)) => REFUSED_RETRY_DELAY,
            _ => self.retry_delay,
        };
        log::warn!(
            "Syncing {} stopped and starts again in {} s: {error}",
            self.config.address(),
            delay.as_secs()
        );
        self.shared.set_state(State::Failed {
            error: error.to_string(),
            retry_at: OffsetDateTime::now_utc() + delay,
        });
        // Someone may set another password meanwhile
        let changed = async {
            while self.read_login() == self.login {
                tokio::time::sleep(LOGIN_INTERVAL).await;
            }
        };
        let _ = tokio::time::timeout(delay, changed).await;
        self.shared.set_state(State::Connecting);
        self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY_DELAY);
    }

    fn read_login(&self) -> std::result::Result<Option<Login>, String> {
        self.credentials.mailbox(self.config.address())
    }

    /// The login of the mailbox, once it has one.
    async fn wait_for_login(&mut self) -> Result<Login> {
        loop {
            self.login = self.read_login();
            if let Some(login) = self.login.clone().map_err(Error::Setup)? {
                self.shared.set_state(State::Connecting);
                return Ok(login);
            }
            self.shared.set_state(State::NoLogin);
            tokio::time::sleep(LOGIN_INTERVAL).await;
        }
    }

    /// The password of a login, or an access token, which is kept until shortly
    /// before it expires.
    async fn secret(&mut self, login: &Login) -> Result<Secret> {
        let refresh_token = match (&login.refresh_token, &login.password) {
            (Some(refresh_token), _) => refresh_token,
            (None, Some(password)) => return Ok(password.clone()),
            (None, None) => {
                return Err(Error::Setup(
                    "its login has no password or refresh token".into(),
                ));
            }
        };
        if let Some((from, token)) = &self.access_token
            && from == login
            && token.still_works()
        {
            return Ok(token.secret.clone());
        }
        let microsoft = Microsoft::new().map_err(Error::Setup)?;
        let (login, token) = microsoft
            .refresh(
                &self.credentials,
                self.config.address(),
                login.clone(),
                refresh_token,
            )
            .await?;
        let secret = token.secret.clone();
        // What the bot saved itself isn't a change to act on
        self.login = Ok(Some(login.clone()));
        self.access_token = Some((login, token));
        Ok(secret)
    }

    /// Sync until the connection to the host ends. Whatever the bot missed
    /// until it signs in again is found by reading the forum and the mailbox
    /// again.
    async fn run_signed_in(&mut self) -> Result<Infallible> {
        // Without one, there is nothing to create a forum for
        self.wait_for_login().await?;
        let (host, mut lost) = Host::sign_in(&self.account).await?;
        let (channel, mailbox) = self.find_forum(&host).await?;
        let index = Index::load(&host, &channel).await?;
        log::info!(
            "Signed in as {} for {}, with {} emails in {} posts",
            host.bot,
            self.config.address(),
            index.emails.len(),
            index.chains.len()
        );
        if mailbox.deletions_held {
            log::error!("{}", mailbox.hold_notice());
        }
        self.mail.forget_unposted(&index);
        let mut forum = Forum {
            host,
            channel,
            index,
            mailbox,
            shared: self.shared.clone(),
        };
        forum.sync_since(self.config.account.synced_since()).await?;
        let sync = async {
            loop {
                let Err(error) = self.sync_until_failure(&mut forum).await;
                match error {
                    // The host's connection is still fine
                    Error::Imap(ref cause) => {
                        if matches!(cause, ImapError::NoIdle) {
                            self.may_idle = false;
                        }
                        self.wait_after(&error).await;
                    }
                    error => return Err(error),
                }
            }
        };
        tokio::select! {
            result = sync => result,
            () = lost.wait() => Err(HostError::Lost.into()),
        }
    }

    async fn sync_until_failure(
        &mut self,
        forum: &mut Forum,
    ) -> Result<Infallible> {
        let login = self.wait_for_login().await?;
        let secret = self.secret(&login).await?;
        let since = forum.mailbox.synced_since;
        let config = &self.config;
        let mail = &mut self.mail;
        let authserv_id = config.account.authserv_id();
        // Emails can't be missed while nobody looks
        mail.synced_at = None;
        let opened = Connection::open(&login, &secret, self.may_idle).await;
        if let Err(ImapError::Login(_)) = opened {
            // Asking for a new one shows whether someone ended the login
            self.access_token = None;
        }
        let mut connection = opened?;
        self.shared.set_state(State::Reading);
        let mut is_first = true;
        loop {
            let started = Instant::now();
            let folders = connection.folders(&config.account).await?;
            // Without it, its emails would seem to be deleted
            let inbox = folders
                .iter()
                .find(|folder| folder.kind == FolderKind::Inbox)
                .ok_or(ImapError::NoInbox)?;
            forum.apply_updates(mail)?;
            mail.sync(
                &mut connection,
                &folders,
                since,
                authserv_id,
                &forum.index,
            )
            .await?;
            forum
                .post(mail, &mut connection, &folders, config, true)
                .await?;
            let confirmed = self.shared.status().confirmed.take();
            forum.delete_missing(mail, confirmed).await?;
            forum.restore_quotes(mail).await?;
            forum.apply_updates(mail)?;
            forum.update_posts(mail, &folders).await?;
            forum.show_status(mail);
            self.retry_delay = MIN_RETRY_DELAY;
            if std::mem::take(&mut is_first) {
                log::info!("{} is in sync", config.address());
            }
            // New emails are found in the inbox until all folders are due
            let next =
                (started + config.sync_interval).max(Instant::now() + PAUSE);
            loop {
                let rest = next.saturating_duration_since(Instant::now());
                let changed;
                (connection, changed) = connection.wait(inbox, rest).await?;
                if !changed || Instant::now() >= next {
                    break;
                }
                tokio::time::sleep(PAUSE).await;
                forum.apply_updates(mail)?;
                mail.sync_folder(
                    &mut connection,
                    inbox,
                    since,
                    authserv_id,
                    &forum.index,
                )
                .await?;
                forum
                    .post(mail, &mut connection, &folders, config, false)
                    .await?;
                forum.apply_updates(mail)?;
                forum.update_posts(mail, &folders).await?;
                forum.show_status(mail);
            }
        }
    }

    /// Find the mailbox's forum in its server, or create it.
    async fn find_forum(
        &mut self,
        host: &Host,
    ) -> Result<(ServerChannel, Mailbox)> {
        let server = host.admin_server(&self.account.server).await?;
        let category = mailboxes_category(&server.channels);
        let mut forums = Vec::new();
        for channel in server.channels {
            let metadata = channel.metadata.as_ref();
            if channel.is_forum()
                && let Some(email) = metadata.and_then(|it| it.get("email"))
                && let Some(mailbox) =
                    Mailbox::read(email, self.config.address())?
            {
                forums.push((channel, mailbox));
            }
        }
        forums.sort_by_key(|(channel, _)| channel.created_at);
        if let Some(id) = self.forum_id {
            forums.retain(|(channel, _)| channel.id == id);
            if forums.is_empty() {
                return Err(Error::Setup(
                    "its forum was deleted. Send /reload to post everything in \
                     a new one"
                        .into(),
                ));
            }
        }
        let (channel, mailbox) = match forums.into_iter().next() {
            Some(forum) => forum,
            None => self.create_forum(host, category).await?,
        };
        if mailbox.bot != host.bot {
            return Err(Error::Setup(format!(
                "its forum belongs to {}. Use that account, or delete the \
                 forum",
                mailbox.bot
            )));
        }
        self.forum_id = Some(channel.id);
        Ok((channel, mailbox))
    }

    async fn create_forum(
        &self,
        host: &Host,
        category: Option<ServerChannelId>,
    ) -> Result<(ServerChannel, Mailbox)> {
        let account = &self.config.account;
        let mailbox = Mailbox {
            address: account.address.clone(),
            bot: host.bot.clone(),
            synced_since: account.synced_since(),
            deletions_held: false,
        };
        let email = ("email".to_string(), json!(mailbox));
        let new_channel = NewServerChannel {
            kind: ServerChannelKind::Forum,
            // The settings may have another one, which follows
            title: mailbox.address.clone(),
            description: None,
            metadata: Some(Metadata::from_iter([email])),
            parent_channel_id: category,
        };
        let channel = request!(
            host,
            ClientWsRequest::ChannelsCreate {
                server_ref: self.account.server.clone(),
                new_channel,
            },
            ClientWsReply::ChannelsCreate(channel) => channel
        )?;
        log::info!("Created a forum for {}", self.config.address());
        Ok((channel, mailbox))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forums_say_whose_they_are_and_what_is_held() {
        let email = json!({
            "address": "a@b.c",
            "bot": { "name": "bot", "host": "example.com" },
            "synced_since": [2026, 1],
        });
        let mut mailbox = Mailbox::read(&email, "a@b.c").unwrap().unwrap();
        assert!(!mailbox.deletions_held);
        assert_eq!(json!(mailbox), email);
        assert!(Mailbox::read(&email, "d@b.c").unwrap().is_none());
        mailbox.deletions_held = true;
        let read = Mailbox::read(&json!(mailbox), "a@b.c").unwrap();
        assert_eq!(read, Some(mailbox));
        for (key, value) in [
            ("address", json!(null)),
            ("bot", json!("nobody")),
            ("synced_since", json!("2026")),
            ("deletions_held", json!("yes")),
        ] {
            let mut damaged = email.clone();
            damaged[key] = value;
            assert!(Mailbox::read(&damaged, "a@b.c").is_err(), "{key}");
        }
        assert!(Mailbox::read(&json!("x"), "a@b.c").is_err());
    }
}
