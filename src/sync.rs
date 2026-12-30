//! Finds which emails a mailbox has, and in which folders.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use async_imap::error::Error;
use time::{Date, OffsetDateTime};

use crate::{
    imap::{
        Connection, Folder, FolderKind, Headers, ImapError, ImapResult,
        RawEmail,
    },
    index::{EmailId, Index},
    parse::{self, Email},
};

/// How many emails' headers to read at once.
const BATCH: usize = 200;

/// How long to leave out an email that couldn't be read twice.
const LEFT_OUT_FOR: Duration = Duration::from_secs(60 * 60);
/// How long nothing is taken for deleted while something can't be read, since
/// it may have been moved there.
const BLOCKS_DELETING_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// How often to try to post an email, which takes about eight hours, until the
/// bot starts again.
const MAX_TRIES: u32 = 10;
/// How often in a row an email is tried before those after it if the connection
/// ends each time.
const TRIES_IN_ORDER: u32 = 3;
/// Doubled for each try.
const RETRY_DELAY: Duration = Duration::from_secs(30);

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
}

struct Copy {
    id: EmailId,
    seen: bool,
}

/// An email that has no message yet.
pub struct Pending {
    pub fingerprint: String,
    pub received_at: OffsetDateTime,
    pub email: Email,
    tries: u32,
    /// Posting it is left out until then.
    retry_at: Option<Instant>,
}

impl Pending {
    fn new(
        fingerprint: String,
        received_at: OffsetDateTime,
        email: Email,
    ) -> Self {
        Self {
            fingerprint,
            received_at,
            email,
            tries: 0,
            retry_at: None,
        }
    }

    /// Whether to try to post it now.
    pub fn is_due(&self) -> bool {
        !self.is_given_up()
            && self.retry_at.is_none_or(|time| time <= Instant::now())
    }

    pub fn is_given_up(&self) -> bool {
        self.tries >= MAX_TRIES
    }

    /// Count a try before it starts, since it may end with the connection. One
    /// that this happens to again and again may be the cause, so it no longer
    /// holds up others.
    pub fn start_try(&mut self) {
        self.tries += 1;
        if self.tries >= TRIES_IN_ORDER {
            self.postpone();
        }
    }

    /// Wait longer after each try.
    pub fn postpone(&mut self) {
        let delay = RETRY_DELAY * 2u32.pow(self.tries.min(MAX_TRIES));
        self.retry_at = Some(Instant::now() + delay);
    }

    /// Don't try again, since the host would refuse it again.
    pub fn give_up(&mut self) {
        self.tries = MAX_TRIES;
    }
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
    unreadable: HashMap<Place, Unreadable>,
    /// Whether to read emails one by one, to find one that can't be read.
    is_careful: bool,
}

impl Mail {
    /// Find what changed in all folders since the last time, with new emails
    /// in `pending`, returning when it started. If this fails, nothing is
    /// taken for deleted.
    pub async fn sync(
        &mut self,
        connection: &mut Connection,
        folders: &[Folder],
        since: Date,
        authserv_id: Option<&str>,
        index: &mut Index,
    ) -> ImapResult<Instant> {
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
        for (id, email) in &mut index.emails {
            if found.contains(&**id) {
                email.missing_since = None;
            } else {
                email.missing_since.get_or_insert(started_at);
            }
        }
        Ok(started_at)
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
        let found = match connection.open_folder(folder, since).await {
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
                }
                copies.uid_validity = validity;
            })
            .or_insert_with(|| Copies {
                uid_validity: validity,
                by_uid: HashMap::new(),
            });
        copies.by_uid.retain(|uid, _| found.uids.contains(uid));
        for (uid, copy) in &mut copies.by_uid {
            copy.seen = found.seen.contains(uid);
        }

        let mut new = found
            .uids
            .iter()
            .copied()
            .filter(|uid| {
                !copies.by_uid.contains_key(uid)
                    && self
                        .unreadable
                        .get(&place(folder, validity, *uid))
                        .is_none_or(|it| it.retry_at <= Instant::now())
            })
            .collect::<Vec<_>>();
        new.sort_unstable();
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
                match self
                    .identify(connection, headers, authserv_id, index)
                    .await
                {
                    Ok(id) => {
                        self.unreadable.remove(&place);
                        let seen = found.seen.contains(&uid);
                        if let Some(copies) = self.folders.get_mut(&folder.name)
                        {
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

    /// Find out which email a copy is of, and read it if it is new.
    async fn identify(
        &mut self,
        connection: &mut Connection,
        headers: Headers,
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
        let Some(raw) = connection.email(&headers).await? else {
            return Err(Error::No("no text or time".into()).into());
        };
        let RawEmail {
            received_at,
            raw,
            is_cut_off,
        } = raw;
        let authserv_id = authserv_id.map(String::from);
        // Large emails take a while, and a panic only fails this one
        let email = tokio::task::spawn_blocking(move || {
            parse::parse(&raw, is_cut_off, authserv_id.as_deref())
        })
        .await
        .map_err(|error| ImapError::from(Error::No(error.to_string())))?;
        let id = parse::hex(&parse::text_hash(&email, &fingerprint));
        self.ids.insert(fingerprint_text.clone(), id.clone());
        if !index.emails.contains_key(&id) {
            self.pending.entry(id.clone()).or_insert_with(|| {
                Pending::new(fingerprint_text, received_at, email)
            });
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

    /// Whether some emails may not be known since they, or a folder, can't be
    /// read. Such as one that seems to be deleted, but was moved there.
    pub fn may_miss_emails(&self) -> bool {
        self.unreadable
            .values()
            .any(|it| it.since.elapsed() < BLOCKS_DELETING_FOR)
    }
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
    use super::*;

    fn pending() -> Pending {
        let email = parse::parse(b"From: a@b.c\n\nHi", false, None);
        Pending::new("a".into(), OffsetDateTime::UNIX_EPOCH, email)
    }

    #[test]
    fn emails_are_not_tried_forever() {
        // One that a lost connection interrupts keeps its place at first
        let mut email = pending();
        for _ in 1..TRIES_IN_ORDER {
            email.start_try();
            assert!(email.is_due());
        }
        email.start_try();
        assert!(!email.is_due() && !email.is_given_up());

        let mut email = pending();
        for _ in 0..MAX_TRIES {
            assert!(email.is_due());
            email.start_try();
            email.postpone();
            assert!(!email.is_due());
            email.retry_at = Some(Instant::now());
        }
        assert!(email.is_given_up() && !email.is_due());

        let mut email = pending();
        email.start_try();
        email.give_up();
        assert!(!email.is_due());
    }
}
