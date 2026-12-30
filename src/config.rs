//! The settings, which are read from a file when the bot starts.

use std::{
    collections::HashSet,
    fmt, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use runelink_types::{Host, ServerRef};
use serde::Deserialize;

const DEFAULT_HISTORY_DAYS: u16 = 90;
const DEFAULT_SYNC_INTERVAL: u64 = 60;
const MIN_SYNC_INTERVAL: u64 = 5;

/// A password or token, which is never shown.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug)]
pub struct Config {
    pub account: Account,
    pub mailboxes: Vec<MailboxConfig>,
}

/// The user that the bot is.
#[derive(Clone, Debug)]
pub struct Account {
    /// Its home host.
    pub host: Host,
    pub token: Secret,
    pub insecure: bool,
}

/// A mailbox to sync, with everything that the settings leave out.
#[derive(Clone, Debug)]
pub struct MailboxConfig {
    pub address: String,
    /// The server that has its forum.
    pub server_ref: ServerRef,
    pub history_days: u16,
    pub authserv_id: Option<String>,
    pub folders: FolderNames,
    pub imap: Login,
    /// How often to look for changes in all folders.
    pub sync_interval: Duration,
}

/// What folders are for, if the mail provider doesn't say so and their names
/// aren't English.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FolderNames {
    pub sent: Option<String>,
    pub drafts: Option<String>,
    /// Not synced, and neither are the folders in them.
    pub excluded: Vec<String>,
}

/// How to connect to a mail server.
#[derive(Clone, Debug)]
pub struct Login {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Secret,
    pub insecure: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    host: String,
    token_file: Option<PathBuf>,
    token_env: Option<String>,
    #[serde(default)]
    insecure: bool,
    sync_interval_seconds: Option<u64>,
    mailboxes: Vec<FileMailbox>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileMailbox {
    address: String,
    server: String,
    password_file: Option<PathBuf>,
    password_env: Option<String>,
    history_days: Option<u16>,
    authserv_id: Option<String>,
    #[serde(default)]
    folders: FolderNames,
    /// Needed unless the provider is known.
    imap: Option<FileLogin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileLogin {
    host: String,
    port: Option<u16>,
    /// The mailbox's address by default.
    username: Option<String>,
    /// Connect without TLS, which only works for this machine.
    #[serde(default)]
    insecure: bool,
}

/// Read the settings, or say what is wrong with them.
pub fn read(path: &Path) -> Result<Config, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("can't read {}: {error}", path.display()))?;
    let dir = path.parent().unwrap_or(Path::new(""));
    parse(&text, dir)
        .map_err(|error| format!("{} is wrong: {error}", path.display()))
}

/// Paths in the settings are relative to `dir`.
fn parse(text: &str, dir: &Path) -> Result<Config, String> {
    // The whole error would show lines of the file, which may have a password
    // that someone put there
    let file = toml::from_str::<FileConfig>(text)
        .map_err(|error| error.message().to_string())?;
    let host =
        Host::parse(&file.host).map_err(|_| "host isn't a Runelink host")?;
    if file.insecure && !is_this_machine(host_name(&host)) {
        return Err("insecure only works for this machine".into());
    }
    let account = Account {
        host,
        token: secret("token", file.token_file, file.token_env, dir)?,
        insecure: file.insecure,
    };
    let sync_interval = file
        .sync_interval_seconds
        .unwrap_or(DEFAULT_SYNC_INTERVAL)
        .max(MIN_SYNC_INTERVAL);
    let mut known = HashSet::new();
    let mailboxes = file
        .mailboxes
        .into_iter()
        .map(|mailbox| {
            let address = mailbox.address.trim().to_lowercase();
            if !known.insert(address.clone()) {
                // It would be synced twice
                return Err(format!("{address} is listed twice"));
            }
            mailbox
                .config(
                    address.clone(),
                    Duration::from_secs(sync_interval),
                    dir,
                )
                .map_err(|error| format!("{address}: {error}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if mailboxes.is_empty() {
        return Err("it has no mailboxes".into());
    }
    Ok(Config { account, mailboxes })
}

impl FileMailbox {
    fn config(
        self,
        address: String,
        sync_interval: Duration,
        dir: &Path,
    ) -> Result<MailboxConfig, String> {
        let domain = match address.split_once('@') {
            Some((name, domain)) if !name.is_empty() => domain,
            _ => return Err("this isn't an email address".into()),
        };
        let provider = provider(domain);
        let imap = match (self.imap, provider) {
            (Some(imap), _) => imap,
            (None, Some((host, _))) => FileLogin {
                host: host.into(),
                port: None,
                username: None,
                insecure: false,
            },
            (None, None) => {
                return Err(
                    "imap is needed, with the host of the mail server".into()
                );
            }
        };
        if imap.insecure && !is_this_machine(&imap.host) {
            return Err("insecure only works for this machine".into());
        }
        let authserv_id = self
            .authserv_id
            .or(provider.and_then(|(_, id)| id.map(Into::into)));
        if authserv_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.contains(char::is_whitespace))
        {
            return Err("authserv_id must be a name".into());
        }
        Ok(MailboxConfig {
            server_ref: self
                .server
                .parse()
                .map_err(|error| format!("server: {error}"))?,
            history_days: self.history_days.unwrap_or(DEFAULT_HISTORY_DAYS),
            authserv_id,
            folders: self.folders,
            imap: Login {
                host: imap.host,
                port: imap.port.unwrap_or(993),
                username: imap.username.unwrap_or(address.clone()),
                password: secret(
                    "password",
                    self.password_file,
                    self.password_env,
                    dir,
                )?,
                insecure: imap.insecure,
            },
            address,
            sync_interval,
        })
    }
}

/// The IMAP server and the `authserv_id` of a known mail provider.
fn provider(domain: &str) -> Option<(&'static str, Option<&'static str>)> {
    match domain {
        "gmail.com" | "googlemail.com" => {
            Some(("imap.gmail.com", Some("mx.google.com")))
        }
        "icloud.com" | "me.com" | "mac.com" => Some(("imap.mail.me.com", None)),
        "yahoo.com" => Some(("imap.mail.yahoo.com", None)),
        "fastmail.com" | "fastmail.fm" => Some(("imap.fastmail.com", None)),
        _ => None,
    }
}

/// Read a secret from the file or environment variable that the settings name.
fn secret(
    name: &str,
    file: Option<PathBuf>,
    env: Option<String>,
    dir: &Path,
) -> Result<Secret, String> {
    let value = match (file, env) {
        (Some(file), None) => {
            let path = dir.join(file);
            warn_if_shared(&path);
            fs::read_to_string(&path).map_err(|error| {
                format!("{name}_file: can't read {}: {error}", path.display())
            })?
        }
        (None, Some(env)) => std::env::var(&env)
            .map_err(|_| format!("{name}_env: {env} isn't set"))?,
        _ => return Err(format!("set either {name}_file or {name}_env")),
    };
    let value = value.trim_end_matches(['\r', '\n']);
    if value.is_empty() {
        return Err(format!("the {name} is empty"));
    }
    Ok(Secret(value.into()))
}

fn warn_if_shared(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(path)
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o077 != 0)
        {
            log::warn!(
                "Other users of this machine may read {}. Use chmod 600",
                path.display()
            );
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "00000000-0000-4000-8000-000000000001@example.com";

    /// Settings whose secrets are in an environment variable that tests have.
    fn parse_with(top: &str, mailboxes: &str) -> Result<Config, String> {
        parse(
            &format!(
                "host = \"example.com\"\ntoken_env = \"PATH\"\n{top}\n{}",
                mailboxes.replace(
                    "SECRET",
                    &format!("server = \"{SERVER}\"\npassword_env = \"PATH\"")
                )
            ),
            Path::new(""),
        )
    }

    #[test]
    fn known_providers_need_only_an_address() {
        let config =
            parse_with("", "[[mailboxes]]\naddress = \"Me@Gmail.com\"\nSECRET")
                .unwrap();
        let mailbox = &config.mailboxes[0];
        assert_eq!(mailbox.address, "me@gmail.com");
        assert_eq!(mailbox.imap.host, "imap.gmail.com");
        assert_eq!(mailbox.imap.username, "me@gmail.com");
        assert_eq!(mailbox.authserv_id.as_deref(), Some("mx.google.com"));
        // Not even in debug format
        let path = std::env::var("PATH").unwrap();
        assert!(!format!("{config:?}").contains(&path));
    }

    #[test]
    fn unsafe_or_unclear_settings_are_refused() {
        let mailbox = "[[mailboxes]]\naddress = \"a@b.c\"\nSECRET\n";
        for (top, mailboxes, expected) in [
            ("insecure = true", mailbox.into(), "insecure only"),
            ("", mailbox.into(), "imap is needed"),
            (
                "",
                format!("{mailbox}imap = {{host = \"b.c\", insecure = true}}"),
                "insecure only",
            ),
            (
                "",
                format!("{mailbox}imap = {{host = \"b.c\"}}\n").repeat(2),
                "listed twice",
            ),
            ("", format!("{mailbox}password = \"x\""), "unknown field"),
            (
                "",
                format!(
                    "{mailbox}password_file = \"x\"\nimap = {{host = \"b.c\"}}"
                ),
                "either",
            ),
        ] {
            let error = parse_with(top, &mailboxes).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn errors_leave_out_the_text_of_the_file() {
        let error = parse_with("password = \"hunter2", "").unwrap_err();
        assert!(!error.contains("hunter2"), "{error}");
    }
}
