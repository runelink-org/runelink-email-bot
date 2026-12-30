//! A bot that posts the emails of mailboxes in Runelink forums. It signs in to
//! a host as a normal user, and only reads the mailboxes.

mod config;
mod host;
mod html;
mod imap;
mod index;
mod mailbox;
mod markdown;
mod parse;
mod post;
mod sender;
mod sync;

use std::{path::PathBuf, process::ExitCode, time::Duration};

use tokio::task::JoinSet;

use config::{Account, MailboxConfig};
use mailbox::Syncer;

const RESTART_DELAY: Duration = Duration::from_secs(60);

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info"),
    )
    .init();
    // Libraries log passwords and emails at the trace level
    log::set_max_level(log::max_level().min(log::LevelFilter::Debug));
    let mut path = PathBuf::from("config.toml");
    // The mailbox whose missing emails are meant to be gone
    let mut confirmed = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--delete-missing" {
            let address = args.next().unwrap_or_default();
            confirmed = Some(address.to_string_lossy().to_ascii_lowercase());
        } else {
            path = arg.into();
        }
    }
    let config = match config::read(&path) {
        Ok(config) => config,
        Err(error) => {
            log::error!("{error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(address) = &confirmed
        && !config.mailboxes.iter().any(|it| it.address == *address)
    {
        log::error!(
            "--delete-missing has to be followed by the address of a mailbox in \
             {}",
            path.display()
        );
        return ExitCode::FAILURE;
    }
    let mut syncers = JoinSet::new();
    for mailbox in config.mailboxes {
        let is_loss_confirmed = confirmed.as_ref() == Some(&mailbox.address);
        syncers.spawn(keep_syncing(
            config.account.clone(),
            mailbox,
            is_loss_confirmed,
        ));
    }
    syncers.join_all().await;
    ExitCode::FAILURE
}

/// Sync a mailbox, starting again if that panics, so that others go on.
async fn keep_syncing(
    account: Account,
    mailbox: MailboxConfig,
    is_loss_confirmed: bool,
) {
    let new = |is_loss_confirmed| {
        Syncer::new(account.clone(), mailbox.clone(), is_loss_confirmed)
    };
    let mut syncer = new(is_loss_confirmed);
    loop {
        let Err(error) = tokio::spawn(async move { syncer.run().await }).await;
        log::error!("Syncing {} starts again: {error}", mailbox.address);
        tokio::time::sleep(RESTART_DELAY).await;
        syncer = new(false);
    }
}
