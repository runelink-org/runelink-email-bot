//! Finds the mail server of an address by what its domain says in DNS, or in
//! the autoconfig file that Thunderbird reads. Both can be forged, so someone
//! has to confirm what was found.

use std::{future::ready, pin::pin, time::Duration};

use domain::{
    base::{Name, RelativeName, Rtype},
    rdata::Mx,
    resolv::{StubResolver, stub::conf::ResolvConf},
};
use futures_util::{StreamExt, stream};
use reqwest::Client;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::{credentials::DEFAULT_PORT, microsoft};

/// How long DNS may take, and then all files together. The system waits 5
/// seconds for a DNS server before it asks the next one.
const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_FILE_BYTES: usize = 64 * 1024;
/// Where domains at Google Workspace, Microsoft 365, and Outlook.com receive
/// their email, and the mail server for each.
const PROVIDERS: [(&str, &str); 4] = [
    (".google.com", "imap.gmail.com"),
    (".googlemail.com", "imap.gmail.com"),
    (".protection.outlook.com", microsoft::MAIL_SERVER),
    (".mx.microsoft", microsoft::MAIL_SERVER),
];

/// Where to log in to a mailbox with TLS.
#[derive(Debug, PartialEq)]
pub struct MailServer {
    pub host: String,
    pub port: u16,
    pub username: String,
}

impl MailServer {
    /// Refuses what isn't a host, and shows names as DNS has them, in ASCII.
    fn checked(host: &str, port: u16, username: String) -> Option<Self> {
        let host = url::Host::parse(host).ok()?.to_string();
        let is_valid = ServerName::try_from(&*host).is_ok() && port != 0;
        is_valid.then_some(Self {
            host,
            port,
            username,
        })
    }
}

/// Look for the mail server of an address. Nobody is told more of the address
/// than its domain.
pub async fn find(address: &str) -> Option<MailServer> {
    let client = Client::builder().timeout(TIMEOUT).build().ok()?;
    find_with(address, ResolvConf::default(), &client).await
}

async fn find_with(
    address: &str,
    dns: ResolvConf,
    client: &Client,
) -> Option<MailServer> {
    let (_, domain) = address.rsplit_once('@')?;
    // In ASCII, as DNS has it
    let domain = url::Host::parse(domain).ok()?.to_string();
    let from_dns = from_dns(dns, &domain, address);
    if let Ok(Some(server)) = tokio::time::timeout(TIMEOUT, from_dns).await {
        return Some(server);
    }
    // Many domains only have the first one without a valid certificate, since
    // it is an alias of their provider's
    let files = [
        format!("https://autoconfig.{domain}/mail/config-v1.1.xml"),
        format!("https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml"),
        format!("http://autoconfig.{domain}/mail/config-v1.1.xml"),
        format!("http://{domain}/.well-known/autoconfig/mail/config-v1.1.xml"),
    ];
    // All are fetched at once, but stay in order
    let found = stream::iter(files)
        .map(|url| from_file(client, url, address))
        .buffered(4)
        .filter_map(ready);
    pin!(found).next().await
}

async fn from_dns(
    dns: ResolvConf,
    domain: &str,
    address: &str,
) -> Option<MailServer> {
    let service = "_imaps._tcp".parse::<RelativeName<Vec<u8>>>().ok()?;
    let name = domain.parse::<Name<Vec<u8>>>().ok()?;
    let resolver = StubResolver::from_conf(dns);
    // Without records, this gives the domain with this port, which isn't valid
    let found = resolver.lookup_srv(service, &name, 0).await;
    let server = found.ok().flatten().and_then(|found| {
        found.into_srvs().find_map(|record| {
            let host = record.target().to_string();
            MailServer::checked(&host, record.port(), address.into())
        })
    });
    if server.is_some() {
        return server;
    }
    let found = resolver.query((name, Rtype::MX)).await.ok()?;
    let mut records = found.answer().ok()?.limit_to::<Mx<_>>().flatten();
    let server = records.find_map(|record| {
        let host = record.data().exchange().to_string().to_lowercase();
        PROVIDERS.iter().find(|(domain, _)| host.ends_with(domain))
    });
    server.map(|(_, host)| MailServer {
        host: (*host).into(),
        port: DEFAULT_PORT,
        username: address.into(),
    })
}

async fn from_file(
    client: &Client,
    url: String,
    address: &str,
) -> Option<MailServer> {
    let response = client.get(url).send().await.ok()?;
    let mut response = response.error_for_status().ok()?;
    let mut file = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        file.extend_from_slice(&chunk);
        if file.len() > MAX_FILE_BYTES {
            return None;
        }
    }
    read_file(&String::from_utf8_lossy(&file), address)
}

/// The first server in an autoconfig file that the bot can log in to.
fn read_file(file: &str, address: &str) -> Option<MailServer> {
    let (name, domain) = address.rsplit_once('@')?;
    let fill_in = |text: &str| {
        text.replace("%EMAILADDRESS%", address)
            .replace("%EMAILLOCALPART%", name)
            .replace("%EMAILDOMAIN%", domain)
    };
    let document = roxmltree::Document::parse(file).ok()?;
    document
        .descendants()
        .filter(|node| {
            node.has_tag_name("incomingServer")
                && node.attribute("type") == Some("imap")
        })
        .find_map(|server| {
            let values = |name: &'static str| {
                server
                    .children()
                    .filter(move |node| node.has_tag_name(name))
                    .filter_map(|node| node.text().map(str::trim))
            };
            let has_tls = values("socketType").any(|it| it == "SSL");
            // The second is an old name of the first
            let has_password = values("authentication")
                .any(|it| matches!(it, "password-cleartext" | "plain"));
            let username = values("username").next()?;
            let is_plain = username.bytes().all(|b| b.is_ascii_graphic());
            let username = fill_in(username);
            // Files can ask for more than the address, which nobody answers
            let is_usable =
                is_plain && !username.contains('%') && !username.is_empty();
            if !has_tls || !has_password || !is_usable {
                return None;
            }
            MailServer::checked(
                &fill_in(values("hostname").next()?),
                values("port").next()?.parse().ok()?,
                username,
            )
        })
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use domain::{
        base::{Message, MessageBuilder, iana::Rcode},
        rdata::Srv,
        resolv::stub::conf::{ServerConf, Transport},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, UdpSocket},
    };

    use super::*;

    const ADDRESS: &str = "me@example.com";

    fn server(host: &str, port: u16, username: &str) -> Option<MailServer> {
        Some(MailServer {
            host: host.into(),
            port,
            username: username.into(),
        })
    }

    fn incoming(
        kind: &str,
        host: &str,
        port: &str,
        socket: &str,
        authentication: &str,
        username: &str,
    ) -> String {
        format!(
            "<incomingServer type=\"{kind}\">
                <hostname>{host}</hostname>
                <port> {port} </port>
                <socketType>{socket}</socketType>
                <authentication>OAuth2</authentication>
                <authentication>{authentication}</authentication>
                <username>{username}</username>
            </incomingServer>"
        )
    }

    fn file(servers: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?>
            <clientConfig version=\"1.1\"><emailProvider id=\"example.com\">
                <domain>example.com</domain>{servers}
                <outgoingServer type=\"smtp\"/>
            </emailProvider></clientConfig>"
        )
    }

    fn usable(host: &str, username: &str) -> String {
        incoming("imap", host, "993", "SSL", "password-cleartext", username)
    }

    #[test]
    fn files_give_the_first_usable_server() {
        let password = "password-cleartext";
        let all = [
            incoming("pop3", "pop.example.com", "995", "SSL", password, "a"),
            incoming("imap", "a.example.com", "143", "STARTTLS", password, "a"),
            incoming("imap", "b.example.com", "993", "SSL", "GSSAPI", "a"),
            incoming("imap", "c.example.com", "1993", "SSL", password, "a"),
            usable("d.example.com", "a"),
        ];
        let read = |servers: &str| read_file(&file(servers), ADDRESS);
        assert_eq!(read(&all.concat()), server("c.example.com", 1993, "a"));
        assert_eq!(read(&all[..3].concat()), None);
        for (host, username, expected) in [
            (
                "imap.example.com",
                "%EMAILADDRESS%",
                server("imap.example.com", 993, ADDRESS),
            ),
            (
                "imap.%EMAILDOMAIN%",
                "%EMAILDOMAIN%/%EMAILLOCALPART%",
                server("imap.example.com", 993, "example.com/me"),
            ),
        ] {
            assert_eq!(read(&usable(host, username)), expected);
        }
        let old = incoming("imap", "a.b", "993", "SSL", "plain", "a");
        assert_eq!(read(&old), server("a.b", 993, "a"));
        let file = file(&usable("imap.%EMAILDOMAIN%", "a"));
        assert_eq!(
            read_file(&file, "me@m\u{fc}nchen.example"),
            server("imap.xn--mnchen-3ya.example", 993, "a")
        );
    }

    #[test]
    fn files_that_make_no_sense_are_ignored() {
        for (host, username) in [
            ("", "a"),
            ("imap.example.com/a", "a"),
            ("imap.example.com:1", "a"),
            ("imap&#10;.example.com", "a"),
            ("imap.example.com", ""),
            ("imap.example.com", "a b"),
            ("imap.example.com", "a&#x9b;2J"),
            ("imap.example.com", "a\u{202e}b"),
            ("imap.example.com", "%REALNAME%"),
        ] {
            let file = file(&usable(host, username));
            assert_eq!(read_file(&file, ADDRESS), None, "{host} {username}");
        }
        let with_port = |port| {
            let password = "password-cleartext";
            file(&incoming("imap", "a.b", port, "SSL", password, "a"))
        };
        assert!(read_file(&with_port("993"), ADDRESS).is_some());
        for garbage in [
            "",
            "<!DOCTYPE html><html><body>Not found<br></body></html>",
            &"<a>".repeat(MAX_FILE_BYTES / 3),
            &with_port("0"),
        ] {
            assert_eq!(read_file(garbage, ADDRESS), None, "{garbage:.80}");
        }
    }

    type Record = Srv<Name<Vec<u8>>>;

    /// Settings for a DNS server with these records for the mail server, and
    /// this host for incoming email.
    async fn dns(records: Vec<Record>, mx: &str) -> ResolvConf {
        let mx = Mx::new(0, mx.parse::<Name<Vec<u8>>>().unwrap());
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let mut conf = ResolvConf::new();
        conf.servers
            .push(ServerConf::new(address, Transport::UdpTcp));
        tokio::spawn(async move {
            let mut buffer = [0; 1500];
            loop {
                let (length, from) =
                    socket.recv_from(&mut buffer).await.unwrap();
                let query = Message::from_octets(&buffer[..length]).unwrap();
                let question = query.sole_question().unwrap();
                let name = question.qname();
                let mut answer = MessageBuilder::new_vec()
                    .start_answer(&query, Rcode::NOERROR)
                    .unwrap();
                match (question.qtype(), &*name.to_string()) {
                    (Rtype::SRV, "_imaps._tcp.example.com") => {
                        for record in &records {
                            answer.push((name, 60, record.clone())).unwrap();
                        }
                    }
                    (Rtype::MX, "example.com") => {
                        answer.push((name, 60, mx.clone())).unwrap();
                    }
                    other => panic!("{other:?}"),
                }
                socket.send_to(&answer.finish(), from).await.unwrap();
            }
        });
        conf
    }

    #[tokio::test]
    async fn records_are_chosen_by_priority() {
        let record = |priority, port, host: &str| {
            Record::new(priority, 0, port, host.parse().unwrap())
        };
        let a = record(10, 1993, "a.example.com.");
        let b = record(20, 993, "b.example.com.");
        let no_port = record(0, 0, "no-port.example.com.");
        let not_offered = record(0, 0, ".");
        let other = "mx.example.com.";
        let google = "ASPMX.L.Google.com.";
        let at_google = || server("imap.gmail.com", 993, ADDRESS);
        let microsoft = "example-com.mail.protection.Outlook.com.";
        let at_microsoft = || server(microsoft::MAIL_SERVER, 993, ADDRESS);
        for (records, mx, expected) in [
            (
                vec![b, no_port, a],
                google,
                server("a.example.com", 1993, ADDRESS),
            ),
            (vec![not_offered], other, None),
            (vec![], other, None),
            (vec![], "google.com.example.com.", None),
            (vec![], "notgoogle.com.", None),
            (vec![], google, at_google()),
            (vec![], "aspmx2.googlemail.com.", at_google()),
            (vec![], "protection.outlook.com.example.com.", None),
            (vec![], microsoft, at_microsoft()),
            (vec![], "example-com.o-v1.mx.microsoft.", at_microsoft()),
        ] {
            let dns = dns(records, mx).await;
            let found = from_dns(dns, "example.com", ADDRESS);
            assert_eq!(found.await, expected);
        }
    }

    /// A web server that answers everything with a file, after a while.
    async fn web_server(file: String, delay: u64) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 4096]).await;
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{file}",
                    file.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        address
    }

    #[tokio::test]
    async fn the_first_place_with_a_server_counts() {
        let of = |host| server(host, 993, ADDRESS);
        let found = async |records, autoconfig: &str, well_known: &str| {
            // The preferred one is slower. Without TLS, both fail over HTTPS
            let autoconfig = web_server(autoconfig.into(), 200).await;
            let well_known = web_server(well_known.into(), 0).await;
            let client = Client::builder()
                .no_proxy()
                .resolve("autoconfig.example.com", autoconfig)
                .resolve("example.com", well_known)
                .build()
                .unwrap();
            let dns = dns(records, "mx.example.com.").await;
            find_with(ADDRESS, dns, &client).await
        };
        let a = file(&usable("a.example.com", "%EMAILADDRESS%"));
        let b = file(&usable("b.example.com", "%EMAILADDRESS%"));
        let too_long = format!("{a}{}", " ".repeat(MAX_FILE_BYTES));
        let host = "dns.example.com.".parse().unwrap();
        let srv = vec![Record::new(0, 0, 993, host)];
        assert_eq!(found(srv, &a, &b).await, of("dns.example.com"));
        assert_eq!(found(vec![], &a, &b).await, of("a.example.com"));
        assert_eq!(found(vec![], "", &b).await, of("b.example.com"));
        assert_eq!(found(vec![], &too_long, &b).await, of("b.example.com"));
        assert_eq!(found(vec![], "", "").await, None);
    }
}
