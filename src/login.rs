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
    imap::{Connection, ImapError},
    microsoft::{self, Microsoft, sign_in_command},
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
    /// Sign in at Microsoft in a browser, such as for an address at work or
    /// school. Most are recognized without this
    #[arg(
        long,
        requires = "address",
        conflicts_with_all = ["imap_server", "password_stdin"],
        conflicts_with_all = BOT_FLAGS
    )]
    microsoft: bool,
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
    if server.host.eq_ignore_ascii_case(microsoft::MAIL_SERVER) {
        if args.password_stdin {
            return Err(
                "Microsoft takes no passwords from mail apps. Run this \
                        again without `--password-stdin`"
                    .into(),
            );
        }
        let login = Login {
            host: microsoft::MAIL_SERVER.into(),
            port: DEFAULT_PORT,
            username: server.username.trim().to_lowercase(),
            password: None,
            refresh_token: None,
            insecure: false,
        };
        let microsoft = Microsoft::new()?;
        return sign_in(&credentials, &microsoft, &address, login).await;
    }
    let password = args.ask_secret(
        "Password, or app password",
        "--password-stdin",
        args.password_stdin,
    )?;
    let login = Login {
        host: server.host,
        port: server.port,
        username: server.username,
        password: Some(password.clone()),
        refresh_token: None,
        insecure: false,
    };
    println!("Connecting to {}", login.host);
    Connection::open(&login, &password, false)
        .await
        .map_err(not_saved)?;
    credentials.save_mailbox(&address, login)?;
    println!("It works. Saved in {credentials}");
    Ok(())
}

/// Have someone sign in to a mailbox at Microsoft. This asks nothing, so that
/// an agent can run it and pass on what it prints.
async fn sign_in(
    credentials: &Credentials,
    microsoft: &Microsoft,
    address: &str,
    mut login: Login,
) -> Result<(), String> {
    let code = microsoft.start_sign_in().await.map_err(not_saved)?;
    println!(
        "Sign in to the account of {} in any browser:\n\
         URL: {}\n\
         Code: {}\n\
         Outlook.com accounts also need IMAP turned on, under Settings > Mail > \
         Forwarding and IMAP\n\
         If the page shows an error, stop this, and pass the error on. At work \
         or school, the IT may have to allow it\n\
         Waiting for the sign-in. The code works for {} minutes",
        login.username,
        code.verification_uri,
        code.user_code,
        code.expires_in / 60
    );
    let _ = io::stdout().flush();
    let signed_in = microsoft.finish_sign_in(&code).await.map_err(not_saved)?;
    let name = signed_in.username.to_lowercase();
    let is_other = name != login.username;
    let other_name = || {
        format!(
            "You signed in as {name}. If that is the wrong account, run this \
             again and use {}. If it is another name of the right one, run {}",
            login.username,
            sign_in_command(address, &name)
        )
    };
    // At work or school, people often sign in with another name than their
    // address, and the mail server checks whether the mailbox is theirs. It
    // isn't documented that it does so for personal accounts, so it may open
    // theirs instead.
    if is_other && signed_in.is_personal {
        return Err(not_saved(other_name()));
    }
    login.refresh_token = Some(signed_in.refresh_token);
    let opened = Connection::open(&login, &signed_in.access_token, false).await;
    opened.map_err(|error| match error {
        ImapError::Login(_) if is_other => {
            not_saved(format!("{error}. {}", other_name()))
        }
        error => not_saved(error),
    })?;
    credentials.save_mailbox(address, login)?;
    // Whoever passed on the code may have stopped reading, which isn't a failure
    let _ = writeln!(
        io::stdout(),
        "Signed in as {name}. It works. Saved in {credentials}"
    );
    Ok(())
}

impl LoginArgs {
    async fn mail_server(&self, address: &str) -> Result<MailServer, String> {
        let server = |host: &str, port| MailServer {
            host: host.into(),
            port,
            username: self.username.clone().unwrap_or(address.into()),
        };
        if self.microsoft {
            return Ok(server(microsoft::MAIL_SERVER, DEFAULT_PORT));
        }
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
            println!(
                "Found nothing. If it is at Microsoft 365, run this again with \
                 `--microsoft`"
            );
            return Ok(None);
        };
        if server.host == microsoft::MAIL_SERVER {
            // No password goes there, and only Microsoft says who signed in
            println!("It is at Microsoft 365");
            server.username = self.username.clone().unwrap_or(address.into());
            return Ok(Some(server));
        }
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
    use crate::mock;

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

    /// Sign in with an answer to the second request for tokens.
    async fn sign_in_with(
        username: &str,
        answer: (u16, String),
        has_imap: bool,
    ) -> Result<Login, String> {
        let credentials = Credentials::for_test("sign-in");
        let mut asked = 0;
        let url = mock::token_server(move |request| {
            asked += 1;
            match asked {
                1 => {
                    assert!(request.starts_with("/devicecode "));
                    mock::device_code()
                }
                2 => mock::refusal("authorization_pending", "AADSTS70016: x"),
                _ => answer.clone(),
            }
        })
        .await;
        let microsoft = Microsoft::with("app".into(), url)?;
        let login = Login {
            host: "127.0.0.1".into(),
            port: mock::mail_port(has_imap).await,
            username: username.into(),
            password: None,
            refresh_token: None,
            insecure: true,
        };
        let result = sign_in(&credentials, &microsoft, "a@b.c", login).await;
        let saved = credentials.mailbox("a@b.c")?;
        credentials.delete();
        assert_eq!(result.is_ok(), saved.is_some());
        result.map(|()| saved.unwrap())
    }

    #[tokio::test]
    async fn only_logins_to_the_right_mailbox_are_saved() {
        // The second is how some sign in at school
        for name in ["A@b.c", "a1@b.c"] {
            let tokens = mock::tokens(&name.to_lowercase(), 1);
            let login = sign_in_with("a@b.c", tokens, true).await.unwrap();
            let token = login.refresh_token.unwrap();
            assert_eq!(token.expose(), "secret-refresh-1");
            assert!(login.password.is_none());
        }
        let other = || mock::tokens("other@b.c", 1);
        for (username, answer, has_imap, expected) in [
            ("a@b.c", other(), true, "You signed in as other@b.c"),
            ("a@b.c", other(), true, "--microsoft --username other@b.c"),
            (
                "a@b.c",
                other(),
                true,
                "AUTHENTICATE failed. IMAP may be off",
            ),
            ("a@b.c", mock::tokens("a@b.c", 1), false, "IMAP may be off"),
            (
                "a@b.c",
                // Only the mail server of an organization lets this one in
                mock::tokens_of(microsoft::PERSONAL_TENANT, "a1@b.c", 1),
                true,
                "You signed in as a1@b.c",
            ),
            (
                "a@b.c",
                mock::refusal("authorization_declined", "AADSTS65004: x"),
                true,
                "AADSTS65004: x",
            ),
            (
                "a@b.c",
                mock::refusal("expired_token", "AADSTS70020: x"),
                true,
                "AADSTS70020: x",
            ),
            (
                "a@b.c",
                mock::refusal("access_denied", "AADSTS90094: x"),
                true,
                "AADSTS90094: x",
            ),
        ] {
            let result = sign_in_with(username, answer, has_imap).await;
            let error = result.unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(error.ends_with("Nothing was saved"), "{error}");
            assert!(!error.contains("secret-"), "{error}");
        }
    }
}
