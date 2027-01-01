//! The logins of the bot, which are only on its machine and never go to
//! Runelink. Everything else is in [`crate::settings`].

use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{self, Read, Write},
    path::PathBuf,
};

use runelink_types::{Host, ServerRef};
use serde::{Deserialize, Serialize};

/// Another place for the file than in the home folder.
const PATH_VARIABLE: &str = "RUNELINK_EMAIL_BOT_CREDENTIALS";
pub const DEFAULT_PORT: u16 = 993;
const INSECURE: &str = "insecure only works for this machine";

/// A password or token, which is only written to the file with the others.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// The Runelink user that the bot is, and where it works.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// Its home host.
    pub host: Host,
    pub token: Secret,
    /// Connect without TLS, which only works for this machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insecure: bool,
    /// The server that it works in. This isn't for anyone in Runelink to say,
    /// since they could have emails posted in a server of theirs.
    pub server: ServerRef,
}

/// How to connect to a mail server. It is kept along with the password, since
/// admins of the server could otherwise have that sent to a mail server of
/// theirs.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub username: String,
    pub password: Secret,
    /// Connect without TLS, which only works for this machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insecure: bool,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Logins {
    bot: Option<Account>,
    /// By their address.
    #[serde(default)]
    mailboxes: BTreeMap<String, Login>,
}

/// The file with all logins, which is read anew each time.
#[derive(Clone, Debug)]
pub struct Credentials(PathBuf);

impl Credentials {
    pub fn find() -> Result<Self, String> {
        let in_home = || {
            let home = std::env::home_dir()?;
            Some(home.join(".config/runelink-email-bot/credentials.toml"))
        };
        std::env::var_os(PATH_VARIABLE)
            .map(PathBuf::from)
            .or_else(in_home)
            .map(Self)
            .ok_or_else(|| {
                format!("there is no home folder. Set {PATH_VARIABLE}")
            })
    }

    /// Fail if the file is there and can't be read.
    pub fn check(&self) -> Result<(), String> {
        self.read().map(drop)
    }

    /// Who the bot is, if that is set yet.
    pub fn bot(&self) -> Result<Option<Account>, String> {
        let bot = self.read()?.bot;
        if let Some(bot) = &bot
            && bot.insecure
            && !is_this_machine(host_name(&bot.host))
        {
            return Err(INSECURE.into());
        }
        Ok(bot)
    }

    /// The login of a mailbox, if it has one yet.
    pub fn mailbox(&self, address: &str) -> Result<Option<Login>, String> {
        let login = self.read()?.mailboxes.remove(address);
        if let Some(login) = &login
            && login.insecure
            && !is_this_machine(&login.host)
        {
            return Err(INSECURE.into());
        }
        Ok(login)
    }

    pub fn save_bot(&self, bot: Account) -> Result<(), String> {
        let mut logins = self.read()?;
        logins.bot = Some(bot);
        self.write(&logins)
    }

    pub fn save_mailbox(
        &self,
        address: &str,
        login: Login,
    ) -> Result<(), String> {
        let mut logins = self.read()?;
        logins.mailboxes.insert(address.into(), login);
        self.write(&logins)
    }

    fn read(&self) -> Result<Logins, String> {
        let exists = self.0.try_exists();
        if !exists.map_err(|error| format!("can't read {self}: {error}"))? {
            return Ok(Logins::default());
        }
        let text =
            read_secret(&self.0).map_err(|error| format!("{self}: {error}"))?;
        toml::from_str(&text)
            .map_err(|error| format!("{self}: {}", describe(&error, &text)))
    }

    fn write(&self, logins: &Logins) -> Result<(), String> {
        self.replace(logins)
            .map_err(|error| format!("can't write {self}: {error}"))
    }

    /// Replace the file at once, so that it is never half written.
    fn replace(&self, logins: &Logins) -> io::Result<()> {
        let text = toml::to_string(logins).map_err(io::Error::other)?;
        if let Some(folder) = self.0.parent() {
            fs::create_dir_all(folder)?;
        }
        let new = self.0.with_extension("toml.new");
        // One that is left over may be readable by others
        match fs::remove_file(&new) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(error);
            }
            _ => {}
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&new)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(new, &self.0)
    }
}

impl fmt::Display for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

/// Say what is wrong with the file without showing any values, since someone may
/// have put a password in the wrong place.
fn describe(error: &toml::de::Error, text: &str) -> String {
    let start = error.span().map_or(0, |span| span.start);
    let line = text.bytes().take(start).filter(|b| *b == b'\n').count() + 1;
    let message = error.message();
    let has_only_names = ["unknown field", "missing field", "duplicate"]
        .iter()
        .any(|known| message.starts_with(known));
    if has_only_names {
        format!("line {line}: {message}")
    } else {
        format!("line {line} can't be read, or has the wrong kind of value")
    }
}

/// The IMAP server and the `authserv_id` of an address, if its mail provider is
/// known.
pub fn provider(address: &str) -> Option<(&'static str, Option<&'static str>)> {
    match address.rsplit_once('@')?.1 {
        "gmail.com" | "googlemail.com" => {
            Some(("imap.gmail.com", Some("mx.google.com")))
        }
        "icloud.com" | "me.com" | "mac.com" => Some(("imap.mail.me.com", None)),
        "yahoo.com" => Some(("imap.mail.yahoo.com", None)),
        "fastmail.com" | "fastmail.fm" => Some(("imap.fastmail.com", None)),
        _ => None,
    }
}

fn read_secret(path: &std::path::Path) -> Result<String, String> {
    let describe = |error| format!("can't read this file: {error}");
    let mut file = fs::File::open(path).map_err(describe)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata().map_err(describe)?.permissions().mode();
        // A group can be meant to, as with secrets that systemd passes on
        if mode & 0o007 != 0 {
            return Err("every user can access this file. Use chmod 600".into());
        }
    }
    let mut secret = String::new();
    file.read_to_string(&mut secret).map_err(describe)?;
    Ok(secret)
}

fn host_name(host: &Host) -> &str {
    let host = host.as_str();
    match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    }
}

fn is_this_machine(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn logins_are_kept_where_only_the_bot_can_read_them() {
        let name = format!("runelink-email-bot-test-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let credentials = Credentials(dir.join("new/credentials.toml"));
        let bot = |host: &str, insecure| Account {
            host: Host::parse(host).unwrap(),
            token: Secret::new("hunter2".into()),
            insecure,
            server: "00000000-0000-4000-8000-000000000001@example.com"
                .parse()
                .unwrap(),
        };
        let login = |host: &str, insecure| Login {
            host: host.into(),
            port: 993,
            username: "a".into(),
            password: Secret::new("hunter\"2".into()),
            insecure,
        };
        assert_eq!(credentials.bot(), Ok(None));
        assert_eq!(credentials.mailbox("a@b.c"), Ok(None));
        for (address, login) in [
            ("a@b.c", login("b.c", false)),
            ("d@b.c", login("b.c", true)),
            ("e@b.c", login("localhost", true)),
        ] {
            credentials.save_mailbox(address, login).unwrap();
        }
        let refused = |error: Result<(), String>| {
            assert!(error.unwrap_err().contains("insecure"));
        };
        refused(credentials.mailbox("d@b.c").map(drop));
        credentials.save_bot(bot("example.com", true)).unwrap();
        refused(credentials.bot().map(drop));
        for bot in [bot("localhost:7000", true), bot("example.com", false)] {
            credentials.save_bot(bot.clone()).unwrap();
            assert!(!format!("{bot:?}").contains("hunter2"));
            assert_eq!(credentials.bot(), Ok(Some(bot)));
        }
        let saved = credentials.mailbox("a@b.c");
        assert_eq!(saved, Ok(Some(login("b.c", false))));
        assert!(credentials.mailbox("e@b.c").unwrap().is_some());

        let set_mode = |mode| {
            let permissions = fs::Permissions::from_mode(mode);
            fs::set_permissions(&credentials.0, permissions).unwrap();
        };
        let mode = fs::metadata(&credentials.0).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        set_mode(0o640);
        assert!(credentials.bot().is_ok());
        set_mode(0o644);
        assert!(credentials.bot().unwrap_err().contains("chmod"));
        set_mode(0o600);
        for (text, expected) in [
            ("[bot]\ntoken = 'hunter2", "line 2"),
            ("[bot]\nhost = 'hunter2/'", "line 2"),
            ("[bot]\npassword = 'hunter2'", "line 2: unknown field"),
            ("[mailboxes.'a@b.c']\nport = 'hunter2'", "line 2"),
        ] {
            fs::write(&credentials.0, text).unwrap();
            let error = credentials.bot().unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
