//! Asks for the logins of the bot, and saves those that work on its machine.

use std::io::{self, IsTerminal, Write};

use clap::{Args, builder::FalseyValueParser};
use runelink_types::{Host as HostName, ServerRef};

use crate::{
    credentials::{
        Account, Credentials, DEFAULT_PORT, Login, Secret, provider,
    },
    discovery::{self, MailServer},
    host::Host,
    imap::Connection,
    settings::clean_address,
};

/// Flags that sign the bot in, which don't mix with those of a mailbox.
const BOT_FLAGS: [&str; 3] = ["server", "host", "token_stdin"];

/// What isn't given here is asked for on a terminal.
#[derive(Args, Default)]
pub struct LoginArgs {
    /// The mailbox to log in to. Without one, this signs the bot in to Runelink
    pub address: Option<String>,
    /// The mail server, instead of looking for it. The port is 993 by default
    #[arg(
        long,
        value_name = "HOST[:PORT]",
        requires = "address",
        conflicts_with_all = BOT_FLAGS
    )]
    imap_server: Option<String>,
    /// The username at the mail server, if it isn't the address
    #[arg(long, requires = "address", conflicts_with_all = BOT_FLAGS)]
    username: Option<String>,
    /// Read the password from the first line of stdin
    #[arg(long, requires = "address", conflicts_with_all = BOT_FLAGS)]
    password_stdin: bool,
    /// The bot's server
    #[arg(long, value_name = "ID@HOST", conflicts_with = "address")]
    server: Option<String>,
    /// The host of the bot's account, if it isn't the one of its server
    #[arg(long, conflicts_with = "address")]
    host: Option<String>,
    /// Read the bot's API token from the first line of stdin
    #[arg(long, conflicts_with = "address")]
    token_stdin: bool,
    /// Fail instead of asking for what is missing, as without a terminal
    #[arg(
        long,
        env = "RUNE_NON_INTERACTIVE",
        value_parser = FalseyValueParser::new()
    )]
    non_interactive: bool,
}

pub async fn log_in(args: LoginArgs) -> Result<(), String> {
    match &args.address {
        Some(address) => log_in_mailbox(&args, address).await,
        None => log_in_bot(&args).await,
    }
}

/// Save who the bot is, and where it works.
async fn log_in_bot(args: &LoginArgs) -> Result<(), String> {
    let credentials = Credentials::find()?;
    let before = credentials.bot()?;
    let server = match &args.server {
        Some(server) => server.clone(),
        None => args.ask("The bot's server, as <id>@<host>", "--server")?,
    };
    let server = server
        .parse::<ServerRef>()
        .map_err(|_| "that isn't the ID and host of a server")?;
    let host = match &args.host {
        Some(host) => host.clone(),
        None if args.server.is_some() => String::new(),
        None => args.ask(
            &format!("Host of the bot's account, if it isn't {}", server.host),
            "--host",
        )?,
    };
    let host = match &*host {
        "" => server.host.clone(),
        host => HostName::parse(host).map_err(|_| "that isn't a host")?,
    };
    let token = args.ask_secret(
        "API token of the bot's account",
        "--token-stdin",
        args.token_stdin,
    )?;
    let account = Account {
        host,
        token,
        insecure: false,
        server,
    };
    println!("Connecting to {}", account.host);
    let check = async {
        let (host, _) = Host::sign_in(&account).await?;
        host.admin_server(&account.server).await.map(|it| it.server)
    };
    let server = check.await.map_err(not_saved)?;
    if before.is_some_and(|it| it.server != account.server) {
        println!(
            "This is another server than before. Its admins can have the bot \
             post the emails of every mailbox that is in {credentials}, so \
             remove those that they shouldn't see"
        );
    }
    credentials.save_bot(account)?;
    println!(
        "It works in {}. Saved in {credentials}. Start the bot, again if it \
         already runs",
        server.title
    );
    Ok(())
}

/// Save how to log in to a mailbox. The bot finds that by itself if it runs.
async fn log_in_mailbox(args: &LoginArgs, address: &str) -> Result<(), String> {
    let address = clean_address(address)?;
    let credentials = Credentials::find()?;
    credentials.check()?;
    let server = args.mail_server(&address).await?;
    let login = Login {
        host: server.host,
        port: server.port,
        username: server.username,
        password: args.ask_secret(
            "Password, or app password",
            "--password-stdin",
            args.password_stdin,
        )?,
        insecure: false,
    };
    println!("Connecting to {}", login.host);
    Connection::open(&login, false).await.map_err(not_saved)?;
    credentials.save_mailbox(&address, login)?;
    println!("It works. Saved in {credentials}");
    Ok(())
}

impl LoginArgs {
    async fn mail_server(&self, address: &str) -> Result<MailServer, String> {
        let server = |host: &str, port| MailServer {
            host: host.into(),
            port,
            username: self.username.clone().unwrap_or(address.into()),
        };
        if let Some(name) = &self.imap_server {
            let (host, port) = split_port(name)?;
            return Ok(server(host, port));
        }
        if let Some((host, _)) = provider(address) {
            return Ok(server(host, DEFAULT_PORT));
        }
        if let Some(server) = self.find_server(address).await? {
            return Ok(server);
        }
        let name =
            self.ask("IMAP server, such as imap.example.com", "--imap-server")?;
        let (host, port) = split_port(&name)?;
        let mut server = server(host, port);
        if self.username.is_none() {
            let question = format!("Username, if it isn't {address}");
            let username = self.ask(&question, "--username")?;
            if !username.is_empty() {
                server.username = username;
            }
        }
        Ok(server)
    }

    /// Look for the mail server of an address, and ask whether it is the right
    /// one. The answers can be forged, and the password goes there.
    async fn find_server(
        &self,
        address: &str,
    ) -> Result<Option<MailServer>, String> {
        println!("Looking for the mail server of {address}");
        let Some(mut server) = discovery::find(address).await else {
            println!("Found nothing");
            return Ok(None);
        };
        if let Some(username) = &self.username {
            server.username = username.clone();
        }
        let MailServer {
            host,
            port,
            username,
        } = &server;
        let found = format!("Found the username {username} at {host}:{port}");
        if !self.can_ask() {
            // No command to copy has the username, since it can be forged to be
            // one itself
            return Err(format!(
                "{found}. If the password should go there, run this again with \
                 `--imap-server {host}:{port}`, and with `--username` if that \
                 isn't the address"
            ));
        }
        println!("{found}");
        let question = "Should the password go there? [y/N]";
        let answer = self.ask(question, "--imap-server")?.to_lowercase();
        Ok(matches!(&*answer, "y" | "yes").then_some(server))
    }

    /// Whether someone is there to answer. Answers from elsewhere would be to
    /// the wrong questions, since those depend on what is found.
    fn can_ask(&self) -> bool {
        !self.non_interactive && io::stdin().is_terminal()
    }

    /// Ask for what this flag would have given.
    fn ask(&self, question: &str, flag: &str) -> Result<String, String> {
        if !self.can_ask() {
            return Err(format!("`{flag}` is missing"));
        }
        print!("{question}: ");
        let _ = io::stdout().flush();
        read_answer()
    }

    /// Ask without showing what is typed, or read it from stdin with this flag.
    fn ask_secret(
        &self,
        question: &str,
        flag: &str,
        from_stdin: bool,
    ) -> Result<Secret, String> {
        let secret = if !from_stdin {
            if !self.can_ask() {
                return Err(format!("`{flag}` is missing"));
            }
            rpassword::prompt_password(format!("{question}: "))
                .map_err(|error| format!("can't read the answer: {error}"))?
        } else if io::stdin().is_terminal() {
            return Err(format!("`{flag}` needs the value piped to stdin"));
        } else {
            read_answer()?
        };
        match secret.trim() {
            "" => Err("the password or token is empty".into()),
            secret => Ok(Secret::new(secret.into())),
        }
    }
}

/// The host and port of a mail server.
fn split_port(server: &str) -> Result<(&str, u16), String> {
    Ok(match server.split_once(':') {
        Some((host, port)) => {
            (host, port.parse().map_err(|_| "that isn't a port")?)
        }
        None => (server, DEFAULT_PORT),
    })
}

fn read_answer() -> Result<String, String> {
    let mut answer = String::new();
    let length = io::stdin()
        .read_line(&mut answer)
        .map_err(|error| format!("can't read the answer: {error}"))?;
    // An empty line is an answer, but the end of the input isn't
    if length == 0 {
        return Err("there is no answer".into());
    }
    Ok(answer.trim().into())
}

fn not_saved(error: impl std::fmt::Display) -> String {
    format!("{error}. Nothing was saved")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn flags_give_the_mail_server() {
        let args = |server: Option<&str>, username: Option<&str>| LoginArgs {
            imap_server: server.map(Into::into),
            username: username.map(Into::into),
            non_interactive: true,
            ..Default::default()
        };
        for (args, host, port, username) in [
            (args(None, None), "imap.gmail.com", 993, "a@gmail.com"),
            (args(None, Some("b")), "imap.gmail.com", 993, "b"),
            (args(Some("c.d"), None), "c.d", 993, "a@gmail.com"),
            (args(Some("c.d:1993"), Some("b")), "c.d", 1993, "b"),
        ] {
            let server = args.mail_server("a@gmail.com").await.unwrap();
            assert_eq!((&*server.host, server.port), (host, port));
            assert_eq!(server.username, username);
        }
    }
}
