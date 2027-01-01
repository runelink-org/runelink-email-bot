//! The bot's connection to its home host.

use std::time::Duration;

use runelink_client::{
    Error as HttpError, requests,
    ws::{
        Connection, ConnectionOptions, Error as WsError, HostErrorKind,
        OptionsError, RequestOptions, Status, TransportSecurity,
    },
};
use runelink_types::{
    AuthTokenAccessRequest, ClientWsConnectionState, ClientWsReply,
    ClientWsRequest, ClientWsUpdate, ServerRef, ServerRole, ServerVisibility,
    ServerWithChannels, TextChannelRef, UserRef,
    asset::{AssetId, AssetRef},
};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::{credentials::Account, parse::File};

/// How long the host may take to connect or reply.
const TIMEOUT: Duration = Duration::from_secs(60);
/// How long it may take to send a file.
const FILE_TIMEOUT: Duration = Duration::from_secs(300);

/// The most characters (`char`s) that hosts take in a title and a message.
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_MESSAGE_CHARS: usize = 10_000;

/// Send a request, and take the value out of the reply it expects.
macro_rules! request {
    ($host:expr, $request:expr, $reply:pat => $value:expr) => {
        match $host.request($request).await {
            Ok($reply) => Ok($value),
            Ok(_) => Err($crate::host::HostError::Unexpected),
            Err(error) => Err(error),
        }
    };
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("{0}")]
    Request(#[from] WsError),
    #[error("{0}")]
    Options(#[from] OptionsError),
    #[error("the host refused the bot's token: {0}")]
    SignIn(WsError),
    #[error("the host took too long to answer")]
    Timeout,
    #[error("the connection to the host ended")]
    Lost,
    #[error("the host sent another reply than expected")]
    Unexpected,
    #[error(
        "anyone can join the server and read the emails, including earlier \
         ones. Make it private first"
    )]
    Public,
    #[error("{bot} has to be an admin of server {server_ref}")]
    NoAdmin { bot: UserRef, server_ref: ServerRef },
    #[error("couldn't send a file: {}", without_content(.0))]
    File(HttpError),
    #[error("the host wants files to be sent without encryption")]
    InsecureFile,
    /// It only affects this email.
    #[error("the email seems to have a message, but not in a known post")]
    Misplaced,
}

impl HostError {
    /// Whether trying something else on the same connection makes sense.
    pub fn is_isolated(&self) -> bool {
        self.refusal().is_some()
            || matches!(
                self,
                Self::Misplaced | Self::File(_) | Self::InsecureFile
            )
    }

    /// Whether the host doesn't take a file, such as one that is too large, so
    /// that trying it again soon makes no sense.
    pub fn is_file_refusal(&self) -> bool {
        match self {
            Self::File(HttpError::Status(status, _)) => {
                status.is_client_error()
                    && !matches!(status.as_u16(), 408 | 425 | 429)
            }
            Self::InsecureFile => true,
            _ => matches!(self.refusal(), Some(HostErrorKind::BadRequest)),
        }
    }

    /// Why the host refused a request, unless that may have to do with more
    /// than the request.
    pub fn refusal(&self) -> Option<&HostErrorKind> {
        match self {
            Self::Request(WsError::Host(error))
                if error.kind != HostErrorKind::Auth =>
            {
                Some(&error.kind)
            }
            _ => None,
        }
    }
}

pub type HostResult<T> = Result<T, HostError>;

/// A connection that is signed in. It never reconnects, since the host forgets
/// who it is and the bot may miss changes meanwhile. Instead, the bot signs in
/// again with a new one, and compares both sides.
pub struct Host {
    connection: Connection,
    updates: UnboundedReceiver<ClientWsUpdate>,
    pub bot: UserRef,
    /// Files don't go through the connection.
    files: reqwest::Client,
    insecure: bool,
}

/// Tells when a connection ends.
pub struct Lost(UnboundedReceiver<Status>);

impl Host {
    pub async fn sign_in(account: &Account) -> HostResult<(Self, Lost)> {
        let mut options = ConnectionOptions::host(account.host.clone());
        options.auto_reconnect = false;
        if account.insecure {
            options.transport_security = TransportSecurity::InsecureOnly;
        }
        let connection = Connection::new(options)?;
        let updates = connection.updates();
        limited(connection.connect()).await?;
        let lost = Lost(connection.status_changes());
        let request =
            ClientWsRequest::AuthTokenAccess(AuthTokenAccessRequest {
                access_token: account.token.expose().into(),
            });
        let reply = match limited(connection.request(request)).await {
            Err(HostError::Request(error @ WsError::Host(_))) => {
                return Err(HostError::SignIn(error));
            }
            reply => reply?,
        };
        let ClientWsReply::AuthTokenAccess(
            ClientWsConnectionState::Authenticated { user_ref },
        ) = reply
        else {
            return Err(HostError::Unexpected);
        };
        let host = Self {
            connection,
            updates,
            bot: user_ref,
            files: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(FILE_TIMEOUT)
                .build()
                .map_err(|error| HostError::File(error.into()))?,
            insecure: account.insecure,
        };
        Ok((host, lost))
    }

    /// Send a request, and wait for its reply. If this fails without a reply,
    /// the host may still have done it, or may do it later.
    pub async fn request(
        &self,
        request: ClientWsRequest,
    ) -> HostResult<ClientWsReply> {
        // On another connection, the bot wouldn't be signed in
        let options = RequestOptions { connect: false };
        limited(self.connection.request_with(request, options)).await
    }

    /// Upload a file, so that a message in a text channel can have it. The host
    /// deletes it an hour later if none does.
    pub async fn upload(
        &self,
        text_channel_ref: &TextChannelRef,
        file: File,
    ) -> HostResult<AssetId> {
        let size = file.asset.size;
        let upload = request!(
            self,
            ClientWsRequest::AssetsCreate {
                text_channel_ref: text_channel_ref.clone(),
                new_asset: file.asset,
            },
            ClientWsReply::AssetsCreate(upload) => upload
        )?;
        if !self.insecure && !upload.url.starts_with("https://") {
            return Err(HostError::InsecureFile);
        }
        requests::assets::send_file(
            &self.files,
            &upload.url,
            size,
            file.content,
        )
        .await
        .map_err(HostError::File)?;
        let asset_ref =
            AssetRef::new(text_channel_ref.host.clone(), upload.asset.id);
        request!(
            self,
            ClientWsRequest::AssetsComplete { asset_ref },
            ClientWsReply::AssetsComplete(asset) => asset.id
        )
    }

    /// Fail unless a server is private.
    pub async fn check_private(
        &self,
        server_ref: &ServerRef,
    ) -> HostResult<()> {
        let server = request!(
            self,
            ClientWsRequest::ServersGetById {
                server_ref: server_ref.clone(),
            },
            ClientWsReply::ServersGetById(server) => server
        )?;
        match server.visibility {
            ServerVisibility::Private => Ok(()),
            _ => Err(HostError::Public),
        }
    }

    /// A server with its channels. Fails unless it is private and the bot is
    /// one of its admins.
    pub async fn admin_server(
        &self,
        server_ref: &ServerRef,
    ) -> HostResult<ServerWithChannels> {
        let server = request!(
            self,
            ClientWsRequest::ServersGetWithChannels {
                server_ref: server_ref.clone(),
            },
            ClientWsReply::ServersGetWithChannels(server) => server
        )?;
        if server.server.visibility != ServerVisibility::Private {
            return Err(HostError::Public);
        }
        let role = self.role(server_ref, self.bot.clone()).await?;
        if role != ServerRole::Admin {
            return Err(HostError::NoAdmin {
                bot: self.bot.clone(),
                server_ref: server_ref.clone(),
            });
        }
        Ok(server)
    }

    /// The role of a member of a server.
    pub async fn role(
        &self,
        server_ref: &ServerRef,
        user_ref: UserRef,
    ) -> HostResult<ServerRole> {
        request!(
            self,
            ClientWsRequest::MembershipsGetByUserAndServer {
                server_ref: server_ref.clone(),
                user_ref,
            },
            ClientWsReply::MembershipsGetByUserAndServer(member) => member.role
        )
    }

    /// The next update that already arrived.
    pub fn next_update(&mut self) -> Option<ClientWsUpdate> {
        self.updates.try_recv().ok()
    }

    /// The next update, once there is one. Use [`Lost`] to tell when there
    /// won't be any more.
    pub async fn wait_for_update(&mut self) -> ClientWsUpdate {
        match self.updates.recv().await {
            Some(update) => update,
            None => std::future::pending().await,
        }
    }
}

impl Lost {
    pub async fn wait(&mut self) {
        while let Some(Status::Connected) = self.0.recv().await {}
    }
}

/// An error without what the server answered, which could have the file's URL
/// in it, with which anyone can upload.
fn without_content(error: &HttpError) -> String {
    match error {
        HttpError::Status(status, _) => format!("the answer was {status}"),
        error => error.to_string(),
    }
}

async fn limited<T>(
    future: impl Future<Output = Result<T, WsError>>,
) -> HostResult<T> {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .map_err(|_| HostError::Timeout)?
        .map_err(Into::into)
}

pub(crate) use request;
