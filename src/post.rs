//! Posts emails, and keeps the posts as the mailbox has them.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use runelink_client::ws::HostErrorKind;
use runelink_types::{
    ClientWsReply, ClientWsRequest, ClientWsUpdate, Message,
    MessageIdempotencyKey, MessageRef, MessageUpdate, NewMessage,
    NewServerThread, ServerChannel, ServerChannelRef, ServerChannelUpdate,
    ServerThread, ServerThreadId, ServerThreadRef, ServerThreadUpdate,
    ServerVisibility,
    asset::{AssetId, MAX_ATTACHMENTS},
    channel::TextChannelOwner,
    metadata::{Metadata, validate_metadata},
    profile::{NewProfile, ProfileId},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Date, OffsetDateTime};

use crate::{
    host::{Host, HostError, HostResult, MAX_TITLE_CHARS, request},
    imap::{Connection, Folder, FolderKind, ImapError, RawEmail},
    index::{EmailId, HiddenQuote, Identity, Index, read_messages},
    mailbox::{Error, Mailbox, MailboxConfig},
    parse::{self, Email},
    sender::{self, Origin},
    status::{Shared, State},
    sync::{Mail, Pending, Repeats},
};

/// How long an email has to be in no folder to be deleted here too. Until then,
/// it may come back, such as with a folder that is only gone for a while.
const MISSING_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// How long to wait for the copy among the sent emails of one that the mailbox
/// got from its own address.
const SENT_DELAY: time::Duration = time::Duration::minutes(3);

/// How long to go on posting before looking again whether only members can read
/// it.
const PRIVATE_FOR: Duration = Duration::from_secs(5);

/// If at least this many emails, and more than one in `SUSPICIOUS_SHARE`, are
/// missing, something else is more likely than that all of them were deleted.
const SUSPICIOUS_LOSS: usize = 10;
const SUSPICIOUS_SHARE: usize = 4;

/// How often an email can be posted again after its message was deleted.
const MAX_GENERATIONS: u32 = 100;

/// What a post shows of the mailbox.
#[derive(Default, PartialEq)]
pub struct PostState {
    is_closed: bool,
    /// The folders that its emails are in.
    labels: Vec<String>,
    unread: usize,
}

/// What a message gets of an email's attachments.
#[derive(Default)]
struct Uploads {
    asset_ids: Vec<AssetId>,
    /// The email after reading all of it, if that worked.
    email: Option<Email>,
}

/// The bot's side of a mailbox, while it is signed in.
pub struct Forum {
    pub host: Host,
    pub channel: ServerChannel,
    pub index: Index,
    pub mailbox: Mailbox,
    pub shared: Arc<Shared>,
}

impl Forum {
    /// Sync emails since a day too, unless earlier ones already are.
    pub async fn sync_since(&mut self, since: Date) -> HostResult<()> {
        if since >= self.mailbox.synced_since {
            return Ok(());
        }
        self.mailbox.synced_since = since;
        self.save_mailbox().await
    }

    /// Show that the mailbox was just checked.
    pub fn show_status(&self, mail: &Mail) {
        let mut status = self.shared.status();
        status.state = State::InSync;
        status.checked_at = Some(OffsetDateTime::now_utc());
        status.emails = self.index.emails.len();
        status.posts = self.index.chains.len();
        status.waiting = mail.pending.len();
        status.has_unreadable = mail.has_unreadable();
        status.held = self.mailbox.deletions_held.then_some(mail.missing.len());
    }

    /// Follow what others did in the forum since the last time. The mailbox
    /// decides which emails there are, so those that lost their message are
    /// posted again.
    pub fn apply_updates(&mut self, mail: &mut Mail) -> HostResult<()> {
        let mut lost_emails = false;
        while let Some(update) = self.host.next_update() {
            if let ClientWsUpdate::ServerUpserted(server) = &update
                && server.id == self.channel.server_id
                && server.visibility != ServerVisibility::Private
            {
                return Err(HostError::Public);
            }
            lost_emails |= self.index.apply(update);
        }
        if lost_emails {
            mail.forget_unposted(&self.index);
        }
        Ok(())
    }

    /// Post new emails, oldest first. `is_complete` says whether all folders
    /// were synced, and not only the inbox.
    pub async fn post(
        &mut self,
        mail: &mut Mail,
        connection: &mut Connection,
        folders: &[Folder],
        config: &MailboxConfig,
        is_complete: bool,
    ) -> Result<(), Error> {
        let locations = mail.locations();
        let mut emails = mail
            .pending
            .iter()
            .filter(|(id, pending)| {
                !pending.is_refused
                    && pending.tries.is_due()
                    && mail.posted.get(*id).is_none_or(Repeats::is_due)
            })
            .filter_map(|(id, pending)| {
                let location = locations.get(&**id)?;
                let is_sent = folders.iter().any(|folder| {
                    folder.kind == FolderKind::Sent
                        && location.folders.contains(&*folder.name)
                });
                let origin = if is_sent {
                    Origin::Sent
                } else if pending.email.from.address == config.address() {
                    Origin::Unverified
                } else {
                    Origin::Received
                };
                // Its copy among the sent emails may be saved after others
                // arrive
                let age = OffsetDateTime::now_utc() - pending.received_at;
                let must_wait = origin == Origin::Unverified
                    && (!is_complete
                        || age < SENT_DELAY
                        || mail.may_miss_emails());
                (!must_wait).then(|| (pending.received_at, id.clone(), origin))
            })
            .collect::<Vec<_>>();
        emails.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let mut count = 0;
        let mut checked_at = None::<Instant>;
        let all = emails.len();
        for (done, (_, id, origin)) in emails.into_iter().enumerate() {
            self.shared.set_state(State::Posting { left: all - done });
            let Some(pending) = mail.pending.get(&id) else {
                continue;
            };
            let email = &pending.email;
            let has_attachments =
                email.attachment_count > 0 || email.is_cut_off;
            if has_attachments && !mail.is_there(pending) {
                mail.forget_places(&id);
                continue;
            }
            let Some(pending) = mail.pending.get_mut(&id) else {
                continue;
            };
            pending.tries.add();
            let is_last_try = !pending.tries.is_due();
            if is_last_try && has_attachments {
                log::warn!(
                    "Posting the email of {} that arrived at {} failed several \
                     times, so it is tried without its attachments. If it fails \
                     again, it has to wait",
                    config.address(),
                    pending.received_at
                );
            }
            let uploads = if has_attachments && !is_last_try {
                self.upload_attachments(connection, pending, config).await
            } else {
                Ok(Some(Uploads::default()))
            };
            let result = match uploads {
                Ok(Some(uploads)) => {
                    // Reading and uploading attachments may have taken a while
                    if has_attachments
                        || checked_at
                            .is_none_or(|it| it.elapsed() > PRIVATE_FOR)
                    {
                        self.host
                            .check_private(&self.channel.server_ref())
                            .await?;
                        checked_at = Some(Instant::now());
                    }
                    self.post_email(&id, pending, uploads, origin)
                        .await
                        .map_err(Error::from)
                }
                Ok(None) => {
                    mail.forget_places(&id);
                    continue;
                }
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => {
                    count += 1;
                    mail.pending.remove(&id);
                    mail.posted.entry(id).or_default().add();
                }
                Err(Error::Imap(error)) if error.is_refusal() => {
                    log::warn!(
                        "Can't read the attachments of an email of {}: {error}",
                        config.address()
                    );
                }
                // One that can't be posted doesn't hold up the others
                Err(Error::Host(error)) if error.is_isolated() => {
                    // It may be about a file, or a profile that was deleted
                    // meanwhile, and not the email
                    pending.is_refused = is_last_try
                        && error.refusal() == Some(&HostErrorKind::BadRequest);
                    let next = if pending.is_refused {
                        "It is left out until the bot starts again"
                    } else {
                        "It is tried again later"
                    };
                    log::error!(
                        "Failed to post the email of {} that arrived at {}: \
                         {error}. {next}",
                        config.address(),
                        pending.received_at
                    );
                }
                Err(error) => return Err(error),
            }
        }
        if count > 0 {
            log::info!("Posted new emails of {}: {count}", config.address());
        }
        Ok(())
    }

    /// Read an email's attachments and upload them, unless it isn't there any
    /// more. Those that the host doesn't take are left out.
    async fn upload_attachments(
        &self,
        connection: &mut Connection,
        pending: &Pending,
        config: &MailboxConfig,
    ) -> Result<Option<Uploads>, Error> {
        let mut uploads = Uploads::default();
        let Some(text_channel_ref) = self.channel.text_channel_ref() else {
            return Ok(Some(uploads));
        };
        let raw = match &pending.place {
            Some(place) => connection.whole_email(place).await?,
            None => None,
        };
        let Some(raw) = raw else {
            return Ok(None);
        };
        let authserv_id = config.account.authserv_id().map(String::from);
        // This takes a while for large ones, and a panic only fails this one
        let read = tokio::task::spawn_blocking(move || {
            let RawEmail {
                raw: text,
                is_cut_off,
                ..
            } = &raw;
            let email = parse::parse(text, *is_cut_off, authserv_id.as_deref());
            let files = parse::attachments(text, *is_cut_off);
            (raw.start_hash(), email, files)
        });
        let (start_hash, email, files) = read
            .await
            .map_err(|_| ImapError::unreadable("reading it failed"))?;
        if start_hash != pending.start_hash {
            return Err(ImapError::unreadable("it is another one now").into());
        }
        for file in files {
            if uploads.asset_ids.len() == MAX_ATTACHMENTS {
                break;
            }
            match self.host.upload(&text_channel_ref, file).await {
                Ok(asset_id) => uploads.asset_ids.push(asset_id),
                Err(error) if error.is_file_refusal() => {
                    log::warn!(
                        "Left out an attachment of {}: {error}",
                        self.mailbox.address
                    );
                }
                Err(error) => return Err(error.into()),
            }
        }
        uploads.email = Some(email);
        Ok(Some(uploads))
    }

    /// The profile that shows who an email is from. Emails of one sender share
    /// it.
    async fn sender_profile(
        &self,
        email: &Email,
        origin: Origin,
    ) -> HostResult<ProfileId> {
        let name = sender::name(email, origin);
        match self.profile(&name).await {
            Err(error)
                if error.refusal() == Some(&HostErrorKind::BadRequest) =>
            {
                self.profile(&sender::plain_name(&name)).await
            }
            found => found,
        }
    }

    /// Find or create a profile with a name.
    async fn profile(&self, name: &str) -> HostResult<ProfileId> {
        if let Some(id) = self.index.find_profile(name) {
            return Ok(id);
        }
        let created = request!(
            self.host,
            ClientWsRequest::ProfilesCreate {
                host: self.channel.host.clone(),
                owner: TextChannelOwner::Server(self.channel.server_id),
                new_profile: NewProfile {
                    display_name: name.into(),
                    bio: None,
                },
            },
            ClientWsReply::ProfilesCreate(created) => created
        )?;
        Ok(created.profile.id)
    }

    /// Post an email as a message of its chain's post, or as a new post.
    async fn post_email(
        &mut self,
        id: &EmailId,
        pending: &Pending,
        uploads: Uploads,
        origin: Origin,
    ) -> HostResult<()> {
        let email = uploads.email.as_ref().unwrap_or(&pending.email);
        let base_subject =
            parse::base_subject(email.subject.as_deref().unwrap_or_default());
        let profile_id = self.sender_profile(email, origin).await?;
        let chains = self.index.find_chains(&email.header_ids());
        let mut identity = Identity {
            id: id.clone(),
            fingerprint: pending.fingerprint.clone(),
            hidden_quote: None,
            references: email.references.clone(),
        };
        let chain = chains.iter().find(|chain| chain.is_about(&base_subject));
        let Some(chain) = chain else {
            let related = chains.first().map(|chain| chain.thread.id);
            let message = self.new_message(
                pending,
                &uploads,
                &identity,
                origin,
                profile_id,
                &email.body,
            );
            return self.create_post(id, pending, message, related).await;
        };

        let thread = &chain.thread;
        let text_channel_ref = thread.text_channel_ref();
        let thread_id = thread.id;
        let (ids, texts) = self.index.quotable_texts(thread_id);
        let body = &*email.body;
        let mut message = self.new_message(
            pending, &uploads, &identity, origin, profile_id, body,
        );
        if let Some((start, other)) = parse::known_quote(body, &texts)
            && let Some(of) = ids.get(other)
        {
            let (body, quote) = body.split_at(start);
            identity.hidden_quote = Some(HiddenQuote {
                of: (*of).clone(),
                text: quote.into(),
            });
            let short = self.new_message(
                pending, &uploads, &identity, origin, profile_id, body,
            );
            // It may be too much for the metadata
            if short
                .metadata
                .as_ref()
                .is_some_and(|metadata| validate_metadata(metadata).is_ok())
            {
                message = short;
            }
        }
        message.reply_to = email
            .references
            .first()
            .and_then(|parent| self.index.find_parent(thread_id, parent));
        for generation in 0..MAX_GENERATIONS {
            message.idempotency_key =
                Some(idempotency_key(&self.channel.to_ref(), id, generation));
            let sent = request!(
                self.host,
                ClientWsRequest::MessagesCreate {
                    text_channel_ref: text_channel_ref.clone(),
                    new_message: message.clone(),
                    mark_read: false,
                },
                ClientWsReply::MessagesCreate(message) => message
            );
            let sent = match sent {
                Err(error) => match error.refusal() {
                    // Posted before this was interrupted, or deleted since
                    Some(HostErrorKind::DuplicateMessage { message_ref }) => {
                        self.get_message(message_ref.clone()).await?
                    }
                    _ => return Err(error),
                },
                Ok(message) => {
                    // The host opened it for the message
                    if let Some(chain) = self.index.chains.get_mut(&thread_id) {
                        chain.thread.archived_at = None;
                    }
                    message
                }
            };
            if sent.content.body().is_some() {
                return self.record(&sent);
            }
        }
        Err(HostError::Misplaced)
    }

    async fn create_post(
        &mut self,
        id: &EmailId,
        pending: &Pending,
        mut message: NewMessage,
        related: Option<ServerThreadId>,
    ) -> HostResult<()> {
        let title = title(pending.email.subject.as_deref());
        let metadata = related.map(|thread_id| {
            let email = json!({ "related_thread_id": thread_id });
            Metadata::from_iter([("email".to_string(), email)])
        });
        for generation in 0..MAX_GENERATIONS {
            message.idempotency_key =
                Some(idempotency_key(&self.channel.to_ref(), id, generation));
            let created = request!(
                self.host,
                ClientWsRequest::ThreadsCreate {
                    channel_ref: self.channel.to_ref(),
                    new_thread: Box::new(NewServerThread {
                        starter_message_id: None,
                        starter_message: Some(message.clone()),
                        title: Some(title.clone()),
                        metadata: metadata.clone(),
                        first_message: None,
                    }),
                },
                ClientWsReply::ThreadsCreate(created) => *created
            );
            let created = match created {
                Ok(created) => created,
                // The message with this key has no post any more, since that
                // was deleted
                Err(error)
                    if error.refusal() == Some(&HostErrorKind::Conflict) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            // If this was posted before, its message may be deleted by now
            if let Some(starter) = created.starter_message
                && starter.content.body().is_some()
            {
                self.index.insert_thread(created.thread);
                return self.record(&starter);
            }
        }
        Err(HostError::Misplaced)
    }

    /// Add a new message to the index, just as if it was read from the host.
    fn record(&mut self, message: &Message) -> HostResult<()> {
        if self.index.insert_message(message) {
            Ok(())
        } else {
            Err(HostError::Misplaced)
        }
    }

    fn new_message(
        &self,
        pending: &Pending,
        uploads: &Uploads,
        identity: &Identity,
        origin: Origin,
        profile_id: ProfileId,
        body: &str,
    ) -> NewMessage {
        let body = match body.trim_end() {
            "" => "(no text)",
            body => body,
        };
        let read = uploads.email.as_ref().unwrap_or(&pending.email);
        let mut email = read.metadata.clone();
        if let Ok(Value::Object(identity)) = serde_json::to_value(identity) {
            email.extend(identity);
        }
        match origin {
            Origin::Sent => {
                // Nobody checks these
                email.remove("dmarc");
                email.insert("sent".into(), json!(true));
            }
            Origin::Unverified => {
                email.insert("unverified".into(), json!(true));
            }
            Origin::Received => {}
        }
        let missing = read.attachment_count - uploads.asset_ids.len();
        if missing > 0 {
            email.insert("missing_attachments".into(), json!(missing));
        }
        NewMessage {
            author: self.host.bot.clone(),
            body: sender::with_note(body, missing, read.is_cut_off),
            reply_to: None,
            metadata: Some(Metadata::from_iter([(
                "email".to_string(),
                Value::Object(email),
            )])),
            attachments: uploads.asset_ids.clone(),
            idempotency_key: None,
            profile_id: Some(profile_id),
            displayed_created_at: Some(pending.received_at),
        }
    }

    /// Delete the messages of emails that were deleted, and the posts that
    /// nothing is left of. Only right after all folders were synced, since an
    /// email may have moved.
    ///
    /// `confirmed` is how many emails someone said to delete although they are
    /// many. If more are missing by now, that isn't what they meant.
    pub async fn delete_missing(
        &mut self,
        mail: &mut Mail,
        confirmed: Option<usize>,
    ) -> HostResult<()> {
        if mail.missing.is_empty() {
            return self.hold_deletions(false).await;
        }
        // Others may only be moving to a folder that was already checked
        let lost = mail.missing.values().filter(|time| !time.is_zero()).count();
        if lost == 0 {
            return Ok(());
        }
        let has_unreadable = mail.has_unreadable();
        let is_confirmed = !has_unreadable
            && confirmed.is_some_and(|count| mail.missing.len() <= count);
        if confirmed.is_some() && !is_confirmed {
            log::error!(
                "/delete-missing did nothing, since more emails are missing \
                 from {} by now, or something in it can't be read",
                self.mailbox.address
            );
        }
        let known = self.index.emails.len();
        let is_held = self.mailbox.deletions_held;
        if !is_confirmed && must_hold(is_held, lost, known) {
            if !is_held {
                log::error!(
                    "{lost} of {known} emails are no longer in {}. {}",
                    self.mailbox.address,
                    self.mailbox.hold_notice()
                );
            }
            return self.hold_deletions(true).await;
        }
        let mut missing = HashMap::<ServerThreadId, Vec<MessageRef>>::new();
        for (id, time) in &mail.missing {
            if is_due(*time, is_confirmed, has_unreadable)
                && let Some(email) = self.index.emails.get(id)
            {
                missing
                    .entry(email.thread_id)
                    .or_default()
                    .push(email.message_ref.clone());
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let count = missing.values().map(Vec::len).sum::<usize>();
        log::info!(
            "Deleting {count} emails that are gone from {}",
            self.mailbox.address
        );
        self.hold_deletions(false).await?;
        for (thread_id, message_refs) in missing {
            match self.delete_from_post(thread_id, message_refs).await {
                Err(error) if error.is_isolated() => {
                    log::error!("Failed to update post {thread_id}: {error}");
                }
                result => result?,
            }
        }
        Ok(())
    }

    /// Remember whether too many emails are missing to delete any. The forum's
    /// metadata has it, so that it outlasts the bot.
    async fn hold_deletions(&mut self, is_held: bool) -> HostResult<()> {
        let before =
            std::mem::replace(&mut self.mailbox.deletions_held, is_held);
        if before == is_held {
            return Ok(());
        }
        self.save_mailbox().await
    }

    /// Save what the forum's metadata says about the mailbox.
    async fn save_mailbox(&self) -> HostResult<()> {
        let channel = request!(
            self.host,
            ClientWsRequest::ChannelsGetById {
                channel_ref: self.channel.to_ref(),
            },
            ClientWsReply::ChannelsGetById(channel) => channel
        )?;
        let mut metadata = channel.metadata.unwrap_or_default();
        let mut email = json!(self.mailbox);
        // Only the settings decide on this
        if let Some(title) =
            metadata.get("email").and_then(|it| it.get("title"))
        {
            email["title"] = title.clone();
        }
        metadata.insert("email".into(), email);
        request!(
            self.host,
            ClientWsRequest::ChannelsUpdate {
                channel_ref: self.channel.to_ref(),
                channel_update: ServerChannelUpdate {
                    expected_updated_at: channel.updated_at,
                    title: None,
                    description: None,
                    metadata: Some(Some(metadata)),
                },
            },
            ClientWsReply::ChannelsUpdate(_) => ()
        )
    }

    async fn delete_from_post(
        &mut self,
        thread_id: ServerThreadId,
        message_refs: Vec<MessageRef>,
    ) -> HostResult<()> {
        let Some(thread) = self.get_thread(thread_id).await? else {
            return Ok(());
        };
        let gone = message_refs
            .iter()
            .map(|message_ref| message_ref.id)
            .collect::<HashSet<_>>();
        let is_all = self.index.emails_of(thread_id).count() == gone.len();
        // Unless someone wrote in it, which updates may not have told yet
        if is_all
            && read_messages(&self.host, thread.text_channel_ref())
                .await?
                .iter()
                .all(|message| {
                    message.content.body().is_none()
                        || gone.contains(&message.id)
                })
        {
            request!(
                self.host,
                ClientWsRequest::ThreadsDelete {
                    thread_ref: thread.to_ref(),
                },
                ClientWsReply::ThreadsDelete => ()
            )?;
            self.index.remove_thread(thread_id);
            return Ok(());
        }
        for message_ref in message_refs {
            let message_id = message_ref.id;
            request!(
                self.host,
                ClientWsRequest::MessagesDelete { message_ref },
                ClientWsReply::MessagesDelete(_) => ()
            )?;
            self.index.remove_message(message_id);
        }
        Ok(())
    }

    /// Show the quotes that were left out of messages for emails that are gone,
    /// whoever deleted them.
    pub async fn restore_quotes(&mut self, mail: &Mail) -> HostResult<()> {
        let lost = self
            .index
            .emails
            .values()
            .filter_map(|email| {
                let quote = email.hidden_quote.as_ref()?;
                let is_there = self.index.emails.contains_key(&quote.of)
                    || mail.pending.contains_key(&quote.of);
                (!is_there)
                    .then(|| (email.message_ref.clone(), quote.text.clone()))
            })
            .collect::<Vec<_>>();
        for (message_ref, quote) in lost {
            let id = message_ref.id;
            match self.restore_quote(message_ref, &quote).await {
                Err(error) if error.is_isolated() => {
                    log::error!("Failed to update message {id}: {error}");
                }
                result => result?,
            }
        }
        Ok(())
    }

    async fn restore_quote(
        &mut self,
        message_ref: MessageRef,
        quote: &str,
    ) -> HostResult<()> {
        let message = self.get_message(message_ref.clone()).await?;
        let Some(body) = message.content.body() else {
            return Ok(());
        };
        let body = format!("{body}\n{quote}");
        let mut metadata = message.metadata.unwrap_or_default();
        if let Some(Value::Object(email)) = metadata.get_mut("email") {
            email.remove("hidden_quote");
        }
        let message = request!(
            self.host,
            ClientWsRequest::MessagesUpdate {
                message_ref,
                message_update: MessageUpdate {
                    body: Some(body),
                    metadata: Some(Some(metadata)),
                    attachments: None,
                    expected_updated_at: message.updated_at,
                },
            },
            ClientWsReply::MessagesUpdate(message) => message
        )?;
        self.index.insert_message(&message);
        Ok(())
    }

    /// Close the posts of chains that aren't in the inbox and open the others,
    /// and note which folders they are in, and how many emails are unread.
    pub async fn update_posts(
        &mut self,
        mail: &mut Mail,
        folders: &[Folder],
    ) -> HostResult<()> {
        for (thread_id, state) in self.post_states(mail, folders) {
            if let Some((last, repeats)) = mail.updated.get(&thread_id)
                && *last == state
                && !repeats.is_due()
            {
                continue;
            }
            // Once more if the post changed since it was read
            for _ in 0..2 {
                let Some(update) = self.post_update(thread_id, &state) else {
                    break;
                };
                let thread_ref =
                    ServerThreadRef::new(self.channel.host.clone(), thread_id);
                let updated = request!(
                    self.host,
                    ClientWsRequest::ThreadsUpdate {
                        thread_ref,
                        thread_update: update,
                    },
                    ClientWsReply::ThreadsUpdate(thread) => thread
                );
                match updated {
                    Ok(thread) => {
                        self.index.insert_thread(thread);
                        let (last, repeats) =
                            mail.updated.entry(thread_id).or_default();
                        if *last != state {
                            (*last, *repeats) = (state, Repeats::default());
                        }
                        repeats.add();
                        break;
                    }
                    Err(error) => match error.refusal() {
                        Some(
                            HostErrorKind::Conflict | HostErrorKind::NotFound,
                        ) => {
                            if self.get_thread(thread_id).await?.is_none() {
                                break;
                            }
                        }
                        Some(_) => {
                            log::error!(
                                "Failed to update post {thread_id}: {error}"
                            );
                            break;
                        }
                        None => return Err(error),
                    },
                }
            }
        }
        Ok(())
    }

    /// How all posts should be, as in the mailbox.
    fn post_states(
        &self,
        mail: &Mail,
        folders: &[Folder],
    ) -> Vec<(ServerThreadId, PostState)> {
        let locations = mail.locations();
        let states = self.index.chains.iter().map(|(thread_id, chain)| {
            let found = chain
                .emails
                .iter()
                .filter_map(|id| locations.get(&**id))
                .collect::<Vec<_>>();
            let is_in = |folder: &&Folder| {
                found.iter().any(|it| it.folders.contains(&*folder.name))
            };
            let is_in_inbox = folders
                .iter()
                .filter(|folder| folder.kind == FolderKind::Inbox)
                .any(|folder| is_in(&folder));
            // An email that can't be read may be in the inbox
            let may_close =
                chain.thread.is_archived() || !mail.may_miss_emails();
            let mut labels = folders
                .iter()
                .filter(|folder| folder.kind != FolderKind::All)
                .filter(is_in)
                .map(|folder| folder.title.clone())
                .collect::<Vec<_>>();
            labels.sort_unstable();
            let state = PostState {
                is_closed: !is_in_inbox && may_close,
                labels,
                unread: found.iter().filter(|it| !it.seen).count(),
            };
            (*thread_id, state)
        });
        states.collect()
    }

    /// What has to change about a post, if anything.
    fn post_update(
        &self,
        thread_id: ServerThreadId,
        state: &PostState,
    ) -> Option<ServerThreadUpdate> {
        let chain = self.index.chains.get(&thread_id)?;
        let thread = &chain.thread;
        let mut email = chain.metadata();
        email.insert("labels".into(), json!(state.labels));
        email.insert("unread".into(), json!(state.unread));
        let mut metadata = thread.metadata.clone().unwrap_or_default();
        metadata.insert("email".into(), email.into());
        let is_same = thread.metadata.as_ref() == Some(&metadata);
        let is_closed = thread.is_archived();
        if is_same && is_closed == state.is_closed {
            return None;
        }
        Some(ServerThreadUpdate {
            expected_updated_at: thread.updated_at,
            title: None,
            metadata: (!is_same).then_some(Some(metadata)),
            archived: (is_closed != state.is_closed).then_some(state.is_closed),
        })
    }

    /// Read a post again, unless it is gone.
    async fn get_thread(
        &mut self,
        thread_id: ServerThreadId,
    ) -> HostResult<Option<ServerThread>> {
        let thread_ref =
            ServerThreadRef::new(self.channel.host.clone(), thread_id);
        let thread = request!(
            self.host,
            ClientWsRequest::ThreadsGetById { thread_ref },
            ClientWsReply::ThreadsGetById(thread) => thread
        );
        match thread {
            Ok(thread) => {
                self.index.insert_thread(thread.clone());
                Ok(Some(thread))
            }
            // An update says so too, after which its emails are posted again
            Err(error) if error.refusal() == Some(&HostErrorKind::NotFound) => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn get_message(
        &self,
        message_ref: MessageRef,
    ) -> HostResult<Message> {
        request!(
            self.host,
            ClientWsRequest::MessagesGetById {
                message_ref,
                allow_deferred_asset_urls: true,
            },
            ClientWsReply::MessagesGetById(message) => message.content
        )
    }
}

/// Whether to delete nothing while emails are missing. Once that is so, it stays
/// until all of them are back, since the rest of a loss is no less suspicious.
fn must_hold(is_held: bool, lost: usize, known: usize) -> bool {
    is_held || lost >= SUSPICIOUS_LOSS && lost * SUSPICIOUS_SHARE > known
}

/// Whether to delete the message of an email, given how long it is missing. Not
/// while something can't be read, since the email may be there.
fn is_due(
    missing_for: Duration,
    is_confirmed: bool,
    has_unreadable: bool,
) -> bool {
    let is_lost = is_confirmed && !missing_for.is_zero();
    !has_unreadable && (is_lost || missing_for >= MISSING_FOR)
}

/// The metadata has the whole subject, which replies are compared with.
fn title(subject: Option<&str>) -> String {
    parse::clean_line(subject.unwrap_or("(no subject)"), MAX_TITLE_CHARS)
}

/// The same for the same email in the same forum, so that the host refuses to
/// have it twice. Messages keep their key when they are deleted, so posting one
/// again takes the key of the next generation.
fn idempotency_key(
    forum: &ServerChannelRef,
    id: &EmailId,
    generation: u32,
) -> MessageIdempotencyKey {
    let hash = Sha256::digest(format!("{forum} {id} {generation}"));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid().into()
}

#[cfg(test)]
mod tests {
    use runelink_types::{Host, ServerChannelId};

    use super::*;

    #[test]
    fn many_missing_emails_are_suspicious() {
        for (lost, known) in [(12, 12), (12, 13), (10, 39)] {
            assert!(must_hold(false, lost, known));
        }
        for (lost, known) in [(9, 9), (10, 40), (100, 10_000)] {
            assert!(!must_hold(false, lost, known));
        }
        // Most of a loss came back
        assert!(must_hold(true, 14, 70));
    }

    #[test]
    fn missing_emails_are_deleted_after_a_day() {
        let short = Duration::from_secs(1);
        assert!(is_due(MISSING_FOR, false, false));
        assert!(!is_due(MISSING_FOR - short, false, false));
        assert!(is_due(short, true, false));
        // They may only be moving
        assert!(!is_due(Duration::ZERO, true, false));
        for is_confirmed in [false, true] {
            assert!(!is_due(MISSING_FOR * 2, is_confirmed, true));
        }
    }

    #[test]
    fn keys_only_depend_on_the_forum_and_email() {
        let forum = |id: u128| {
            ServerChannelRef::new(
                Host::parse("example.com").unwrap(),
                ServerChannelId::from(uuid::Uuid::from_u128(id)),
            )
        };
        let key = idempotency_key(&forum(1), &"a".into(), 0);
        // Changing how keys are made would post emails again
        assert_eq!(key.to_string(), "7f38a02e-0f15-86a8-a241-113651d3998f");
        for other in [
            idempotency_key(&forum(2), &"a".into(), 0),
            idempotency_key(&forum(1), &"b".into(), 0),
            idempotency_key(&forum(1), &"a".into(), 1),
        ] {
            assert_ne!(key, other);
        }
    }
}
