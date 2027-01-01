//! Stand-ins for Microsoft's servers in tests.

use base64::{
    Engine as _,
    prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD},
};
use serde_json::{Value, json};
use tokio::{
    io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
        BufReader,
    },
    net::TcpListener,
};

/// Serve tokens with these answers to the path and form of each request. Returns
/// the URL.
pub async fn token_server(
    mut answer: impl FnMut(&str) -> (u16, String) + Send + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let path = line.split(' ').nth(1).unwrap().to_string();
            let mut length = 0;
            while line != "\r\n" {
                line.clear();
                stream.read_line(&mut line).await.unwrap();
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut form = vec![0; length];
            stream.read_exact(&mut form).await.unwrap();
            let request = format!("{path} {}", String::from_utf8_lossy(&form));
            let (status, body) = answer(&request);
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: \
                 close\r\n\r\n",
                body.len()
            );
            let response = [head, body].concat();
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    url
}

pub fn device_code() -> (u16, String) {
    let answer = json!({
        "device_code": "secret-device",
        "user_code": "ABCD1234",
        "verification_uri": "https://microsoft.test/link",
        "expires_in": 900,
        "interval": 0,
    });
    (200, answer.to_string())
}

/// Tokens of an account, whose secrets all start with `secret-`.
pub fn tokens(name: &str, number: u32) -> (u16, String) {
    tokens_of("organization", name, number)
}

pub fn tokens_of(tenant: &str, name: &str, number: u32) -> (u16, String) {
    let claims = json!({ "preferred_username": name, "tid": tenant });
    let claims = claims.to_string();
    let claims = BASE64_URL_SAFE_NO_PAD.encode(claims);
    let answer = json!({
        "access_token": format!("secret-access-{name}"),
        "expires_in": 3599,
        "refresh_token": format!("secret-refresh-{number}"),
        "id_token": format!("e30.{claims}.x"),
    });
    (200, answer.to_string())
}

pub fn refusal(error: &str, description: &str) -> (u16, String) {
    let answer: Value = json!({
        "error": error,
        "error_description": format!("{description}\r\nTrace ID: 1"),
    });
    (400, answer.to_string())
}

/// Serve the mailbox of `a@b.c`, which `a@b.c` and `a1@b.c` may open, as at
/// work with two names for an account.
pub async fn mail_server(
    stream: impl AsyncRead + AsyncWrite,
    has_imap: bool,
) -> std::io::Result<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"* OK hi\r\n").await?;
    while let Some(line) = lines.next_line().await? {
        let (tag, command) = line.split_once(' ').unwrap();
        let answer = match command {
            "AUTHENTICATE XOAUTH2" => {
                write.write_all(b"+ \r\n").await?;
                let proof = lines.next_line().await?.unwrap();
                let proof = BASE64_STANDARD.decode(proof).unwrap();
                let is_right = ["a@b.c", "a1@b.c"].iter().any(|name| {
                    let right = format!(
                        "user=a@b.c\x01auth=Bearer secret-access-{name}\
                         \x01\x01"
                    );
                    proof == right.as_bytes()
                });
                if is_right {
                    "OK done"
                } else {
                    let error = BASE64_STANDARD.encode(r#"{"status":"400"}"#);
                    write
                        .write_all(format!("+ {error}\r\n").as_bytes())
                        .await?;
                    assert_eq!(lines.next_line().await?.unwrap(), "");
                    "NO AUTHENTICATE failed."
                }
            }
            "LIST \"\" INBOX" if !has_imap => {
                "BAD User is authenticated but not connected."
            }
            _ => "OK done",
        };
        write
            .write_all(format!("{tag} {answer}\r\n").as_bytes())
            .await?;
    }
    Ok(())
}

/// Serve that mailbox on a port of this machine.
pub async fn mail_port(has_imap: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(mail_server(stream, has_imap));
        }
    });
    port
}
