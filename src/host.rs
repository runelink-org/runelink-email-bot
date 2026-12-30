//! The bot's connection to its home host.

use std::time::Duration;

use runelink_client::ws::{
    Connection, ConnectionOptions, Error as WsError, HostErrorKind,
    OptionsError, RequestOptions, Status, TransportSecurity,
};
use runelink_types::{
    AuthTokenAccessRequest, ClientWsConnectionState, ClientWsReply,
    ClientWsRequest, ClientWsUpdate, ServerRef, ServerVisibility, UserRef,
};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::config::Account;

/// How long the host may take to connect or reply.
const TIMEOUT: Duration = Duration::from_secs(60);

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
    /// It only affects this email.
    #[error("the email seems to have a message, but not in a known post")]
    Misplaced,
}

impl HostError {
    /// Whether trying something else on the same connection makes sense.
    pub fn is_isolated(&self) -> bool {
        self.refusal().is_some() || matches!(self, Self::Misplaced)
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

    /// The next update that already arrived.
    pub fn next_update(&mut self) -> Option<ClientWsUpdate> {
        self.updates.try_recv().ok()
    }
}

impl Lost {
    pub async fn wait(&mut self) {
        while let Some(Status::Connected) = self.0.recv().await {}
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
