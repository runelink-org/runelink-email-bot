//! Signing in to Microsoft accounts, whose mail servers take no passwords.
//! Someone signs in once in any browser, which gives the bot a refresh token to
//! keep. With that, it gets access tokens for the mail server, which each work
//! for about an hour.

use std::time::Duration;

use base64::{Engine as _, prelude::BASE64_URL_SAFE_NO_PAD};
use serde::{Deserialize, de::DeserializeOwned};
use time::OffsetDateTime;
use tokio::time::Instant;

use crate::{
    credentials::{Credentials, Login, Secret},
    imap::{ImapError, ImapResult},
    status::login_command,
};

/// The ID of the bot's app registration at Microsoft, which isn't a secret.
const CLIENT_ID: &str = "d1328d0f-6fb6-443a-b538-fc4810a112e2";
/// Another app registration to use instead.
const CLIENT_ID_VARIABLE: &str = "RUNELINK_EMAIL_BOT_MICROSOFT_CLIENT_ID";

pub const MAIL_SERVER: &str = "outlook.office365.com";

/// For personal accounts, and those of any organization.
const AUTHORITY: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/";
/// Reading emails, a refresh token, and the name of who signed in.
const SCOPES: &str = "https://outlook.office.com/IMAP.AccessAsUser.All \
                      offline_access openid profile";
/// Microsoft's documented ID for what personal accounts belong to.
pub const PERSONAL_TENANT: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";
const TIMEOUT: Duration = Duration::from_secs(30);
/// How long an access token should still work for when it is used.
const MIN_TIME_LEFT: Duration = Duration::from_secs(300);

#[derive(Debug)]
enum Error {
    /// There was no usable answer, which says nothing about the login.
    Unreachable(String),
    Refused {
        code: String,
        reason: String,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(error) => {
                write!(f, "can't reach Microsoft's sign-in: {error}")
            }
            Self::Refused { code, reason } => {
                write!(f, "Microsoft refused the bot: {reason}")?;
                if code == "invalid_client" {
                    f.write_str(
                        ". Allow public client flows in the app registration",
                    )?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Deserialize)]
struct Refusal {
    error: String,
    #[serde(default)]
    error_description: String,
}

/// What someone needs to sign in.
#[derive(Deserialize)]
pub struct DeviceCode {
    device_code: Secret,
    pub user_code: String,
    pub verification_uri: String,
    /// How many seconds it works for.
    pub expires_in: u32,
    interval: u32,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: Secret,
    expires_in: u32,
    refresh_token: Option<Secret>,
    id_token: Option<Secret>,
}

pub struct SignedIn {
    pub username: String,
    /// Whether it isn't an account at work or school.
    pub is_personal: bool,
    pub refresh_token: Secret,
    pub access_token: Secret,
}

pub struct AccessToken {
    pub secret: Secret,
    expires_at: OffsetDateTime,
}

impl AccessToken {
    pub fn still_works(&self) -> bool {
        OffsetDateTime::now_utc() + MIN_TIME_LEFT < self.expires_at
    }
}

pub struct Microsoft {
    client_id: String,
    authority: String,
    http: reqwest::Client,
}

impl Microsoft {
    pub fn new() -> Result<Self, String> {
        let client_id = std::env::var(CLIENT_ID_VARIABLE);
        let client_id = client_id.unwrap_or_else(|_| CLIENT_ID.into());
        Self::with(client_id, AUTHORITY.into())
    }

    pub fn with(client_id: String, authority: String) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()
            .map_err(|error| describe(&error))?;
        Ok(Self {
            client_id,
            authority,
            http,
        })
    }

    pub async fn start_sign_in(&self) -> Result<DeviceCode, String> {
        self.post("devicecode", &[("scope", SCOPES)])
            .await
            .map_err(|error| error.to_string())
    }

    /// Wait until someone signed in with the code, for as long as it works.
    pub async fn finish_sign_in(
        &self,
        code: &DeviceCode,
    ) -> Result<SignedIn, String> {
        let ends_at =
            Instant::now() + Duration::from_secs(code.expires_in.into());
        let mut interval = Duration::from_secs(code.interval.into());
        let form = [
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", code.device_code.expose()),
        ];
        let tokens = loop {
            tokio::time::sleep(interval).await;
            if Instant::now() >= ends_at {
                return Err(
                    "nobody signed in in time. Run this again to get a \
                            new code"
                        .into(),
                );
            }
            let error = match self.post::<Tokens>("token", &form).await {
                Ok(tokens) => break tokens,
                Err(error) => error,
            };
            match &error {
                // The code goes on working
                Error::Unreachable(_) => {
                    log::warn!("{error}");
                    interval += Duration::from_secs(5);
                }
                Error::Refused { code, .. } => match &**code {
                    "authorization_pending" => {}
                    "slow_down" => interval += Duration::from_secs(5),
                    _ => return Err(error.to_string()),
                },
            }
        };
        let claims = tokens.id_token.as_ref().and_then(claims);
        let claims = claims.ok_or("Microsoft didn't say who signed in")?;
        Ok(SignedIn {
            username: claims.preferred_username,
            is_personal: claims.tid == PERSONAL_TENANT,
            refresh_token: tokens
                .refresh_token
                .ok_or("Microsoft didn't give a refresh token")?,
            access_token: tokens.access_token,
        })
    }

    /// Get a new access token. This also gives a new refresh token, which is
    /// saved before anything else, and returned as part of the login.
    pub async fn refresh(
        &self,
        credentials: &Credentials,
        address: &str,
        mut login: Login,
        refresh_token: &Secret,
    ) -> ImapResult<(Login, AccessToken)> {
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.expose()),
            ("scope", SCOPES),
        ];
        let tokens =
            self.post::<Tokens>("token", &form).await.map_err(|error| {
                match &error {
                    Error::Unreachable(_) => {
                        ImapError::Connect(error.to_string())
                    }
                    Error::Refused { code, .. }
                        if matches!(
                            &**code,
                            "invalid_grant"
                                | "interaction_required"
                                | "consent_required"
                        ) =>
                    {
                        ImapError::Login(format!(
                            "Microsoft ended the login. Unless the reason says \
                         otherwise, run {} on the bot's machine. {error}",
                            sign_in_command(address, &login.username)
                        ))
                    }
                    Error::Refused { .. } => {
                        ImapError::Login(error.to_string())
                    }
                }
            })?;
        if let Some(refresh_token) = tokens.refresh_token {
            let new = Login {
                refresh_token: Some(refresh_token),
                ..login.clone()
            };
            match credentials.replace_mailbox(address, &login, &new) {
                Ok(()) => login = new,
                // The one in the file goes on working for now
                Err(error) => log::error!(
                    "The login of {address} will expire, since a new one can't \
                     be saved: {error}"
                ),
            }
        }
        let expires_in = Duration::from_secs(tokens.expires_in.into());
        let access_token = AccessToken {
            secret: tokens.access_token,
            expires_at: OffsetDateTime::now_utc() + expires_in,
        };
        Ok((login, access_token))
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        form: &[(&str, &str)],
    ) -> Result<T, Error> {
        let form = [&[("client_id", &*self.client_id)], form].concat();
        let request = self
            .http
            .post(format!("{}{path}", self.authority))
            .form(&form);
        let (status, body) = async {
            let response = request.send().await?;
            Ok((response.status(), response.bytes().await?))
        }
        .await
        .map_err(|error: reqwest::Error| {
            Error::Unreachable(describe(&error))
        })?;
        // Errors of the parser can have tokens in them
        let unreadable =
            || Error::Unreachable(format!("the answer was {status}"));
        if status.is_success() {
            return serde_json::from_slice(&body).map_err(|_| unreadable());
        }
        match serde_json::from_slice::<Refusal>(&body) {
            Ok(refusal)
                if status.is_client_error()
                    && status != reqwest::StatusCode::TOO_MANY_REQUESTS
                    && refusal.error != "temporarily_unavailable" =>
            {
                // IDs for Microsoft's support come last
                let text = refusal.error_description;
                let reason = text.split("Trace ID").next().unwrap_or_default();
                let reason = match reason.trim().trim_end_matches('.') {
                    "" => &refusal.error,
                    reason => reason,
                };
                Err(Error::Refused {
                    reason: reason.into(),
                    code: refusal.error,
                })
            }
            _ => Err(unreadable()),
        }
    }
}

/// What to run to sign in to a mailbox. The username is only needed if it isn't
/// the address.
pub fn sign_in_command(address: &str, username: &str) -> String {
    let command = format!("{} --microsoft", login_command(address));
    if username == address {
        command
    } else {
        format!("{command} --username {username}")
    }
}

/// Whether a domain is Microsoft's own for mailboxes, such as `live.com`,
/// `outlook.de`, or `hotmail.co.uk`.
pub fn has_domain(domain: &str) -> bool {
    let Some((name, end)) = domain.split_once('.') else {
        return false;
    };
    let country = end
        .strip_prefix("co.")
        .or_else(|| end.strip_prefix("com."))
        .unwrap_or(end);
    match name {
        "outlook" | "hotmail" | "live" => end == "com" || country.len() == 2,
        "msn" | "windowslive" => end == "com",
        _ => false,
    }
}

#[derive(Deserialize)]
struct Claims {
    preferred_username: String,
    /// The organization that the account belongs to.
    tid: String,
}

/// Who an ID token is for. It came directly from Microsoft, so there is no need
/// to check its signature.
fn claims(id_token: &Secret) -> Option<Claims> {
    let claims = id_token.expose().split('.').nth(1)?;
    let claims = BASE64_URL_SAFE_NO_PAD.decode(claims).ok()?;
    serde_json::from_slice(&claims).ok()
}

/// The cause of an error, which says more than that a request failed.
fn describe(error: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock;

    #[test]
    fn microsoft_is_recognized() {
        for domain in [
            "outlook.com",
            "live.com",
            "msn.com",
            "outlook.de",
            "hotmail.co.uk",
            "live.com.mx",
        ] {
            assert!(has_domain(domain), "{domain}");
        }
        for domain in [
            "gmail.com",
            "live.example.com",
            "live.school.edu",
            "outlook.org",
            "msn.de",
            "notlive.com",
        ] {
            assert!(!has_domain(domain), "{domain}");
        }
    }

    fn login(refresh_token: &str) -> Login {
        Login {
            host: MAIL_SERVER.into(),
            port: 993,
            username: "a@b.c".into(),
            password: None,
            refresh_token: Some(Secret::new(refresh_token.into())),
            insecure: false,
        }
    }

    async fn refresh(
        credentials: &Credentials,
        url: String,
    ) -> ImapResult<(Login, AccessToken)> {
        let old = login("secret-refresh-1");
        let token = Secret::new("secret-refresh-1".into());
        Microsoft::with("app".into(), url)
            .unwrap()
            .refresh(credentials, "a@b.c", old, &token)
            .await
    }

    #[tokio::test]
    async fn new_refresh_tokens_are_saved() {
        let credentials = Credentials::for_test("refresh");
        let others = login("secret-others");
        credentials.save_mailbox("d@b.c", others.clone()).unwrap();
        let old = login("secret-refresh-1");
        credentials.save_mailbox("a@b.c", old).unwrap();
        let url = mock::token_server(|request| {
            for part in [
                "/token client_id=app&",
                "grant_type=refresh_token",
                "refresh_token=secret-refresh-1",
            ] {
                assert!(request.contains(part), "{request}");
            }
            mock::tokens("a@b.c", 2)
        })
        .await;
        let (new, token) = refresh(&credentials, url.clone()).await.unwrap();
        assert_eq!(new, login("secret-refresh-2"));
        assert!(token.still_works());
        assert_eq!(token.secret.expose(), "secret-access-a@b.c");
        // As the bot compares it to notice changes
        assert_eq!(credentials.mailbox("a@b.c"), Ok(Some(new)));
        assert_eq!(credentials.mailbox("d@b.c"), Ok(Some(others)));

        // Someone logged in again meanwhile
        let newer = login("secret-newer");
        credentials.save_mailbox("a@b.c", newer.clone()).unwrap();
        refresh(&credentials, url).await.unwrap();
        assert_eq!(credentials.mailbox("a@b.c"), Ok(Some(newer)));
        credentials.delete();
    }

    #[tokio::test]
    async fn failures_say_whether_to_sign_in_again() {
        let credentials = Credentials::for_test("failures");
        let ended = mock::refusal("invalid_grant", "AADSTS700082: It expired.");
        let blocked = mock::refusal("invalid_grant", "AADSTS53003: Blocked.");
        let app = mock::refusal("invalid_client", "AADSTS7000218: No secret.");
        for (answer, expected) in [
            (ended, "login a@b.c --microsoft on the bot's machine"),
            (blocked, "AADSTS53003: Blocked"),
            (app, "AADSTS7000218: No secret. Allow public client flows"),
        ] {
            let url = mock::token_server(move |_| answer.clone()).await;
            let error = refresh(&credentials, url).await.err().unwrap();
            assert!(matches!(error, ImapError::Login(_)), "{error}");
            assert!(error.to_string().contains(expected), "{error}");
        }
        for answer in [
            (503, "secret-busy".to_string()),
            (429, mock::refusal("invalid_grant", "x").1),
            (400, mock::refusal("temporarily_unavailable", "x").1),
            (407, "<html>secret-proxy".into()),
            (200, "{\"access_token\": \"secret-1\"}".into()),
        ] {
            let url = mock::token_server(move |_| answer.clone()).await;
            let error = refresh(&credentials, url).await.err().unwrap();
            assert!(matches!(error, ImapError::Connect(_)), "{error}");
            assert!(!error.to_string().contains("secret-"), "{error}");
        }
        let gone = "http://127.0.0.1:1/".to_string();
        let error = refresh(&credentials, gone).await.err().unwrap();
        assert!(matches!(error, ImapError::Connect(_)), "{error}");
        credentials.delete();
    }
}
