//! Reading a mailbox over IMAP. Nothing here can change it: folders are only
//! opened with `EXAMINE`, and emails are only read with `BODY.PEEK`.

use std::{collections::HashSet, fmt::Debug, sync::Arc, time::Duration};

use async_imap::{
    Authenticator, Client, Session,
    error::Error,
    extensions::idle::IdleResponse,
    imap_proto::{
        AttributeValue, MailboxDatum, NameAttribute, Response, ResponseCode,
        Status,
    },
};
use base64::{Engine as _, alphabet::Alphabet, engine};
use sha2::{Digest, Sha256};
use time::{Date, OffsetDateTime, macros::format_description};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use tokio_rustls::{TlsConnector, rustls};

use crate::{
    credentials::{Login, Secret},
    parse,
    settings::AccountSettings,
};

/// How long the server may take over a command, or over a batch of emails.
const TIMEOUT: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// Emails that are larger are only read up to here at first, which leaves out
/// most attachments but hardly any text.
const MAX_EMAIL_BYTES: u32 = 1024 * 1024;
/// How much to read of an email to get its attachments, which is more than most
/// providers allow for one.
const MAX_WHOLE_EMAIL_BYTES: u32 = 64 * 1024 * 1024;
/// How much to read of headers, which are read for many emails at once.
const MAX_HEADER_BYTES: u32 = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ImapError {
    #[error("couldn't connect: {0}")]
    Connect(String),
    #[error("couldn't log in: {0}")]
    Login(String),
    #[error("the server took too long to answer")]
    Timeout,
    #[error(
        "the server refuses to tell about new emails, so the bot will look"
    )]
    NoIdle,
    #[error("the server doesn't list an inbox")]
    NoInbox,
    // Those errors have everything that was read, such as emails
    #[error("{}", if is_unreadable(.0) {
        "the server's answer can't be read".into()
    } else {
        format!("{:.300}", .0.to_string())
    })]
    Imap(#[from] Error),
}

impl ImapError {
    /// An error that only affects one email, such as if reading it panicked.
    pub fn unreadable(error: &str) -> Self {
        Error::No(error.to_string()).into()
    }

    /// Whether the server answered that it won't do it, which leaves the
    /// connection usable.
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Imap(Error::No(_) | Error::Bad(_)))
    }
}

fn is_unreadable(error: &Error) -> bool {
    match error {
        Error::Parse(_) => true,
        // Responses that the parser refuses
        Error::Io(error) => {
            error.kind() == std::io::ErrorKind::Other
                || error.kind() == std::io::ErrorKind::InvalidData
        }
        _ => false,
    }
}

pub type ImapResult<T> = Result<T, ImapError>;

/// What the server says in a response, which errors have in debug format.
fn text_of(response: &str) -> &str {
    response
        .split_once("info: Some(\"")
        .and_then(|(_, text)| text.strip_suffix("\")"))
        .unwrap_or(response)
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send + Debug {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + Debug> Stream for T {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderKind {
    Inbox,
    Sent,
    Drafts,
    /// Has every email, along with the folders it is in.
    All,
    Other,
    /// Left out, along with the folders in it: drafts, spam, and trash.
    Excluded,
    /// Can't be opened, or shows emails that are in other folders.
    Unused,
}

#[derive(Clone, Debug)]
pub struct Folder {
    /// As the server spells it.
    pub name: String,
    /// As people read it.
    pub title: String,
    pub kind: FolderKind,
}

/// The state of a folder's emails.
pub struct FolderState {
    pub uid_validity: u32,
    pub uids: HashSet<u32>,
    /// Those that are too old to post, but may be copies of others.
    pub old: HashSet<u32>,
    pub unseen: HashSet<u32>,
}

pub struct Headers {
    pub uid: u32,
    /// Of the whole email.
    pub size: u32,
    pub raw: Vec<u8>,
}

pub struct RawEmail {
    pub received_at: OffsetDateTime,
    pub raw: Vec<u8>,
    /// Whether `raw` is only the start of the email.
    pub is_cut_off: bool,
}

impl RawEmail {
    /// A hash of what is read of the email at first.
    pub fn start_hash(&self) -> [u8; 32] {
        let end = self.raw.len().min(MAX_EMAIL_BYTES as usize);
        Sha256::digest(&self.raw[..end]).into()
    }
}

/// Whether an email goes on after the `max_bytes` that were read. Servers may
/// get its size wrong.
fn is_cut_off(raw: &[u8], size: u32, max_bytes: u32) -> bool {
    raw.len() >= max_bytes as usize && size != max_bytes
}

/// Where a copy of an email is.
#[derive(Clone)]
pub struct EmailPlace {
    /// As the server spells it.
    pub folder: String,
    pub uid_validity: u32,
    pub uid: u32,
}

pub struct Connection {
    session: Session<Box<dyn Stream>>,
    can_idle: bool,
    /// Whether the server says what folders are for if it is asked to.
    has_special_use: bool,
    /// Whether the folders in the settings were looked for.
    has_checked_names: bool,
}

async fn limited<T, E: Into<ImapError>>(
    timeout: Duration,
    future: impl Future<Output = Result<T, E>>,
) -> ImapResult<T> {
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| ImapError::Timeout)?
        .map_err(Into::into)
}

impl Connection {
    /// `secret` is the password, or an access token if the login has a refresh
    /// token. `may_idle` says whether to ask the server to tell about new
    /// emails.
    pub async fn open(
        login: &Login,
        secret: &Secret,
        may_idle: bool,
    ) -> ImapResult<Self> {
        let stream = limited(TIMEOUT, connect(login)).await?;
        let mut connection = Self::log_in(stream, login, secret).await?;
        connection.can_idle &= may_idle;
        Ok(connection)
    }

    #[cfg(test)]
    pub async fn for_test(stream: tokio::io::DuplexStream) -> ImapResult<Self> {
        let secret = Secret::new("password".into());
        let login = Login {
            host: String::new(),
            port: 0,
            username: "me".into(),
            password: Some(secret.clone()),
            refresh_token: None,
            insecure: true,
        };
        Self::log_in(Box::new(stream), &login, &secret).await
    }

    async fn log_in(
        stream: Box<dyn Stream>,
        login: &Login,
        secret: &Secret,
    ) -> ImapResult<Self> {
        let has_oauth = login.refresh_token.is_some();
        let (username, secret) = (&login.username, secret.expose());
        let mut client = Client::new(stream);
        limited(TIMEOUT, async {
            client.read_response().await?.ok_or(Error::ConnectionLost)
        })
        .await?;
        let mut session = limited(TIMEOUT, async {
            let session = if has_oauth {
                let answer =
                    format!("user={username}\x01auth=Bearer {secret}\x01\x01");
                client.authenticate("XOAUTH2", XOAuth2(answer)).await
            } else {
                client.login(username, secret).await
            };
            session.map_err(|(error, _)| match error {
                // Some servers may repeat what they were sent
                error if has_secret(&error.to_string(), secret) => {
                    ImapError::Login("the server refused it".into())
                }
                Error::No(response) | Error::Bad(response) => {
                    let reason = text_of(&response);
                    ImapError::Login(if has_oauth {
                        imap_may_be_off(reason)
                    } else {
                        reason.into()
                    })
                }
                error => error.into(),
            })
        })
        .await?;
        let capabilities = limited(TIMEOUT, session.capabilities()).await?;
        let mut connection = Self {
            can_idle: capabilities.has_str("IDLE"),
            has_special_use: capabilities.has_str("SPECIAL-USE")
                && capabilities.has_str("LIST-EXTENDED"),
            has_checked_names: false,
            session,
        };
        if has_oauth {
            // Microsoft may accept the token of a mailbox without IMAP, and only
            // refuse what comes next
            let command = "LIST \"\" INBOX".into();
            connection
                .run(TIMEOUT, command, |_| None::<()>)
                .await
                .map_err(|error| match error {
                    ImapError::Imap(Error::No(reason) | Error::Bad(reason)) => {
                        ImapError::Login(imap_may_be_off(&reason))
                    }
                    error => error,
                })?;
        }
        Ok(connection)
    }

    /// The folders, without drafts, spam, and trash.
    pub async fn folders(
        &mut self,
        account: &AccountSettings,
    ) -> ImapResult<Vec<Folder>> {
        let mut excluded = Vec::new();
        let mut command = String::from("LIST \"\" \"*\"");
        if self.has_special_use {
            command.push_str(" RETURN (SPECIAL-USE)");
        }
        let mut folders = self
            .run(TIMEOUT, command, |response| {
                let Response::MailboxData(MailboxDatum::List(list)) = response
                else {
                    return None;
                };
                // The library leaves the escaping of quoted names in
                let name =
                    list.name.replace("\\\\", "\\").replace("\\\"", "\"");
                let title = decode_folder_name(&name);
                let delimiter = list
                    .delimiter
                    .as_deref()
                    .map(|delimiter| delimiter.replace("\\\\", "\\"));
                let delimiter = delimiter.as_deref();
                let kind = if account.excluded.contains(&title) {
                    FolderKind::Excluded
                } else if account.sent.as_ref() == Some(&title) {
                    FolderKind::Sent
                } else if account.drafts.as_ref() == Some(&title) {
                    FolderKind::Drafts
                } else {
                    folder_kind(&title, delimiter, &list.name_attributes)
                };
                if let FolderKind::Drafts | FolderKind::Excluded = kind
                    && let Some(delimiter) = delimiter
                {
                    excluded.push(format!("{name}{delimiter}"));
                }
                Some(Folder { name, title, kind })
            })
            .await?;
        if !std::mem::replace(&mut self.has_checked_names, true) {
            let names = account
                .excluded
                .iter()
                .chain(&account.sent)
                .chain(&account.drafts);
            for name in names {
                if !folders.iter().any(|folder| folder.title == *name) {
                    log::warn!("The mailbox has no folder `{name}`");
                }
            }
        }
        folders.retain(|folder| {
            !matches!(
                folder.kind,
                FolderKind::Drafts | FolderKind::Excluded | FolderKind::Unused
            ) && !excluded.iter().any(|name| folder.name.starts_with(name))
        });
        // Its old emails are then looked for in the others
        folders.sort_by_key(|folder| folder.kind != FolderKind::Inbox);
        Ok(folders)
    }

    /// Run a command, and collect what is in its responses. The library's own
    /// methods take a connection that ends early, and some also a refusal, for
    /// having no more of them.
    async fn run<T>(
        &mut self,
        timeout: Duration,
        command: String,
        mut read: impl FnMut(&Response) -> Option<T>,
    ) -> ImapResult<Vec<T>> {
        limited(timeout, async {
            let id = self.session.run_command(command).await?;
            let mut found = Vec::new();
            while let Some(response) = self.session.read_response().await? {
                let response = response.parsed();
                match response {
                    Response::Done {
                        tag,
                        status,
                        outcome,
                    } if *tag == id => {
                        let reason = || {
                            let reason = outcome.information.as_deref();
                            reason.unwrap_or("no reason given").to_string()
                        };
                        return match status {
                            Status::Ok => Ok(found),
                            Status::No => Err(Error::No(reason())),
                            _ => Err(Error::Bad(reason())),
                        };
                    }
                    response => found.extend(read(response)),
                }
            }
            Err(Error::ConnectionLost)
        })
        .await
    }

    /// Open a folder to only read it, returning how many emails it has and what
    /// its UIDs are valid for.
    async fn examine(&mut self, folder: &str) -> ImapResult<(u32, u32)> {
        let name = quoted(folder)?;
        let mut exists = None;
        let mut uid_validity = None;
        self.run(TIMEOUT, format!("EXAMINE {name}"), |response| {
            match response {
                Response::MailboxData(MailboxDatum::Exists(count)) => {
                    exists = Some(*count);
                }
                Response::Data { outcome, .. } => {
                    if let Some(ResponseCode::UidValidity(validity)) =
                        outcome.code
                    {
                        uid_validity = Some(validity);
                    }
                }
                _ => {}
            }
            None::<()>
        })
        .await?;
        exists.zip(uid_validity).ok_or_else(|| {
            Error::Bad("the server didn't say what is in it".into()).into()
        })
    }

    /// Open a folder and find its emails that arrived since a date, and in the
    /// inbox also unread ones from before. With `old_since`, all others since
    /// that date are found too.
    pub async fn open_folder(
        &mut self,
        folder: &Folder,
        since: Date,
        old_since: Option<Date>,
    ) -> ImapResult<FolderState> {
        let (exists, uid_validity) = self.examine(&folder.name).await?;
        let mut found = FolderState {
            uid_validity,
            uids: HashSet::new(),
            old: HashSet::new(),
            unseen: HashSet::new(),
        };
        // Some servers refuse to search an empty folder
        if exists == 0 {
            return Ok(found);
        }
        // Folders with every email have drafts too
        let all = "UNDELETED UNDRAFT";
        let day = search_date(since);
        found.uids = self.search(&format!("SINCE {day} {all}")).await?;
        if let Some(start) = old_since.map(search_date) {
            let query = format!("SINCE {start} BEFORE {day} {all}");
            found.old = self.search(&query).await?;
        }
        // Last, so that one that arrives meanwhile doesn't seem to be read
        if folder.kind == FolderKind::Inbox {
            found.unseen = self.search(&format!("UNSEEN {all}")).await?;
            found.uids.extend(&found.unseen);
        } else {
            let start = search_date(old_since.unwrap_or(since));
            let query = format!("SINCE {start} UNSEEN {all}");
            found.unseen = self.search(&query).await?;
        }
        found.old.retain(|uid| !found.uids.contains(uid));
        found.uids.extend(&found.old);
        Ok(found)
    }

    async fn search(&mut self, query: &str) -> ImapResult<HashSet<u32>> {
        let found = self
            .run(TIMEOUT, format!("UID SEARCH {query}"), |response| {
                match response {
                    Response::MailboxData(MailboxDatum::Search(uids)) => {
                        Some(uids.clone())
                    }
                    _ => None,
                }
            })
            .await?;
        Ok(found.into_iter().flatten().collect())
    }

    /// The headers of emails in the open folder. Emails that are gone are
    /// left out.
    pub async fn headers(&mut self, uids: &[u32]) -> ImapResult<Vec<Headers>> {
        let query = format!(
            "(UID RFC822.SIZE BODY.PEEK[HEADER]<0.{MAX_HEADER_BYTES}>)"
        );
        self.fetch(uids, &query, |values| {
            Some(Headers {
                uid: find(values, |value| match value {
                    AttributeValue::Uid(uid) => Some(*uid),
                    _ => None,
                })?,
                size: find(values, |value| match value {
                    AttributeValue::Rfc822Size(size) => Some(*size),
                    _ => None,
                })?,
                raw: find(values, body_section)?,
            })
        })
        .await
    }

    /// The `Message-ID`s of emails in the open folder that have one.
    pub async fn header_ids(
        &mut self,
        uids: &[u32],
    ) -> ImapResult<Vec<(u32, String)>> {
        let query = format!(
            "(UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)]<0.{MAX_HEADER_BYTES}>)"
        );
        self.fetch(uids, &query, |values| {
            let uid = find(values, |value| match value {
                AttributeValue::Uid(uid) => Some(*uid),
                _ => None,
            })?;
            let header = find(values, body_section)?;
            Some((uid, parse::header_id(&header)?))
        })
        .await
    }

    /// The start of an email in the open folder, unless it is gone.
    pub async fn email(
        &mut self,
        headers: &Headers,
    ) -> ImapResult<Option<RawEmail>> {
        self.read_email(headers.uid, MAX_EMAIL_BYTES).await
    }

    /// An email with its attachments, unless it is gone. This opens its folder.
    pub async fn whole_email(
        &mut self,
        place: &EmailPlace,
    ) -> ImapResult<Option<RawEmail>> {
        let (_, uid_validity) = self.examine(&place.folder).await?;
        if uid_validity != place.uid_validity {
            return Ok(None);
        }
        self.read_email(place.uid, MAX_WHOLE_EMAIL_BYTES).await
    }

    async fn read_email(
        &mut self,
        uid: u32,
        max_bytes: u32,
    ) -> ImapResult<Option<RawEmail>> {
        let query = format!(
            "(UID INTERNALDATE RFC822.SIZE BODY.PEEK[]<0.{max_bytes}>)"
        );
        let emails = self
            .fetch(&[uid], &query, |values| {
                let received_at = find(values, |value| match value {
                    AttributeValue::InternalDate(date) => parse_date(date),
                    _ => None,
                })?;
                let size = find(values, |value| match value {
                    AttributeValue::Rfc822Size(size) => Some(*size),
                    _ => None,
                })?;
                let mut raw = find(values, body_section)?;
                // Some servers send more than they are asked for
                raw.truncate(max_bytes as usize);
                Some(RawEmail {
                    // Later emails can't be posted before one from the future
                    received_at: received_at.min(OffsetDateTime::now_utc()),
                    is_cut_off: is_cut_off(&raw, size, max_bytes),
                    raw,
                })
            })
            .await?;
        Ok(emails.into_iter().next())
    }

    /// Responses without what `read` needs are left out, since servers can
    /// also tell about other changes to emails in them.
    async fn fetch<T>(
        &mut self,
        uids: &[u32],
        query: &str,
        mut read: impl FnMut(&[AttributeValue]) -> Option<T>,
    ) -> ImapResult<Vec<T>> {
        let command = format!("UID FETCH {} {query}", uid_set(uids));
        self.run(FETCH_TIMEOUT, command, |response| match response {
            Response::Fetch(_, values) => read(values),
            _ => None,
        })
        .await
    }

    /// Wait for something to change in a folder, or at most for `timeout`,
    /// returning whether it did. Servers that can't tell are only given the
    /// time. If one only says so now, this fails with [`ImapError::NoIdle`],
    /// since the library can't go on with the connection.
    pub async fn wait(
        mut self,
        folder: &Folder,
        timeout: Duration,
    ) -> ImapResult<(Self, bool)> {
        if !self.can_idle {
            tokio::time::sleep(timeout).await;
            return Ok((self, false));
        }
        self.examine(&folder.name).await?;
        let mut idle = self.session.idle();
        // The library waits for more after a `NO`, and fails with the reason
        // after a `BAD`. Without a reason, the connection ended.
        limited(TIMEOUT, idle.init())
            .await
            .map_err(|error| match &error {
                ImapError::Timeout => ImapError::NoIdle,
                ImapError::Imap(Error::Io(io))
                    if io.kind() == std::io::ErrorKind::ConnectionRefused
                        && !io.to_string().is_empty() =>
                {
                    ImapError::NoIdle
                }
                _ => error,
            })?;
        let (response, _interrupt) = idle.wait_with_timeout(timeout);
        // The timeout given starts again with each keepalive
        let changed = match tokio::time::timeout(timeout, response).await {
            Err(_) | Ok(Ok(IdleResponse::Timeout)) => false,
            Ok(Ok(IdleResponse::NewData(_))) => true,
            Ok(Ok(IdleResponse::ManualInterrupt)) => {
                return Err(Error::ConnectionLost.into());
            }
            Ok(Err(error)) => return Err(error.into()),
        };
        self.session = limited(TIMEOUT, idle.done()).await?;
        Ok((self, changed))
    }
}

/// Microsoft doesn't say why it refuses a mailbox. This is the usual reason.
fn imap_may_be_off(answer: &str) -> String {
    format!(
        "{}. IMAP may be off. Turn it on at Outlook.com under Settings > Mail > \
         Forwarding and IMAP. For a work or school account, ask its IT",
        answer.trim_end_matches('.')
    )
}

/// What to answer when the server asks for an access token. It asks again to say
/// what was wrong with it, and only refuses it after an empty answer.
struct XOAuth2(String);

impl Authenticator for XOAuth2 {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> String {
        std::mem::take(&mut self.0)
    }
}

async fn connect(login: &Login) -> ImapResult<Box<dyn Stream>> {
    let failed = |error: std::io::Error| ImapError::Connect(error.to_string());
    let stream = TcpStream::connect((&*login.host, login.port))
        .await
        .map_err(failed)?;
    if login.insecure {
        return Ok(Box::new(stream));
    }
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.into(),
    };
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| ImapError::Connect(error.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(login.host.clone())
        .map_err(|error| ImapError::Connect(error.to_string()))?;
    let stream = TlsConnector::from(Arc::new(tls))
        .connect(name, stream)
        .await
        .map_err(failed)?;
    Ok(Box::new(stream))
}

/// Whether a text has a secret in it, however often it was escaped.
fn has_secret(text: &str, secret: &str) -> bool {
    let without_escaping = |text: &str| text.replace(['\\', '"'], "");
    without_escaping(text).contains(&without_escaping(secret))
}

/// A folder's name as a part of a command.
fn quoted(folder: &str) -> ImapResult<String> {
    if folder.contains(|c: char| c.is_control()) {
        return Err(Error::No("its name can't be sent".into()).into());
    }
    let name = folder.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{name}\""))
}

fn find<T>(
    values: &[AttributeValue],
    read: impl Fn(&AttributeValue) -> Option<T>,
) -> Option<T> {
    values.iter().find_map(read)
}

fn body_section(value: &AttributeValue) -> Option<Vec<u8>> {
    match value {
        AttributeValue::BodySection {
            data: Some(data), ..
        } => Some(data.to_vec()),
        _ => None,
    }
}

/// Parse a time such as ` 5-Dec-2026 09:30:00 +0100`.
fn parse_date(date: &str) -> Option<OffsetDateTime> {
    let format = format_description!(
        "[day padding:none]-[month repr:short]-[year] [hour]:[minute]:[second] [offset_hour sign:mandatory][offset_minute]"
    );
    OffsetDateTime::parse(date.trim(), format).ok()
}

/// UIDs as a set, such as `1:3,5`.
fn uid_set(uids: &[u32]) -> String {
    let mut uids = uids.to_vec();
    uids.sort_unstable();
    uids.chunk_by(|a, b| a.checked_add(1) == Some(*b))
        .map(|run| match run {
            [first, .., last] => format!("{first}:{last}"),
            _ => run[0].to_string(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// What a folder is for. Servers that don't say are judged by the names that
/// mail clients commonly use.
fn folder_kind(
    title: &str,
    delimiter: Option<&str>,
    attributes: &[NameAttribute],
) -> FolderKind {
    if title.eq_ignore_ascii_case("INBOX") {
        return FolderKind::Inbox;
    }
    let known = attributes.iter().find_map(|attribute| match attribute {
        NameAttribute::Drafts => Some(FolderKind::Drafts),
        NameAttribute::Junk | NameAttribute::Trash => {
            Some(FolderKind::Excluded)
        }
        NameAttribute::Flagged => Some(FolderKind::Unused),
        NameAttribute::Extension(name)
            if name.eq_ignore_ascii_case("\\important") =>
        {
            Some(FolderKind::Unused)
        }
        NameAttribute::Sent => Some(FolderKind::Sent),
        NameAttribute::All => Some(FolderKind::All),
        _ => None,
    });
    let name = title.to_lowercase();
    let name = delimiter
        .and_then(|delimiter| {
            name.strip_prefix("inbox")?.strip_prefix(delimiter)
        })
        .unwrap_or(&name);
    let kind = known.unwrap_or(match name {
        "trash" | "bin" | "deleted" | "deleted items" | "deleted messages"
        | "junk" | "junk email" | "junk e-mail" | "spam" | "bulk"
        | "bulk mail" => FolderKind::Excluded,
        "drafts" | "draft" => FolderKind::Drafts,
        "sent" | "sent items" | "sent messages" | "sent mail" => {
            FolderKind::Sent
        }
        _ => FolderKind::Other,
    });
    let cannot_open = attributes.iter().any(|attribute| match attribute {
        NameAttribute::NoSelect => true,
        NameAttribute::Extension(name) => {
            name.eq_ignore_ascii_case("\\nonexistent")
        }
        _ => false,
    });
    match kind {
        _ if !cannot_open => kind,
        FolderKind::Drafts | FolderKind::Excluded => FolderKind::Excluded,
        _ => FolderKind::Unused,
    }
}

/// Folder names are in a variant of UTF-7 (RFC 3501, section 5.1.3). Names
/// that aren't valid stay as they are.
fn decode_folder_name(name: &str) -> String {
    decode_utf7(name).unwrap_or_else(|| name.into())
}

fn decode_utf7(name: &str) -> Option<String> {
    let alphabet = Alphabet::new(
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,",
    )
    .ok()?;
    let base64 =
        engine::GeneralPurpose::new(&alphabet, engine::general_purpose::NO_PAD);
    let mut decoded = String::new();
    let mut rest = name;
    while let Some((text, encoded)) = rest.split_once('&') {
        decoded.push_str(text);
        let (encoded, after) = encoded.split_once('-')?;
        rest = after;
        if encoded.is_empty() {
            decoded.push('&');
            continue;
        }
        let units = base64
            .decode(encoded)
            .ok()?
            .chunks(2)
            .map(|unit| Some(u16::from_be_bytes(unit.try_into().ok()?)))
            .collect::<Option<Vec<_>>>()?;
        decoded.push_str(&String::from_utf16(&units).ok()?);
    }
    decoded.push_str(rest);
    Some(decoded)
}

/// A date as searches have it.
pub fn search_date(date: Date) -> String {
    date.format(format_description!(
        "[day padding:none]-[month repr:short]-[year]"
    ))
    .expect("dates have what the format needs")
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    #[test]
    fn uid_sets_join_runs() {
        assert_eq!(
            uid_set(&[5, 1, 2, 3, 9, 8, u32::MAX]),
            "1:3,5,8:9,4294967295"
        );
        assert_eq!(uid_set(&[7]), "7");
    }

    #[test]
    fn dates_are_parsed() {
        for (date, timestamp) in [
            (" 5-Dec-2026 09:30:00 +0100", 1796459400),
            ("05-Dec-2026 09:30:00 +0100", 1796459400),
            ("25-Dec-2026 00:00:00 -0330", 1798169400),
        ] {
            assert_eq!(
                parse_date(date).map(OffsetDateTime::unix_timestamp),
                Some(timestamp),
                "{date}"
            );
        }
    }

    #[test]
    fn folder_names_are_decoded() {
        assert_eq!(decode_folder_name("Entw&APw-rfe"), "Entwürfe");
        assert_eq!(decode_folder_name("R&-D"), "R&D");
        assert_eq!(decode_folder_name("&2D3eAA-"), "\u{1f600}");
        for invalid in ["a&b", "&AA-", "&2D0-"] {
            assert_eq!(decode_folder_name(invalid), invalid);
        }
    }

    #[test]
    fn folders_are_told_apart() {
        let kind = |title: &str, attributes: &[NameAttribute]| {
            folder_kind(title, Some("."), attributes)
        };
        use FolderKind::*;
        let no_select = NameAttribute::NoSelect;
        for (title, attributes, expected) in [
            ("Inbox", vec![], Inbox),
            ("[Gmail]", vec![no_select.clone()], Unused),
            ("[Gmail]/Spam", vec![NameAttribute::Junk], Excluded),
            ("[Gmail]/All Mail", vec![NameAttribute::All], All),
            ("INBOX.Trash", vec![no_select], Excluded),
            ("Papierkorb", vec![NameAttribute::Trash], Excluded),
            ("INBOX.Sent", vec![], Sent),
            ("Entwürfe", vec![NameAttribute::Drafts], Drafts),
            ("INBOX.Archive", vec![], Other),
            ("Work.Drafts", vec![], Other),
        ] {
            assert_eq!(kind(title, &attributes), expected, "{title}");
        }
    }

    /// Connect to a server with one email that gives this answer, or ends the
    /// connection, to the first command that contains `word`.
    async fn log_in(
        word: &'static str,
        answer: Option<&'static str>,
    ) -> ImapResult<Connection> {
        let (ours, theirs) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(theirs);
            let mut commands = BufReader::new(read).lines();
            write.write_all(b"* OK hi\r\n").await?;
            while let Some(command) = commands.next_line().await? {
                let (tag, command) = command.split_once(' ').unwrap();
                let data = match command.split_whitespace().next().unwrap() {
                    "CAPABILITY" => "* CAPABILITY IMAP4rev1 IDLE\r\n",
                    "LIST" => "* LIST () \"/\" INBOX\r\n",
                    "EXAMINE" => "* 1 EXISTS\r\n* OK [UIDVALIDITY 7] valid\r\n",
                    "UID" => "* SEARCH 5\r\n",
                    _ => "",
                };
                let answer = match answer {
                    _ if !command.contains(word) => {
                        format!("{data}{tag} OK\r\n")
                    }
                    Some(answer) => format!("{tag} {answer}\r\n"),
                    // Some data may still arrive before
                    None => {
                        write.write_all(data.as_bytes()).await?;
                        break;
                    }
                };
                write.write_all(answer.as_bytes()).await?;
            }
            std::io::Result::Ok(())
        });
        Connection::for_test(ours).await
    }

    async fn read_inbox(
        word: &'static str,
        answer: Option<&'static str>,
    ) -> ImapResult<usize> {
        let mut connection = log_in(word, answer).await?;
        let folders = connection
            .folders(&AccountSettings::new(String::new()))
            .await?;
        let since = Date::from_calendar_date(2026, time::Month::May, 1);
        let state = connection
            .open_folder(&folders[0], since.unwrap(), None)
            .await?;
        Ok(state.uids.len())
    }

    #[tokio::test]
    async fn failures_never_look_like_an_empty_folder() {
        assert_eq!(read_inbox("nothing", None).await.unwrap(), 1);
        for word in ["LIST", "EXAMINE", "UNSEEN", "SEARCH"] {
            for answer in ["NO busy", "BAD busy"] {
                let error = read_inbox(word, Some(answer)).await.unwrap_err();
                assert!(error.is_refusal(), "{word}: {error}");
            }
            let error = read_inbox(word, None).await.unwrap_err();
            assert!(!error.is_refusal(), "{word}: {error}");
        }
    }

    #[tokio::test]
    async fn refused_passwords_are_not_shown() {
        for (answer, is_shown) in [
            ("NO app login needed", true),
            ("NO bad LOGIN me password", false),
        ] {
            let error = log_in("LOGIN", Some(answer)).await.err().unwrap();
            let error = error.to_string();
            assert!(!error.contains("me password"), "{error}");
            assert_eq!(error.contains("needed"), is_shown, "{error}");
        }
        assert!(has_secret(r#"LOGIN a "b\\\"c\\\\d""#, r#"b"c\d"#));
    }

    #[tokio::test(start_paused = true)]
    async fn servers_may_refuse_to_idle() {
        let inbox = Folder {
            name: "INBOX".into(),
            title: "INBOX".into(),
            kind: FolderKind::Inbox,
        };
        for (answer, is_refusal) in
            [(Some("BAD no"), true), (Some("NO no"), true), (None, false)]
        {
            let connection = log_in("IDLE", answer).await.unwrap();
            let result = connection.wait(&inbox, TIMEOUT).await;
            let error = result.err().unwrap();
            let is_no_idle = matches!(error, ImapError::NoIdle);
            assert_eq!(is_no_idle, is_refusal, "{error}");
        }
    }
}
