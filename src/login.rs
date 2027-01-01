//! Asks for the logins of the bot, and saves those that work on its machine.

use std::io::{self, IsTerminal, Write};

use runelink_types::{Host as HostName, ServerRef};

use crate::{
    credentials::{
        Account, Credentials, DEFAULT_PORT, Login, Secret, provider,
    },
    host::Host,
    imap::Connection,
    settings::clean_address,
};

/// Ask who the bot is, and where it works.
pub async fn log_in_bot() -> Result<(), String> {
    let credentials = Credentials::find()?;
    let before = credentials.bot()?;
    let server = ask("The bot's server, as <id>@<host>")?
        .parse::<ServerRef>()
        .map_err(|_| "that isn't the ID and host of a server")?;
    let question =
        format!("Host of the bot's account, if it isn't {}", server.host);
    let host = match &*ask(&question)? {
        "" => server.host.clone(),
        host => HostName::parse(host).map_err(|_| "that isn't a host")?,
    };
    let account = Account {
        host,
        token: ask_secret("API token of the bot's account")?,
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

/// Ask how to log in to a mailbox. The bot finds that by itself if it runs.
pub async fn log_in_mailbox(address: &str) -> Result<(), String> {
    let address = clean_address(address)?;
    let credentials = Credentials::find()?;
    credentials.check()?;
    let (host, port, username) = match provider(&address) {
        Some((host, _)) => (host.into(), DEFAULT_PORT, address.clone()),
        None => {
            let server = ask("IMAP server, such as imap.example.com")?;
            let (host, port) = match server.split_once(':') {
                Some((host, port)) => (
                    host.to_string(),
                    port.parse().map_err(|_| "that isn't a port")?,
                ),
                None => (server, DEFAULT_PORT),
            };
            let username = ask(&format!("Username, if it isn't {address}"))?;
            let username = Some(username).filter(|name| !name.is_empty());
            (host, port, username.unwrap_or(address.clone()))
        }
    };
    let login = Login {
        host,
        port,
        username,
        password: ask_secret("Password, or app password")?,
        insecure: false,
    };
    println!("Connecting to {}", login.host);
    Connection::open(&login, false).await.map_err(not_saved)?;
    credentials.save_mailbox(&address, login)?;
    println!("It works. Saved in {credentials}");
    Ok(())
}

fn not_saved(error: impl std::fmt::Display) -> String {
    format!("{error}. Nothing was saved")
}

fn ask(question: &str) -> Result<String, String> {
    print!("{question}: ");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|error| format!("can't read the answer: {error}"))?;
    Ok(answer.trim().into())
}

/// Ask without showing what is typed.
fn ask_secret(question: &str) -> Result<Secret, String> {
    let secret = if io::stdin().is_terminal() {
        rpassword::prompt_password(format!("{question}: "))
            .map_err(|error| format!("can't read the answer: {error}"))?
    } else {
        ask(question)?
    };
    Ok(Secret::new(secret.trim().into()))
}
