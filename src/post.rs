//! Posts emails, and keeps the posts as the mailbox has them.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use runelink_client::ws::HostErrorKind;
use runelink_types::{
    ClientWsReply, ClientWsRequest, Message, MessageIdempotencyKey, MessageRef,
    MessageUpdate, NewMessage, NewServerThread, ServerChannel,
    ServerChannelRef, ServerThread, ServerThreadId, ServerThreadRef,
    ServerThreadUpdate, metadata::Metadata,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::{
    config::MailboxConfig,
    host::{Host, HostError, HostResult, MAX_TITLE_CHARS, request},
    imap::{Folder, FolderKind},
    index::{EmailId, Identity, Index, read_messages},
    parse,
    sender::{self, Origin},
    sync::{Mail, Pending},
};

/// How much earlier an email must have been in no folder already to count as
/// deleted. It may only be moving to a folder that was already checked.
const MISSING_FOR: Duration = Duration::from_secs(30);

/// How long to wait for the copy among the sent emails of one that the mailbox
/// got from its own address.
const SENT_DELAY: time::Duration = time::Duration::minutes(3);

/// If at least this many emails are all gone at once, something else is more
/// likely than that all of them were deleted.
const SUSPICIOUS_LOSS: usize = 10;

/// How often an email can be posted again after its message was deleted.
const MAX_GENERATIONS: u32 = 100;

/// The bot's side of a mailbox, while it is signed in.
pub struct Forum {
    pub host: Host,
    pub channel: ServerChannel,
    pub index: Index,
}

impl Forum {
    /// Follow what others did in the forum since the last time. The mailbox
    /// decides which emails there are, so those that lost their message are
    /// posted again.
    pub fn apply_updates(&mut self, mail: &mut Mail) {
        let mut lost_emails = false;
        while let Some(update) = self.host.next_update() {
            lost_emails |= self.index.apply(update);
        }
        if lost_emails {
            mail.forget_unposted(&self.index);
        }
    }

    /// Post new emails, oldest first.
    pub async fn post(
        &mut self,
        mail: &mut Mail,
        folders: &[Folder],
        config: &MailboxConfig,
    ) -> HostResult<()> {
        let locations = mail.locations();
        let mut emails = mail
            .pending
            .iter()
            .filter(|(_, pending)| pending.is_due())
            .filter_map(|(id, pending)| {
                let location = locations.get(&**id)?;
                let is_sent = folders.iter().any(|folder| {
                    folder.kind == FolderKind::Sent
                        && location.folders.contains(&*folder.name)
                });
                let origin = if is_sent {
                    Origin::Sent
                } else if pending.email.from.address == config.address {
                    Origin::Unverified
                } else {
                    Origin::Received
                };
                // Its copy among the sent emails may be saved after others
                // arrive
                let age = OffsetDateTime::now_utc() - pending.received_at;
                let must_wait = origin == Origin::Unverified
                    && (age < SENT_DELAY || mail.may_miss_emails());
                (!must_wait).then(|| (pending.received_at, id.clone(), origin))
            })
            .collect::<Vec<_>>();
        emails.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let mut count = 0;
        for (_, id, origin) in emails {
            let Some(pending) = mail.pending.get_mut(&id) else {
                continue;
            };
            pending.start_try();
            if !pending.is_due() {
                log::warn!(
                    "Posting the email of {} that arrived at {} failed several \
                     times. If it fails again, others go first",
                    config.address,
                    pending.received_at
                );
            }
            match self.post_email(&id, pending, origin).await {
                Ok(()) => {
                    count += 1;
                    mail.pending.remove(&id);
                }
                // One that can't be posted doesn't hold up the others
                Err(error) if error.is_isolated() => {
                    if error.refusal() == Some(&HostErrorKind::BadRequest) {
                        pending.give_up();
                    } else {
                        pending.postpone();
                    }
                    let next = if pending.is_given_up() {
                        "It is left out until the bot starts again"
                    } else {
                        "It is tried again later"
                    };
                    log::error!(
                        "Failed to post the email of {} that arrived at {}: \
                         {error}. {next}",
                        config.address,
                        pending.received_at
                    );
                }
                Err(error) => return Err(error),
            }
        }
        if count > 0 {
            log::info!("Posted new emails of {}: {count}", config.address);
        }
        Ok(())
    }

    /// Post an email as a message of its chain's post, or as a new post.
    async fn post_email(
        &mut self,
        id: &EmailId,
        pending: &Pending,
        origin: Origin,
    ) -> HostResult<()> {
        let email = &pending.email;
        let base_subject =
            parse::base_subject(email.subject.as_deref().unwrap_or_default());
        let chains = self.index.find_chains(&email.header_ids());
        let mut identity = Identity {
            id: id.clone(),
            fingerprint: pending.fingerprint.clone(),
            hidden_quote_of: None,
            references: email.references.clone(),
        };
        let chain = chains.iter().find(|chain| chain.is_about(&base_subject));
        let Some(chain) = chain else {
            let related = chains.first().map(|chain| chain.thread.id);
            let message =
                self.new_message(pending, &identity, origin, &email.body);
            return self.create_post(id, pending, message, related).await;
        };

        let thread = &chain.thread;
        let text_channel_ref = thread.text_channel_ref();
        let thread_id = thread.id;
        let (ids, texts) = self.index.quotable_texts(thread_id);
        let mut body = &*email.body;
        if let Some((start, other)) = parse::known_quote(body, &texts) {
            body = &body[..start];
            identity.hidden_quote_of = ids.get(other).map(|id| (*id).clone());
        }
        let mut message = self.new_message(pending, &identity, origin, body);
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
        identity: &Identity,
        origin: Origin,
        body: &str,
    ) -> NewMessage {
        let body = match body.trim_end() {
            "" => "(no text)",
            body => body,
        };
        let mut email = pending.email.metadata.clone();
        if let Ok(Value::Object(identity)) = serde_json::to_value(identity) {
            email.extend(identity);
        }
        if origin == Origin::Sent {
            // Nobody checks these
            email.remove("dmarc");
        }
        let mut message = NewMessage {
            author: self.host.bot.clone(),
            body: body.into(),
            reply_to: None,
            metadata: Some(Metadata::from_iter([(
                "email".to_string(),
                Value::Object(email),
            )])),
            idempotency_key: None,
        };
        sender::show(
            &mut message,
            &pending.email.from,
            origin,
            pending.received_at,
        );
        message
    }

    /// Delete the messages of emails that were deleted, and the posts that
    /// nothing is left of. Only right after all folders were synced, since an
    /// email may have moved.
    pub async fn delete_missing(
        &mut self,
        mail: &Mail,
        synced_at: Instant,
    ) -> HostResult<()> {
        let emails = &self.index.emails;
        let is_missing = |since: Option<Instant>| {
            since.is_some_and(|since| {
                synced_at.saturating_duration_since(since) >= MISSING_FOR
            })
        };
        let mut missing = HashMap::<ServerThreadId, Vec<MessageRef>>::new();
        for email in emails.values().filter(|it| is_missing(it.missing_since)) {
            missing
                .entry(email.thread_id)
                .or_default()
                .push(email.message_ref.clone());
        }
        if missing.is_empty() || mail.may_miss_emails() {
            return Ok(());
        }
        let count = missing.values().map(Vec::len).sum::<usize>();
        if count == emails.len() && count >= SUSPICIOUS_LOSS {
            log::error!(
                "None of the {count} emails that were posted are in the \
                 mailbox any more, so they are kept. If that is right, delete \
                 the forum"
            );
            return Ok(());
        }
        log::info!("Emails gone from the mailbox: {count}");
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
        for (message_ref, text, next) in
            self.index.lost_quotes(thread_id, &gone)
        {
            self.restore_quote(message_ref, &text, next).await?;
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

    /// Add the text of deleted emails to a message that it was left out from.
    async fn restore_quote(
        &mut self,
        message_ref: MessageRef,
        text: &str,
        next: Option<EmailId>,
    ) -> HostResult<()> {
        let message = self.get_message(message_ref.clone()).await?;
        let Some(body) = message.content.body() else {
            return Ok(());
        };
        let (body, is_cut_off) = parse::restore_text(body, text);
        let mut metadata = message.metadata.unwrap_or_default();
        if let Some(Value::Object(email)) = metadata.get_mut("email") {
            email.remove("hidden_quote_of");
            if let Some(next) = next {
                email.insert("hidden_quote_of".into(), next.into());
            }
            if is_cut_off {
                email.insert("truncated".into(), true.into());
            }
        }
        let message = request!(
            self.host,
            ClientWsRequest::MessagesUpdate {
                message_ref,
                message_update: MessageUpdate {
                    body: Some(body),
                    metadata: Some(Some(metadata)),
                    expected_updated_at: message.updated_at,
                },
            },
            ClientWsReply::MessagesUpdate(message) => message
        )?;
        self.index.insert_message(&message);
        Ok(())
    }

    /// Close the posts of chains that aren't in the inbox and open the others,
    /// and note which folders they are in, as labels, and how many emails are
    /// unread.
    pub async fn update_posts(
        &mut self,
        mail: &Mail,
        folders: &[Folder],
    ) -> HostResult<()> {
        let locations = mail.locations();
        let may_miss_emails = mail.may_miss_emails();
        let thread_ids = self.index.chains.keys().copied().collect::<Vec<_>>();
        for thread_id in thread_ids {
            // Once more if the post changed since it was read
            for _ in 0..2 {
                let Some(update) = self.post_update(
                    thread_id,
                    &locations,
                    folders,
                    may_miss_emails,
                ) else {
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

    /// What has to change about a post for it to be as in the mailbox.
    fn post_update(
        &self,
        thread_id: ServerThreadId,
        locations: &HashMap<&str, crate::sync::Location<'_>>,
        folders: &[Folder],
        may_miss_emails: bool,
    ) -> Option<ServerThreadUpdate> {
        let chain = self.index.chains.get(&thread_id)?;
        let thread = &chain.thread;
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
        let archived =
            !is_in_inbox && (thread.is_archived() || !may_miss_emails);
        let mut titles = folders
            .iter()
            .filter(|folder| folder.kind != FolderKind::All)
            .filter(is_in)
            .map(|folder| &*folder.title)
            .collect::<Vec<_>>();
        titles.sort_unstable();
        let mut email = chain.metadata();
        email.insert("labels".into(), json!(titles));
        email.insert(
            "unread".into(),
            json!(found.iter().filter(|it| !it.seen).count()),
        );
        let mut metadata = thread.metadata.clone().unwrap_or_default();
        metadata.insert("email".into(), email.into());
        let is_same = thread.metadata.as_ref() == Some(&metadata);
        if is_same && thread.is_archived() == archived {
            return None;
        }
        Some(ServerThreadUpdate {
            expected_updated_at: thread.updated_at,
            title: None,
            metadata: (!is_same).then_some(Some(metadata)),
            archived: (thread.is_archived() != archived).then_some(archived),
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
            ClientWsRequest::MessagesGetById { message_ref },
            ClientWsReply::MessagesGetById(message) => message
        )
    }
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
