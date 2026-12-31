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
    /// Whether someone said that a loss of many emails is right.
    pub is_loss_confirmed: bool,
    /// Whether to read emails one by one, to find one that can't be read.
    is_careful: bool,
}

impl Mail {
    pub fn new(is_loss_confirmed: bool) -> Self {
        Self {
            is_loss_confirmed,
            ..Default::default()
        }
    }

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
                        authserv_id,
                        index,
                    )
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
        place: EmailPlace,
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
    use super::*;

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
