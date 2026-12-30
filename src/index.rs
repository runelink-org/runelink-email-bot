//! What the bot posted before, from the metadata of its posts and messages. It
//! is only kept in memory, and read again whenever the bot signs in.

use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use runelink_types::{
    ClientWsReply, ClientWsRequest, ClientWsUpdate, Message, MessageId,
    MessagePageCursor, MessagePagePosition, MessagePageQuery, MessageRef,
    ServerChannel, ServerThread, ServerThreadId, ServerThreadPageQuery,
    TextChannelId, TextChannelRef, UserRef,
    metadata::Metadata,
    thread::{ServerThreadSort, SortDirection},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

use crate::{
    host::{Host, HostResult, request},
    parse, sender,
};

/// How many text channels to read at once.
const CONCURRENT_READS: usize = 8;
const THREAD_PAGE_LIMIT: u32 = 100;
/// Crafted emails can have over 100 KB of text and metadata each, and a page
/// has to fit in a websocket frame.
const MESSAGE_PAGE_LIMIT: u32 = 50;
/// How many of a chain's last emails to look for a quote in.
const QUOTABLE_EMAILS: usize = 50;
/// How much text of an email and what it quotes to compare quotes to, which is
/// more than an email can have.
const MAX_QUOTABLE_BYTES: usize = 100_000;

/// Names an email by [`parse::text_hash`].
pub type EmailId = String;

/// The parts of a message's `email` metadata that the bot needs to find the
/// email again.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Identity {
    pub id: EmailId,
    /// See [`parse::fingerprint`].
    pub fingerprint: String,
    /// The email whose text was left out from the end of this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_quote_of: Option<EmailId>,
    /// The emails it follows, nearest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
}

/// The rest of what the bot reads from there, which [`parse`] and [`sender`]
/// write.
#[derive(Deserialize)]
struct Stored {
    #[serde(flatten)]
    identity: Identity,
    message_id: Option<String>,
    subject: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    received_at: OffsetDateTime,
}

/// A post for a chain of replies.
pub struct Chain {
    pub thread: ServerThread,
    pub emails: HashSet<EmailId>,
    /// Unknown once it has no emails.
    base_subject: Option<String>,
}

/// An email that has a message.
pub struct Posted {
    pub thread_id: ServerThreadId,
    pub message_ref: MessageRef,
    /// Whether it started the post, which puts its message in the forum.
    pub is_starter: bool,
    /// Since when the bot knows its message.
    pub known_since: Instant,
    /// Since when it seems to be gone from the mailbox.
    pub missing_since: Option<Instant>,
    header_id: Option<String>,
    received_at: OffsetDateTime,
    hidden_quote_of: Option<EmailId>,
    text: String,
}

pub struct Index {
    bot: UserRef,
    forum: ServerChannel,
    pub chains: HashMap<ServerThreadId, Chain>,
    pub emails: HashMap<EmailId, Posted>,
    fingerprints: HashMap<String, EmailId>,
    text_channels: HashMap<TextChannelId, ServerThreadId>,
    /// The chains with emails that have or refer to an ID.
    references: HashMap<String, HashSet<ServerThreadId>>,
}

impl Index {
    fn new(bot: UserRef, forum: ServerChannel) -> Self {
        Self {
            bot,
            forum,
            chains: HashMap::new(),
            emails: HashMap::new(),
            fingerprints: HashMap::new(),
            text_channels: HashMap::new(),
            references: HashMap::new(),
        }
    }

    /// Read what the bot posted in a forum.
    pub async fn load(host: &Host, forum: &ServerChannel) -> HostResult<Self> {
        let mut index = Self::new(host.bot.clone(), forum.clone());
        let mut page = ServerThreadPageQuery {
            sort: ServerThreadSort::Created,
            direction: SortDirection::Ascending,
            limit: Some(THREAD_PAGE_LIMIT),
            ..Default::default()
        };
        loop {
            let found = request!(
                host,
                ClientWsRequest::ThreadsGetByChannel {
                    channel_ref: forum.to_ref(),
                    page: page.clone(),
                },
                ClientWsReply::ThreadsGetByChannel(page) => page
            )?;
            for thread in found.threads {
                index.insert_thread(thread);
            }
            match found.next {
                Some(cursor) => page = page.after(cursor),
                None => break,
            }
        }
        let text_channels = index
            .chains
            .values()
            .filter(|chain| chain.thread.message_count > 0)
            .map(|chain| chain.thread.text_channel_ref())
            .chain(forum.text_channel_ref())
            .collect::<Vec<_>>();
        let mut messages = stream::iter(text_channels)
            .map(|text_channel| read_messages(host, text_channel))
            .buffer_unordered(CONCURRENT_READS);
        while let Some(messages) = messages.try_next().await? {
            for message in &messages {
                index.insert_message(message);
            }
        }
        drop(messages);
        Ok(index)
    }

    /// Keep a post up to date, if it is one of the bot's.
    pub fn insert_thread(&mut self, thread: ServerThread) {
        let is_ours = thread.parent_channel_id == self.forum.id
            && thread.host == self.forum.host
            && thread
                .creator
                .as_ref()
                .is_some_and(|creator| creator.as_ref() == self.bot);
        if !is_ours {
            return;
        }
        if let Some(chain) = self.chains.get_mut(&thread.id) {
            chain.thread = thread;
        } else {
            self.text_channels.insert(thread.text_channel_id, thread.id);
            let chain = Chain {
                thread,
                emails: HashSet::new(),
                base_subject: None,
            };
            self.chains.insert(chain.thread.id, chain);
        }
    }

    /// Add the email that a message is for, returning whether it is one.
    /// Others can write such metadata too, so only the bot's own messages
    /// count.
    pub fn insert_message(&mut self, message: &Message) -> bool {
        let author = message.author.as_ref().map(|author| author.as_ref());
        let Some(body) = message.content.body() else {
            return false;
        };
        let stored = message
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("email"))
            .and_then(|email| Stored::deserialize(email).ok());
        let (Some(stored), true) = (stored, author == Some(self.bot.clone()))
        else {
            return false;
        };
        let is_starter =
            self.forum.text_channel_id() == Some(message.text_channel_id);
        let thread_id = if is_starter {
            message.thread_id
        } else {
            self.text_channels.get(&message.text_channel_id).copied()
        };
        let Some(chain) = thread_id.and_then(|id| self.chains.get_mut(&id))
        else {
            return false;
        };
        let Identity {
            id,
            fingerprint,
            hidden_quote_of,
            references,
        } = stored.identity;
        chain.base_subject.get_or_insert_with(|| {
            parse::base_subject(stored.subject.as_deref().unwrap_or_default())
        });
        chain.emails.insert(id.clone());
        for header_id in stored.message_id.iter().chain(&references) {
            self.references
                .entry(header_id.clone())
                .or_default()
                .insert(chain.thread.id);
        }
        self.fingerprints.insert(fingerprint, id.clone());
        let known = self.emails.get(&id);
        let posted = Posted {
            thread_id: chain.thread.id,
            message_ref: message.to_ref(),
            is_starter,
            known_since: known.map_or_else(Instant::now, |it| it.known_since),
            missing_since: known.and_then(|it| it.missing_since),
            header_id: stored.message_id,
            received_at: stored.received_at,
            hidden_quote_of,
            text: sender::text_of(body).into(),
        };
        self.emails.insert(id, posted);
        true
    }

    /// Follow what others do in the forum, returning whether that removed
    /// emails.
    pub fn apply(&mut self, update: ClientWsUpdate) -> bool {
        match update {
            ClientWsUpdate::ThreadUpserted(thread) => {
                self.insert_thread(thread);
                false
            }
            ClientWsUpdate::ThreadDeleted { thread_id, .. } => {
                self.remove_thread(thread_id)
            }
            ClientWsUpdate::MessageUpserted(message)
                if message.content.body().is_none() =>
            {
                self.remove_message(message.id)
            }
            _ => false,
        }
    }

    /// Forget a post that was deleted, returning whether it was known.
    pub fn remove_thread(&mut self, thread_id: ServerThreadId) -> bool {
        let Some(chain) = self.chains.remove(&thread_id) else {
            return false;
        };
        self.text_channels.remove(&chain.thread.text_channel_id);
        self.references.retain(|_, chains| {
            chains.remove(&thread_id);
            !chains.is_empty()
        });
        for id in &chain.emails {
            self.emails.remove(id);
        }
        self.fingerprints
            .retain(|_, id| self.emails.contains_key(id));
        true
    }

    /// Forget an email whose message was deleted, returning whether it was
    /// known. Its chain is still found by its ID.
    pub fn remove_message(&mut self, message_id: MessageId) -> bool {
        let removed = self
            .emails
            .extract_if(|_, email| email.message_ref.id == message_id)
            .next();
        let Some((id, email)) = removed else {
            return false;
        };
        if let Some(chain) = self.chains.get_mut(&email.thread_id) {
            chain.emails.remove(&id);
        }
        self.fingerprints.retain(|_, it| *it != id);
        true
    }

    pub fn find_by_fingerprint(&self, fingerprint: &str) -> Option<&EmailId> {
        self.fingerprints.get(fingerprint)
    }

    /// The posts with emails that have or refer to any of these IDs, oldest
    /// first.
    pub fn find_chains(&self, header_ids: &[String]) -> Vec<&Chain> {
        let ids = header_ids
            .iter()
            .filter_map(|id| self.references.get(id))
            .flatten()
            .collect::<HashSet<_>>();
        let mut chains = ids
            .into_iter()
            .filter_map(|id| self.chains.get(id))
            .collect::<Vec<_>>();
        chains.sort_by_key(|chain| {
            (chain.thread.created_at, chain.thread.id.as_uuid())
        });
        chains
    }

    /// The emails of a post.
    pub fn emails_of(
        &self,
        thread_id: ServerThreadId,
    ) -> impl Iterator<Item = (&EmailId, &Posted)> {
        self.chains
            .get(&thread_id)
            .into_iter()
            .flat_map(|chain| &chain.emails)
            .filter_map(|id| self.emails.get_key_value(id))
    }

    /// The message of a post's email with an ID that can be replied to. If
    /// several have the ID, as with forged ones, it isn't clear which is meant.
    pub fn find_parent(
        &self,
        thread_id: ServerThreadId,
        header_id: &str,
    ) -> Option<MessageId> {
        let mut found = self
            .emails_of(thread_id)
            .map(|(_, email)| email)
            .filter(|email| email.header_id.as_deref() == Some(header_id));
        let email = found.next().filter(|_| found.next().is_none())?;
        // The starter message is in the forum's text channel
        (!email.is_starter).then_some(email.message_ref.id)
    }

    /// The emails whose text was left out from the end of a post's other emails,
    /// if they are among those that go. Returns the message of each of the
    /// others, with that text and the email that follows in what it quotes.
    pub fn lost_quotes(
        &self,
        thread_id: ServerThreadId,
        gone: &HashSet<MessageId>,
    ) -> Vec<(MessageRef, String, Option<EmailId>)> {
        let find_gone = |id: &EmailId| {
            self.emails
                .get(id)
                .filter(|email| gone.contains(&email.message_ref.id))
        };
        self.emails_of(thread_id)
            .filter(|(_, email)| !gone.contains(&email.message_ref.id))
            .filter_map(|(_, email)| {
                let mut next = &email.hidden_quote_of;
                let mut texts = Vec::new();
                while let Some(email) = next.as_ref().and_then(find_gone)
                    // They only refer to earlier ones
                    && texts.len() < self.emails.len()
                {
                    texts.push(&*email.text);
                    next = &email.hidden_quote_of;
                }
                (!texts.is_empty()).then(|| {
                    let message_ref = email.message_ref.clone();
                    (message_ref, texts.join("\n"), next.clone())
                })
            })
            .collect()
    }

    /// The texts of a post's last emails, with what they quote.
    pub fn quotable_texts(
        &self,
        thread_id: ServerThreadId,
    ) -> (Vec<&EmailId>, Vec<String>) {
        let mut emails = self.emails_of(thread_id).collect::<Vec<_>>();
        emails.sort_by_key(|(_, email)| std::cmp::Reverse(email.received_at));
        emails.truncate(QUOTABLE_EMAILS);
        emails
            .into_iter()
            .map(|(id, email)| (id, self.whole_text(email)))
            .unzip()
    }

    fn whole_text(&self, email: &Posted) -> String {
        let mut text = email.text.clone();
        let mut quoted = &email.hidden_quote_of;
        while text.len() < MAX_QUOTABLE_BYTES
            && let Some(email) =
                quoted.as_ref().and_then(|id| self.emails.get(id))
        {
            text.push('\n');
            text.push_str(&email.text);
            quoted = &email.hidden_quote_of;
        }
        text
    }
}

impl Chain {
    pub fn is_about(&self, base_subject: &str) -> bool {
        self.base_subject.as_deref() == Some(base_subject)
    }

    /// The post's `email` metadata.
    pub fn metadata(&self) -> Metadata {
        self.thread
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("email"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }
}

/// All messages in a text channel.
pub async fn read_messages(
    host: &Host,
    text_channel_ref: TextChannelRef,
) -> HostResult<Vec<Message>> {
    let mut messages: Vec<Message> = Vec::new();
    loop {
        let page = MessagePageQuery {
            cursor: messages.last().map(|oldest| {
                MessagePageCursor::Before(MessagePagePosition::Message(
                    oldest.id,
                ))
            }),
            limit: Some(MESSAGE_PAGE_LIMIT),
        };
        let page = request!(
            host,
            ClientWsRequest::MessagesGetByTextChannel {
                text_channel_ref: text_channel_ref.clone(),
                page,
            },
            ClientWsReply::MessagesGetByTextChannel(page) => page
        )?;
        let is_last = !page.has_more_before || page.messages.is_empty();
        messages.extend(page.messages);
        if is_last {
            return Ok(messages);
        }
    }
}
