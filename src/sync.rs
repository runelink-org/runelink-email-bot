//! Finds which emails a mailbox has, and in which folders.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    time::{Duration, Instant},
};

use async_imap::error::Error;
use runelink_types::ServerThreadId;
use time::{Date, OffsetDateTime};

use crate::{
    imap::{
        Connection, EmailPlace, Folder, FolderKind, Headers, ImapError,
        ImapResult, RawEmail,
    },
    index::{EmailId, Index},
    parse::{self, Email},
    post::PostState,
};

/// How long before an old email its copies are looked for. They may have taken
/// different ways, and the mail server may be in another time zone.
const BETWEEN_COPIES: time::Duration = time::Duration::days(7);

/// How many emails' headers to read at once.
const BATCH: usize = 200;

/// How long to leave out an email that couldn't be read twice.
const LEFT_OUT_FOR: Duration = Duration::from_secs(60 * 60);
/// How long posts stay open, and others wait, since something that can't be read
/// may have emails of theirs.
const MAY_HAVE_EMAILS_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// How often to do something for an email or post right away. After that, it has
/// to wait each time.
const QUICK_TRIES: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(60 * 60);
/// How long nothing has to happen for the next time to be the first again.
const CALM_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// A folder, or an email in it by the validity of its UID and the UID.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Place {
    folder: String,
    email: Option<(u32, u32)>,
}

/// Something that couldn't be read.
struct Unreadable {
    since: Instant,
    /// Emails are left out until then.
    retry_at: Instant,
}

/// The emails found in a folder.
struct Copies {
    uid_validity: u32,
    by_uid: HashMap<u32, Copy>,
    /// Emails that are too old to post, so that they aren't read each time.
    /// They have their `Message-ID`, or [`parse::id`] if they were read, since
    /// another copy may be posted later.
    too_old: HashMap<u32, String>,
}

struct Copy {
    id: EmailId,
    seen: bool,
}

/// Counts how often something was done for the same email or post, to do it less
/// often if it doesn't help.
#[derive(Default)]
pub struct Repeats {
    count: u32,
    last: Option<Instant>,
}

impl Repeats {
    pub fn is_due(&self) -> bool {
        self.count < QUICK_TRIES
            || self.last.is_none_or(|last| last.elapsed() >= RETRY_DELAY)
    }

    pub fn add(&mut self) {
        if self.last.is_some_and(|last| last.elapsed() >= CALM_AFTER) {
            self.count = 0;
        }
        self.count += 1;
        self.last = Some(Instant::now());
    }
}

/// An email that has no message yet.
pub struct Pending {
    pub fingerprint: String,
    /// Where the copy is that this was read from, unless it is gone.
    pub place: Option<EmailPlace>,
    /// See [`RawEmail::start_hash`].
    pub start_hash: [u8; 32],
    pub received_at: OffsetDateTime,
    pub email: Email,
    /// Counted before each starts, since it may end with the connection. If that
    /// happens again and again, the email may be the cause, so it no longer
    /// holds up others.
    pub tries: Repeats,
    /// Whether the host refused it as invalid, which it would do again.
    pub is_refused: bool,
}

/// Where an email is.
#[derive(Default)]
pub struct Location<'a> {
    pub folders: HashSet<&'a str>,
    pub seen: bool,
}

/// What is known of a mailbox.
#[derive(Default)]
pub struct Mail {
    folders: HashMap<String, Copies>,
    /// By [`parse::fingerprint`], including those of further copies.
    ids: HashMap<String, EmailId>,
    pub pending: HashMap<EmailId, Pending>,
    /// How often emails were posted, since others may keep deleting them.
    pub posted: HashMap<EmailId, Repeats>,
    /// The last update of each post, and how often it was made, since others
    /// may keep undoing it.
    pub updated: HashMap<ServerThreadId, (PostState, Repeats)>,
    unreadable: HashMap<Place, Unreadable>,
    /// How long posted emails are in no folder already. Only the time between
    /// syncs counts, and it starts again with the bot.
    pub missing: HashMap<EmailId, Duration>,
    /// When the last sync started, unless something failed since.
    pub synced_at: Option<Instant>,
    /// Whether to read emails one by one, to find one that can't be read.
    is_careful: bool,
}

impl Mail {
    /// Find what changed in all folders since the last time, with new emails
    /// in `pending`. If this fails, nothing is taken for deleted.
    pub async fn sync(
        &mut self,
        connection: &mut Connection,
        folders: &[Folder],
        since: Date,
        authserv_id: Option<&str>,
        index: &Index,
    ) -> ImapResult<()> {
        let started_at = Instant::now();
        let is_listed =
            |name: &str| folders.iter().any(|folder| folder.name == name);
        self.folders.retain(|name, _| is_listed(name));
        self.unreadable.retain(|place, _| is_listed(&place.folder));
        for folder in folders {
            self.sync_folder(connection, folder, since, authserv_id, index)
                .await?;
        }
        self.is_careful = false;
        let found = self
            .folders
            .values()
            .flat_map(|copies| copies.by_uid.values())
            .map(|copy| &*copy.id)
            .collect::<HashSet<_>>();
        self.pending.retain(|id, _| found.contains(&**id));
        let missing = index.emails.keys().filter(|id| !found.contains(&***id));
        let before = self.synced_at.replace(started_at);
        let passed = before.map_or(Duration::ZERO, |it| started_at - it);
        self.missing = still_missing(&self.missing, missing, passed);
        Ok(())
    }

    /// Find what changed in a folder.
    pub async fn sync_folder(
        &mut self,
        connection: &mut Connection,
        folder: &Folder,
        since: Date,
        authserv_id: Option<&str>,
        index: &Index,
    ) -> ImapResult<()> {
        let folder_place = Place {
            folder: folder.name.clone(),
            email: None,
        };
        let (old_since, old_ids) = self.old_emails(index, since);
        let opened = connection.open_folder(folder, since, old_since).await;
        let found = match opened {
            Ok(found) => found,
            // Such as one that this user may only list. What is known of it
            // stays.
            Err(error)
                if error.is_refusal() && folder.kind != FolderKind::Inbox =>
            {
                self.leave_out(folder_place, &error);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        self.unreadable.remove(&folder_place);
        let validity = found.uid_validity;
        self.unreadable.retain(|place, _| {
            place.folder != folder.name
                || place.email.is_none_or(|(known, uid)| {
                    known == validity && found.uids.contains(&uid)
                })
        });
        let copies = self
            .folders
            .entry(folder.name.clone())
            .and_modify(|copies| {
                if copies.uid_validity != validity {
                    copies.by_uid.clear();
                    copies.too_old.clear();
                }
                copies.uid_validity = validity;
            })
            .or_insert_with(|| Copies {
                uid_validity: validity,
                by_uid: HashMap::new(),
                too_old: HashMap::new(),
            });
        copies.by_uid.retain(|uid, _| found.uids.contains(uid));
        copies
            .too_old
            .retain(|uid, id| found.old.contains(uid) && !old_ids.contains(id));
        for (uid, copy) in &mut copies.by_uid {
            copy.seen = !found.unseen.contains(uid);
        }

        let mut new = found
            .uids
            .iter()
            .copied()
            .filter(|uid| {
                !copies.by_uid.contains_key(uid)
                    && !copies.too_old.contains_key(uid)
                    && self
                        .unreadable
                        .get(&place(folder, validity, *uid))
                        .is_none_or(|it| it.retry_at <= Instant::now())
            })
            .collect::<Vec<_>>();
        new.sort_unstable();
        let (old, mut new) = new
            .into_iter()
            .partition::<Vec<_>, _>(|uid| found.old.contains(uid));
        for uids in old.chunks(BATCH) {
            let ids = match connection.header_ids(uids).await {
                Ok(ids) => HashMap::<_, _>::from_iter(ids),
                // The whole headers tell too
                Err(error) if error.is_refusal() => HashMap::new(),
                Err(error) => {
                    for uid in uids {
                        self.leave_out(place(folder, validity, *uid), &error);
                    }
                    return Err(error);
                }
            };
            for uid in uids {
                match (ids.get(uid), self.folders.get_mut(&folder.name)) {
                    (Some(id), Some(copies)) if !old_ids.contains(id) => {
                        copies.too_old.insert(*uid, id.clone());
                        self.unreadable.remove(&place(folder, validity, *uid));
                    }
                    _ => new.push(*uid),
                }
            }
        }
        let batch = if self.is_careful { 1 } else { BATCH };
        for uids in new.chunks(batch) {
            let headers = match connection.headers(uids).await {
                Ok(headers) => headers,
                Err(error) => {
                    // The next time, one by one to find which it is about
                    self.is_careful = true;
                    if let [uid] = uids {
                        self.leave_out(place(folder, validity, *uid), &error);
                        if error.is_refusal() {
                            continue;
                        }
                    }
                    return Err(error);
                }
            };
            // Unless they were just deleted
            for uid in uids {
                if !headers.iter().any(|it| it.uid == *uid) {
                    let error = Error::No("it isn't there".into()).into();
                    self.leave_out(place(folder, validity, *uid), &error);
                }
            }
            for headers in headers {
                let uid = headers.uid;
                let place = place(folder, validity, uid);
                let email_place = EmailPlace {
                    folder: folder.name.clone(),
                    uid_validity: validity,
                    uid,
                };
                match self
                    .identify(
                        connection,
                        headers,
                        email_place,
                        found.old.contains(&uid).then_some(&old_ids),
                        authserv_id,
                        index,
                    )
                    .await
                {
                    Ok(id) => {
                        self.unreadable.remove(&place);
                        let seen = !found.unseen.contains(&uid);
                        let Some(copies) = self.folders.get_mut(&folder.name)
                        else {
                            continue;
                        };
                        if found.old.contains(&uid)
                            && !index.emails.contains_key(&id)
                            && !self.pending.contains_key(&id)
                        {
                            copies.too_old.insert(uid, id);
                        } else {
                            copies.by_uid.insert(uid, Copy { id, seen });
                        }
                    }
                    Err(error) => {
                        self.leave_out(place, &error);
                        if !error.is_refusal() {
                            return Err(error);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Since when to look for emails that are posted or will be, and may have
    /// copies from before a date, and their IDs and `Message-ID`s. Those from
    /// before it may also be read by now.
    fn old_emails(
        &self,
        index: &Index,
        since: Date,
    ) -> (Option<Date>, HashSet<String>) {
        let posted = index
            .emails
            .iter()
            .map(|(id, it)| (id, it.received_at, &it.header_id));
        let pending = self
            .pending
            .iter()
            .map(|(id, it)| (id, it.received_at, &it.email.header_id));
        let mut first = None;
        let mut ids = HashSet::new();
        for (id, received_at, header_id) in posted.chain(pending) {
            let date = received_at.to_utc().date();
            if date < since.saturating_add(BETWEEN_COPIES) {
                first = Some(first.map_or(date, |it| date.min(it)));
                ids.insert(id.clone());
                ids.extend(header_id.clone());
            }
        }
        (first.map(|date| date.saturating_sub(BETWEEN_COPIES)), ids)
    }

    /// Find out which email a copy is of, and read it if it is new. With
    /// `old_ids`, it is too old to post, unless it is a copy of one that has one
    /// of these IDs.
    async fn identify(
        &mut self,
        connection: &mut Connection,
        headers: Headers,
        place: EmailPlace,
        old_ids: Option<&HashSet<String>>,
        authserv_id: Option<&str>,
        index: &Index,
    ) -> ImapResult<EmailId> {
        let fingerprint = parse::fingerprint(&headers.raw, headers.size);
        let fingerprint_text = parse::hex(&fingerprint);
        if let Some(id) = self
            .ids
            .get(&fingerprint_text)
            // Unless it was gone for a while, and has to be read again
            .filter(|id| {
                self.pending.contains_key(*id) || index.emails.contains_key(*id)
            })
            .or_else(|| index.find_by_fingerprint(&fingerprint_text))
        {
            return Ok(id.clone());
        }
        if let Some(old_ids) = old_ids {
            let header_id = parse::header_id(&headers.raw);
            if header_id.as_ref().is_none_or(|id| !old_ids.contains(id)) {
                return Ok(header_id.unwrap_or(fingerprint_text));
            }
        }
        let Some(raw) = connection.email(&headers).await? else {
            return Err(Error::No("no text or time".into()).into());
        };
        let start_hash = raw.start_hash();
        let RawEmail {
            received_at,
            raw,
            is_cut_off,
            ..
        } = raw;
        let authserv_id = authserv_id.map(String::from);
        // Large emails take a while, and a panic only fails this one
        let email = tokio::task::spawn_blocking(move || {
            parse::parse(&raw, is_cut_off, authserv_id.as_deref())
        })
        .await
        .map_err(|_| ImapError::unreadable("reading it failed"))?;
        let id = parse::id(&email, &fingerprint);
        let is_known =
            index.emails.contains_key(&id) || self.pending.contains_key(&id);
        if old_ids.is_some() && !is_known {
            return Ok(id);
        }
        self.ids.insert(fingerprint_text.clone(), id.clone());
        if !index.emails.contains_key(&id) {
            let mut pending = Pending {
                fingerprint: fingerprint_text,
                place: Some(place),
                start_hash,
                received_at,
                email,
                tries: Repeats::default(),
                is_refused: false,
            };
            match self.pending.entry(id.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(pending);
                }
                Entry::Occupied(mut entry) if entry.get().place.is_none() => {
                    pending.tries = std::mem::take(&mut entry.get_mut().tries);
                    entry.insert(pending);
                }
                Entry::Occupied(_) => {}
            }
        }
        Ok(id)
    }

    /// Read emails again that have no message any more, or that one was only
    /// thought to have.
    pub fn forget_unposted(&mut self, index: &Index) {
        let pending = &self.pending;
        let is_known = |id: &EmailId| {
            pending.contains_key(id) || index.emails.contains_key(id)
        };
        self.ids.retain(|_, id| is_known(id));
        for copies in self.folders.values_mut() {
            copies.by_uid.retain(|_, copy| is_known(&copy.id));
        }
        self.pending.retain(|id, _| !index.emails.contains_key(id));
    }

    /// Whether the copy that a pending email was read from was still there at the
    /// last sync.
    pub fn is_there(&self, pending: &Pending) -> bool {
        pending.place.as_ref().is_some_and(|place| {
            self.folders.get(&place.folder).is_some_and(|copies| {
                copies.uid_validity == place.uid_validity
                    && copies.by_uid.contains_key(&place.uid)
            })
        })
    }

    /// Read a pending email again, from wherever it is, since the copy that it
    /// was read from is gone.
    pub fn forget_places(&mut self, id: &EmailId) {
        self.ids.retain(|_, it| it != id);
        if let Some(pending) = self.pending.get_mut(id) {
            pending.place = None;
        }
        for copies in self.folders.values_mut() {
            copies.by_uid.retain(|_, copy| copy.id != *id);
        }
    }

    /// Where each email is.
    pub fn locations(&self) -> HashMap<&str, Location<'_>> {
        let mut locations = HashMap::<_, Location>::new();
        for (folder, copies) in &self.folders {
            for copy in copies.by_uid.values() {
                let location = locations.entry(&*copy.id).or_default();
                location.folders.insert(folder);
                location.seen |= copy.seen;
            }
        }
        locations
    }

    /// Leave out what can't be read, after trying it once more, since only the
    /// connection may have failed.
    fn leave_out(&mut self, place: Place, error: &ImapError) {
        log::warn!("Can't read {place}: {error}");
        let now = Instant::now();
        self.unreadable
            .entry(place)
            .and_modify(|it| it.retry_at = now + LEFT_OUT_FOR)
            .or_insert(Unreadable {
                since: now,
                retry_at: now,
            });
    }

    /// Whether a folder or an email can't be read. It may have emails that seem
    /// to be deleted.
    pub fn has_unreadable(&self) -> bool {
        !self.unreadable.is_empty()
    }

    /// The same, but not for longer than what can wait for it.
    pub fn may_miss_emails(&self) -> bool {
        self.unreadable
            .values()
            .any(|it| it.since.elapsed() < MAY_HAVE_EMAILS_FOR)
    }
}

/// How long emails are missing, given those that were at the last sync, those
/// that are now, and how much time passed.
fn still_missing<'a>(
    before: &HashMap<EmailId, Duration>,
    now: impl Iterator<Item = &'a EmailId>,
    passed: Duration,
) -> HashMap<EmailId, Duration> {
    now.map(|id| {
        let time = before.get(id).map_or(Duration::ZERO, |it| *it + passed);
        (id.clone(), time)
    })
    .collect()
}

fn place(folder: &Folder, uid_validity: u32, uid: u32) -> Place {
    Place {
        folder: folder.name.clone(),
        email: Some((uid_validity, uid)),
    }
}

impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some((_, uid)) = self.email {
            write!(f, "email {uid} in ")?;
        }
        write!(f, "folder {}", self.folder)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use time::macros::{date, format_description};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

    use super::*;

    const SINCE: Date = date!(2026 - 01 - 01);

    #[derive(Clone)]
    struct Stored {
        uid: u32,
        date: Date,
        seen: bool,
        headers: String,
    }

    /// A mailbox on a server of its own.
    #[derive(Default)]
    struct FakeMailbox {
        folders: Vec<(&'static str, Vec<Stored>)>,
        /// Ends the connection at commands with this.
        broken: Option<&'static str>,
        /// How many emails were read in full.
        read: usize,
    }

    impl FakeMailbox {
        fn folder(&mut self, name: &str) -> &mut Vec<Stored> {
            let mut folders = self.folders.iter_mut();
            &mut folders.find(|it| it.0 == name).unwrap().1
        }

        fn add(&mut self, folder: &str, date: Date, seen: bool, headers: &str) {
            let emails = self.folder(folder);
            emails.push(Stored {
                uid: emails.last().map_or(1, |it| it.uid + 1),
                date,
                seen,
                headers: format!("{headers}Subject: {headers:.20?}\r\n"),
            });
        }

        fn answer(&mut self, opened: &mut String, command: &str) -> String {
            let words = command.split_whitespace().collect::<Vec<_>>();
            match *words {
                ["CAPABILITY"] => "* CAPABILITY IMAP4rev1\r\n".into(),
                ["LIST", ..] => self
                    .folders
                    .iter()
                    .map(|(name, _)| format!("* LIST () \"/\" {name}\r\n"))
                    .collect(),
                ["EXAMINE", name] => {
                    *opened = name.trim_matches('"').into();
                    let count = self.folder(opened).len();
                    format!(
                        "* {count} EXISTS\r\n* OK [UIDVALIDITY 1] valid\r\n"
                    )
                }
                ["UID", "SEARCH", ref query @ ..] => {
                    let day = |word| {
                        let at = query.iter().position(|it| *it == word)?;
                        let format = format_description!(
                            "[day padding:none]-[month repr:short]-[year]"
                        );
                        Some(Date::parse(query[at + 1], format).unwrap())
                    };
                    let (start, end) = (day("SINCE"), day("BEFORE"));
                    let is_found = |it: &&Stored| {
                        start.is_none_or(|start| it.date >= start)
                            && end.is_none_or(|end| it.date < end)
                            && !(query.contains(&"UNSEEN") && it.seen)
                    };
                    let uids = self
                        .folder(opened)
                        .iter()
                        .filter(is_found)
                        .map(|it| format!(" {}", it.uid))
                        .collect::<String>();
                    format!("* SEARCH{uids}\r\n")
                }
                ["UID", "FETCH", set, ..] => {
                    let is_asked = |uid| {
                        set.split(',').any(|range| {
                            let (first, last) =
                                range.split_once(':').unwrap_or((range, range));
                            (first.parse().unwrap()..=last.parse().unwrap())
                                .contains(&uid)
                        })
                    };
                    let only_ids = command.contains("HEADER.FIELDS");
                    let is_whole = command.contains("BODY.PEEK[]");
                    let emails = self
                        .folder(opened)
                        .iter()
                        .filter(|it| is_asked(it.uid))
                        .cloned()
                        .collect::<Vec<_>>();
                    self.read += if is_whole { emails.len() } else { 0 };
                    emails
                        .iter()
                        .map(|it| {
                            let lines = it.headers.split_inclusive('\n');
                            let mut text = lines
                                .filter(|line| {
                                    !only_ids || line.starts_with("Message-ID")
                                })
                                .collect::<String>();
                            text.push_str("\r\n");
                            format!(
                                "* 1 FETCH (UID {} INTERNALDATE \"{} 12:00:00 \
                                 +0000\" RFC822.SIZE 9 BODY[] {{{}}}\r\n{text})\r\n",
                                it.uid,
                                crate::imap::search_date(it.date),
                                text.len()
                            )
                        })
                        .collect()
                }
                _ => String::new(),
            }
        }
    }

    async fn serve(
        mailbox: Arc<Mutex<FakeMailbox>>,
        stream: DuplexStream,
    ) -> std::io::Result<()> {
        let (read, mut write) = tokio::io::split(stream);
        let mut commands = BufReader::new(read).lines();
        let mut opened = String::new();
        write.write_all(b"* OK hi\r\n").await?;
        while let Some(command) = commands.next_line().await? {
            let (tag, command) = command.split_once(' ').unwrap();
            let answer = {
                let mut mailbox = mailbox.lock().unwrap();
                if mailbox.broken.is_some_and(|it| command.contains(it)) {
                    break;
                }
                mailbox.answer(&mut opened, command)
            };
            let answer = format!("{answer}{tag} OK done\r\n");
            write.write_all(answer.as_bytes()).await?;
        }
        Ok(())
    }

    async fn sync(
        mail: &mut Mail,
        mailbox: &Arc<Mutex<FakeMailbox>>,
        index: &Index,
    ) -> ImapResult<()> {
        let (ours, theirs) = tokio::io::duplex(4096);
        tokio::spawn(serve(mailbox.clone(), theirs));
        let mut connection = Connection::for_test(ours).await?;
        let account = crate::settings::AccountSettings::new(String::new());
        let folders = connection.folders(&account).await?;
        mail.sync(&mut connection, &folders, SINCE, None, index)
            .await
    }

    /// The folders that an email with a header is in, if it is pending.
    fn folders_of(mail: &Mail, header: &str) -> Option<Vec<String>> {
        let has_header = |pending: &Pending| {
            let subject = pending.email.subject.as_deref();
            subject.is_some_and(|it| it.contains(header))
        };
        let (id, _) = mail.pending.iter().find(|(_, it)| has_header(it))?;
        let locations = mail.locations();
        let location = locations.get(&**id)?;
        let mut folders = location
            .folders
            .iter()
            .map(|it| it.to_string())
            .collect::<Vec<_>>();
        folders.sort();
        Some(folders)
    }

    #[tokio::test]
    async fn copies_of_old_emails_are_found() {
        let mailbox = Arc::new(Mutex::new(FakeMailbox {
            // The bot has to go through the inbox first by itself
            folders: ["Archive", "INBOX", "Sent"].map(|it| (it, vec![])).into(),
            ..Default::default()
        }));
        let old = date!(2020 - 01 - 10);
        let change = |change: &dyn Fn(&mut FakeMailbox)| {
            change(&mut mailbox.lock().unwrap());
        };
        change(&|it| {
            it.add("INBOX", old, false, "Message-ID: <a@x>\r\n");
            it.folder("INBOX")[0]
                .headers
                .push_str("Received: way 1\r\n");
            it.add(
                "Sent",
                date!(2020 - 01 - 07),
                true,
                "Message-ID: <a@x>\r\n",
            );
            // Without an ID, and only posted later
            it.add("INBOX", old, true, "X-No: id\r\n");
            it.add("Archive", old, true, "X-No: id\r\n");
            for _ in 0..3 {
                it.add("Archive", old, true, "Message-ID: <other@x>\r\n");
            }
            it.add("Archive", old, false, "Message-ID: <unread@x>\r\n");
        });
        let index = Index::for_test([]);
        let mut mail = Mail::default();
        sync(&mut mail, &mailbox, &index).await.unwrap();
        assert_eq!(folders_of(&mail, "a@x").unwrap(), ["INBOX", "Sent"]);
        assert_eq!(mail.pending.len(), 1);
        sync(&mut mail, &mailbox, &index).await.unwrap();
        assert_eq!(mail.pending.len(), 1);
        assert_eq!(mailbox.lock().unwrap().read, 2);

        change(&|it| {
            it.folder("INBOX")[0].seen = true;
            it.folder("INBOX")[1].seen = false;
        });
        for _ in 0..2 {
            sync(&mut mail, &mailbox, &index).await.unwrap();
        }
        assert_eq!(folders_of(&mail, "a@x").unwrap(), ["INBOX", "Sent"]);
        assert_eq!(folders_of(&mail, "X-No").unwrap(), ["Archive", "INBOX"]);
        assert!(mail.locations().values().all(|it| it.seen));

        change(&|it| it.folder("INBOX").clear());
        sync(&mut mail, &mailbox, &index).await.unwrap();
        assert_eq!(folders_of(&mail, "a@x").unwrap(), ["Sent"]);
        assert_eq!(folders_of(&mail, "X-No").unwrap(), ["Archive"]);

        // They are still there once they are posted, also after a restart
        let index = Index::for_test(&mail.pending);
        let mut mail = Mail::default();
        sync(&mut mail, &mailbox, &index).await.unwrap();
        assert!(mail.missing.is_empty() && mail.pending.is_empty());
        assert!(!mail.has_unreadable());
        change(&|it| it.folder("Sent").clear());
        sync(&mut mail, &mailbox, &index).await.unwrap();
        assert_eq!(mail.missing.len(), 1);
    }

    #[tokio::test]
    async fn copies_on_both_sides_of_the_first_day_are_found() {
        let mailbox = Arc::new(Mutex::new(FakeMailbox {
            folders: ["INBOX", "Sent"].map(|it| (it, vec![])).into(),
            ..Default::default()
        }));
        {
            let mut mailbox = mailbox.lock().unwrap();
            let id = "Message-ID: <a@x>\r\n";
            mailbox.add("INBOX", date!(2026 - 01 - 02), false, id);
            mailbox.add("Sent", date!(2025 - 12 - 31), true, id);
        }
        let mut mail = Mail::default();
        sync(&mut mail, &mailbox, &Index::for_test([]))
            .await
            .unwrap();
        assert_eq!(folders_of(&mail, "a@x").unwrap(), ["INBOX", "Sent"]);
    }

    #[tokio::test]
    async fn unreadable_old_emails_dont_hold_up_others() {
        let mailbox = Arc::new(Mutex::new(FakeMailbox {
            folders: ["INBOX", "Archive"].map(|it| (it, vec![])).into(),
            broken: Some("HEADER.FIELDS"),
            ..Default::default()
        }));
        {
            let mut mailbox = mailbox.lock().unwrap();
            let id = |id| format!("Message-ID: <{id}@x>\r\n");
            let old = date!(2020 - 01 - 10);
            mailbox.add("INBOX", old, false, &id("old"));
            mailbox.add("Archive", old, true, &id("other"));
            mailbox.add("Archive", SINCE, true, &id("new"));
        }
        let index = Index::for_test([]);
        let mut mail = Mail::default();
        for _ in 0..2 {
            assert!(sync(&mut mail, &mailbox, &index).await.is_err());
        }
        sync(&mut mail, &mailbox, &index).await.unwrap();
        assert_eq!(mail.pending.len(), 2);
        // So nothing is deleted
        assert!(mail.has_unreadable());
    }

    #[test]
    fn missing_emails_that_come_back_start_again() {
        let mut missing = HashMap::new();
        for (passed, gone, times) in [
            (0, vec!["a", "b"], vec![("a", 0), ("b", 0)]),
            (1, vec!["a", "b", "c"], vec![("a", 1), ("b", 1), ("c", 0)]),
            (2, vec!["a"], vec![("a", 3)]),
            // The first sync after a failure
            (0, vec!["a", "b"], vec![("a", 3), ("b", 0)]),
        ] {
            let gone = gone.iter().map(|id| id.to_string()).collect::<Vec<_>>();
            let passed = Duration::from_secs(passed);
            missing = still_missing(&missing, gone.iter(), passed);
            let times = times
                .iter()
                .map(|(id, time)| (id.to_string(), Duration::from_secs(*time)));
            assert_eq!(missing, times.collect::<HashMap<_, _>>());
        }
    }

    #[test]
    fn repeats_slow_down() {
        let mut repeats = Repeats::default();
        let pass = |repeats: &mut Repeats, time| {
            repeats.last = Instant::now().checked_sub(time);
        };
        for _ in 0..QUICK_TRIES {
            assert!(repeats.is_due());
            repeats.add();
        }
        for _ in 0..5 {
            assert!(!repeats.is_due());
            pass(&mut repeats, RETRY_DELAY);
            assert!(repeats.is_due());
            repeats.add();
        }
        pass(&mut repeats, CALM_AFTER);
        repeats.add();
        assert!(repeats.is_due());
    }
}
