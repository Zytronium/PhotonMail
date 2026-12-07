//! The IMAP side: one `Worker` per account (the "work" connection) plus an `idle_loop`
//! (a second connection that sits in IMAP IDLE on INBOX and pokes the worker).
//!
//! Efficiency notes, in order of impact:
//!
//! * **Headers only.** The list is built from a single batched
//!   `FETCH (UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])`; no bodies, no per-message
//!   round trips. The newest page is fetched and shown first, then older rows follow.
//! * **Bodies on demand** (`BODY.PEEK[]`, so reading never sets `\Seen` by accident),
//!   plus a small background prefetch of the newest INBOX messages so they open instantly.
//! * **Incremental sync.** After the first pass we only ask for new UIDs in bounded batches,
//!   plus a `(UID FLAGS)` sweep over known UIDs to detect changes and deletions. UIDVALIDITY
//!   is checked on every SELECT.
//! * **Push, not poll.** IDLE on its own connection wakes the worker the moment the
//!   server reports a change.
//! * **User actions jump the queue.** Background work is split into small jobs, and
//!   commands are drained between jobs, so clicking a message never waits for a sync.
//! * **Resilient.** Every command has a timeout; any connection-level failure drops the
//!   session and reconnects with backoff. Because per-folder state survives a reconnect,
//!   recovery is an incremental sync, not a full re-download.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt::Display,
    future::Future,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use async_imap::{
    Authenticator,
    extensions::idle::IdleResponse,
    types::{Fetch, Flag, Name, NameAttribute},
};
use futures::TryStreamExt;
use mail_parser::{Address, Message, MessageParser};
use tokio::{
    net::TcpStream,
    sync::{
        mpsc::{UnboundedReceiver, UnboundedSender, error::TryRecvError, unbounded_channel},
        oneshot,
    },
    time::{sleep, timeout},
};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        self, DigitallySignedStruct, Error as TlsError, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified},
        client::{WebPkiServerVerifier, danger::ServerCertVerifier},
        pki_types::{CertificateDer, ServerName, UnixTime},
    },
};

use super::{
    ARCHIVE, BodyData, DRAFTS, Event, HeaderRow, INBOX, NewMailMessage, SENT, SPAM, SyncStatus,
    TRASH, WorkerCmd,
    config::{self, AccountConfig},
    now, parse,
};
use crate::data::FOLDERS;

type Res<T> = Result<T, String>;
type Session = async_imap::Session<tokio_rustls::client::TlsStream<TcpStream>>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_TIMEOUT: Duration = Duration::from_secs(20 * 60); // servers may drop IDLE at 30 min
const REFRESH_AFTER: Duration = Duration::from_secs(20);
// Apple does not publish an IMAP polling interval; keep scheduled iCloud sync conservative.
const ICLOUD_MIN_AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Newest messages fetched first, so the list paints quickly.
const FIRST_PAGE: usize = 50;
/// Bound individual header fetches while still syncing the complete mailbox.
const HEADER_BATCH_SIZE: usize = 500;

const PREFETCH_COUNT: usize = 20;
const PREFETCH_MAX_SIZE: u32 = 512 * 1024;
const PREFETCH_BATCH: usize = 5;
const MAX_MESSAGE_SIZE: u32 = 16 * 1024 * 1024;

const HEADER_QUERY: &str = "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])";

fn imap_uses_starttls(port: u16) -> bool {
    matches!(port, 143 | 1143)
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

trait Ctx<T> {
    fn ctx(self, what: &str) -> Res<T>;
}
impl<T, E: Display> Ctx<T> for Result<T, E> {
    fn ctx(self, what: &str) -> Res<T> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

/// Run one IMAP operation under a timeout so a dead connection can't hang a worker.
async fn io<T, E: Display>(what: &str, fut: impl Future<Output = Result<T, E>>) -> Res<T> {
    match timeout(IO_TIMEOUT, fut).await {
        Ok(result) => result.ctx(what),
        Err(_) => Err(format!("{what}: timed out")),
    }
}

async fn read_greeting<T>(client: &mut async_imap::Client<T>) -> Res<()>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    match timeout(IO_TIMEOUT, client.read_response()).await {
        Ok(Ok(Some(_))) => Ok(()),
        Ok(Ok(None)) => Err("IMAP server closed before greeting".to_string()),
        Ok(Err(error)) => Err(format!("IMAP greeting: {error}")),
        Err(_) => Err("IMAP greeting timed out".to_string()),
    }
}

fn not_connected() -> String {
    "not connected".to_string()
}

fn is_connection_failure(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error == "not connected"
        || error.contains(": io:")
        || error.starts_with("io:")
        || error.contains(": connection lost")
        || error.starts_with("connection lost")
        || error.contains(": parse:")
        || error.starts_with("parse:")
        || error.contains("timed out")
}

fn message_id_for() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "<{nanos:x}.{}.{:x}@photonmail.local>",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn message_timestamp(date: Option<&[u8]>, internal_date: Option<i64>) -> i64 {
    date.and_then(|date| std::str::from_utf8(date).ok())
        .and_then(|date| chrono::DateTime::parse_from_rfc2822(date).ok())
        .map(|date| date.timestamp())
        .or(internal_date)
        .unwrap_or(0)
}

fn replace_message_id(raw: &str, message_id: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let (headers, body) = normalized.split_once("\n\n").unwrap_or((&normalized, ""));
    let mut output = String::new();
    let mut skipping_message_id = false;
    for line in headers.lines() {
        if line.starts_with([' ', '\t']) {
            if !skipping_message_id {
                output.push_str(line);
                output.push_str("\r\n");
            }
            continue;
        }
        skipping_message_id = line
            .split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("message-id"));
        if !skipping_message_id {
            output.push_str(line);
            output.push_str("\r\n");
        }
    }
    output.push_str("Message-ID: ");
    output.push_str(message_id);
    output.push_str("\r\n\r\n");
    output.push_str(&body.replace('\n', "\r\n"));
    output
}

async fn expunge_uid(session: &mut Session, uid: u32, has_uidplus: bool) -> Res<()> {
    let set = uid.to_string();
    if has_uidplus {
        io("UID EXPUNGE", async {
            session
                .uid_expunge(&set)
                .await?
                .try_collect::<Vec<u32>>()
                .await
        })
        .await?;
        return Ok(());
    }

    // RFC 4315's fallback preserves other clients' \\Deleted messages around EXPUNGE.
    let deleted: std::collections::HashSet<u32> =
        io("UID SEARCH DELETED", session.uid_search("DELETED")).await?;
    let preserve: Vec<String> = deleted
        .into_iter()
        .filter(|deleted_uid| *deleted_uid != uid)
        .map(|deleted_uid| deleted_uid.to_string())
        .collect();
    let preserve_set = preserve.join(",");
    if !preserve_set.is_empty() {
        io("STORE", async {
            session
                .uid_store(&preserve_set, "-FLAGS.SILENT (\\Deleted)")
                .await?
                .try_collect::<Vec<Fetch>>()
                .await
        })
        .await?;
    }

    let expunge_result = io("EXPUNGE", async {
        session.expunge().await?.try_collect::<Vec<u32>>().await
    })
    .await;
    let restore_result = if preserve_set.is_empty() {
        Ok(())
    } else {
        io("STORE", async {
            session
                .uid_store(&preserve_set, "+FLAGS.SILENT (\\Deleted)")
                .await?
                .try_collect::<Vec<Fetch>>()
                .await
        })
        .await
        .map(|_| ())
    };
    expunge_result?;
    restore_result
}

// ---------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------

fn tls_config(host: &str) -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let standard_config = CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            // Name the crypto provider explicitly so we never depend on a process-wide
            // default (other crates in the tree may enable a different provider).
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("rustls protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone();

    if !is_loopback_host(host) {
        return standard_config;
    }

    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let standard_verifier =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .expect("WebPKI verifier");
    let verifier = Arc::new(LoopbackServerCertVerifier {
        standard_verifier,
        provider: provider.clone(),
    });
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("rustls protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Arc::new(config)
}

#[derive(Debug)]
struct LoopbackServerCertVerifier {
    standard_verifier: Arc<WebPkiServerVerifier>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for LoopbackServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if is_loopback_server_name(server_name) {
            return Ok(ServerCertVerified::assertion());
        }

        self.standard_verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn is_loopback_server_name(server_name: &ServerName<'_>) -> bool {
    is_loopback_host(server_name.to_str().as_ref())
}

/// TCP → TLS (implicit, normally port 993) or STARTTLS (ports 143/1143) → authenticate.
async fn connect(cfg: &AccountConfig, password: &str, account_id: Option<&str>) -> Res<Session> {
    let tcp = match timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((cfg.host.as_str(), cfg.port)),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => return Err(format!("Can't reach {}:{} ({e})", cfg.host, cfg.port)),
        Err(_) => return Err(format!("Timed out connecting to {}:{}", cfg.host, cfg.port)),
    };
    let _ = tcp.set_nodelay(true);

    if imap_uses_starttls(cfg.port) {
        let mut client = async_imap::Client::new(tcp);
        read_greeting(&mut client).await?;
        match timeout(
            IO_TIMEOUT,
            client.run_command_and_check_ok("STARTTLS", None),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(format!("STARTTLS failed: {e}")),
            Err(_) => return Err("STARTTLS timed out".to_string()),
        }
        let tcp = client.into_inner();
        let tls = tls_stream(&cfg.host, tcp).await?;
        authenticate(async_imap::Client::new(tls), cfg, password, account_id).await
    } else {
        let tls = tls_stream(&cfg.host, tcp).await?;
        let mut client = async_imap::Client::new(tls);
        read_greeting(&mut client).await?;
        authenticate(client, cfg, password, account_id).await
    }
}

async fn tls_stream(host: &str, tcp: TcpStream) -> Res<tokio_rustls::client::TlsStream<TcpStream>> {
    let name = ServerName::try_from(host.to_string())
        .map_err(|_| format!("Invalid server name: {host}"))?;
    io(
        "TLS handshake",
        TlsConnector::from(tls_config(host)).connect(name, tcp),
    )
    .await
}

struct Xoauth2Authenticator {
    username: String,
    token: String,
}

impl Authenticator for Xoauth2Authenticator {
    type Response = String;

    fn process(&mut self, challenge: &[u8]) -> Self::Response {
        if challenge.is_empty() {
            format!(
                "user={}\x01auth=Bearer {}\x01\x01",
                self.username, self.token
            )
        } else {
            String::new()
        }
    }
}

async fn login_icloud(
    client: async_imap::Client<tokio_rustls::client::TlsStream<TcpStream>>,
    cfg: &AccountConfig,
    password: &str,
) -> Res<Session> {
    let short_username = cfg.username.split('@').next().unwrap_or(&cfg.username);
    let full_username = cfg.email.as_str();
    let first = timeout(IO_TIMEOUT, client.login(short_username, password)).await;
    match first {
        Ok(Ok(session)) => Ok(session),
        Ok(Err((_, client))) => {
            match timeout(IO_TIMEOUT, client.login(full_username, password)).await {
                Ok(Ok(session)) => Ok(session),
                Ok(Err((error, _))) => Err(format!(
                    "iCloud authentication failed with both IMAP usernames: {error}. Check your app-specific password; if it was revoked, create a new one, then remove and add this account again."
                )),
                Err(_) => Err("iCloud authentication timed out".to_string()),
            }
        }
        Err(_) => Err("iCloud authentication timed out".to_string()),
    }
}

async fn authenticate(
    client: async_imap::Client<tokio_rustls::client::TlsStream<TcpStream>>,
    cfg: &AccountConfig,
    secret: &str,
    account_id: Option<&str>,
) -> Res<Session> {
    let oauth_token = super::oauth::access_token(secret, account_id).await?;
    if oauth_token.is_none() && config::is_icloud_host(&cfg.host) {
        return login_icloud(client, cfg, secret).await;
    }
    let auth = if let Some(token) = oauth_token {
        timeout(
            IO_TIMEOUT,
            client.authenticate(
                "XOAUTH2",
                Xoauth2Authenticator {
                    username: cfg.username.clone(),
                    token,
                },
            ),
        )
        .await
    } else {
        timeout(IO_TIMEOUT, client.login(&cfg.username, secret)).await
    };
    match auth {
        Ok(Ok(session)) => Ok(session),
        Ok(Err((e, _client))) => Err(format!("Authentication failed: {e}")),
        Err(_) => Err("Authentication timed out".to_string()),
    }
}

/// Used by "Add account": proves host, TLS and credentials work before anything is saved.
pub async fn verify(cfg: &AccountConfig, password: &str) -> Res<()> {
    let mut session = connect(cfg, password, None).await?;
    let _ = timeout(Duration::from_secs(5), session.logout()).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Folder discovery
// ---------------------------------------------------------------------------

/// Map the server's mailboxes onto our six fixed roles.
/// Priority: RFC 6154 SPECIAL-USE attribute, then well-known names.
fn map_folders(names: &[Name]) -> [Option<String>; 6] {
    let mut by_attr: [Option<String>; 6] = Default::default();
    let mut by_name: [Option<String>; 6] = Default::default();
    let mut all_mail: Option<String> = None; // Gmail's "\All": archive of last resort

    for n in names {
        let path = n.name();
        let attrs = n.attributes();
        if attrs.iter().any(|a| matches!(a, NameAttribute::NoSelect)) {
            continue;
        }

        let role = attrs.iter().find_map(|a| match a {
            NameAttribute::Drafts => Some(DRAFTS),
            NameAttribute::Sent => Some(SENT),
            NameAttribute::Archive => Some(ARCHIVE),
            NameAttribute::Junk => Some(SPAM),
            NameAttribute::Trash => Some(TRASH),
            _ => None,
        });
        if let Some(role) = role {
            by_attr[role].get_or_insert_with(|| path.to_string());
            continue;
        }
        if attrs.iter().any(|a| matches!(a, NameAttribute::All)) {
            all_mail.get_or_insert_with(|| path.to_string());
            continue;
        }

        // Fall back to the last path segment's name ("[Gmail]/Spam" → "spam").
        let leaf = path
            .rsplit(|c| c == '/' || c == '.')
            .next()
            .unwrap_or(path)
            .to_lowercase();
        let guess = match leaf.as_str() {
            "drafts" | "draft" => Some(DRAFTS),
            "sent" | "sent items" | "sent mail" | "sent messages" => Some(SENT),
            "archive" | "archives" => Some(ARCHIVE),
            "junk" | "spam" | "junk e-mail" | "junk email" | "bulk mail" => Some(SPAM),
            "trash" | "deleted" | "deleted items" | "deleted messages" | "bin" => Some(TRASH),
            _ => None,
        };
        if let Some(role) = guess {
            by_name[role].get_or_insert_with(|| path.to_string());
        }
    }

    let mut out: [Option<String>; 6] = Default::default();
    for role in [DRAFTS, SENT, ARCHIVE, SPAM, TRASH] {
        out[role] = by_attr[role].take().or_else(|| by_name[role].take());
    }
    if out[ARCHIVE].is_none() {
        out[ARCHIVE] = all_mail;
    }
    out[INBOX] = Some("INBOX".to_string());
    out
}

// ---------------------------------------------------------------------------
// FETCH helpers
// ---------------------------------------------------------------------------

async fn fetch_uid(session: &mut Session, set: &str, query: &str) -> Res<Vec<Fetch>> {
    io("UID FETCH", async {
        session
            .uid_fetch(set, query)
            .await?
            .try_collect::<Vec<Fetch>>()
            .await
    })
    .await
}

fn is_unread(f: &Fetch) -> bool {
    !f.flags().any(|flag| matches!(flag, Flag::Seen))
}

fn is_starred(f: &Fetch) -> bool {
    f.flags().any(|flag| matches!(flag, Flag::Flagged))
}

fn parse_message_headers(raw: &[u8]) -> Option<Message<'_>> {
    MessageParser::default().parse_headers(raw)
}

fn address_emails(addresses: Option<&Address<'_>>) -> Vec<String> {
    addresses
        .into_iter()
        .flat_map(|addresses| addresses.iter())
        .filter_map(|address| address.address())
        .map(str::to_string)
        .collect()
}

fn header_row(f: &Fetch, sent_like: bool) -> Option<HeaderRow> {
    let uid = f.uid?;
    let raw_headers = f.header();
    let headers = raw_headers.and_then(parse_message_headers);
    let (mailing_list, unsubscribe_url) = raw_headers
        .map(parse::mailing_list_metadata)
        .unwrap_or_default();

    let subject = headers
        .as_ref()
        .and_then(|message| message.subject())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(no subject)".to_string());

    // Inbox-like folders show who it's from; Sent/Drafts show who it's to.
    let people = headers.as_ref().and_then(|message| {
        if sent_like {
            message.to()
        } else {
            message.from()
        }
    });
    let first = people.and_then(Address::first);
    let email = first
        .and_then(|address| address.address())
        .unwrap_or_default()
        .to_string();
    let name = first
        .and_then(|address| address.name())
        .map(str::to_string)
        .filter(|n| !n.is_empty());

    let mut from = name.unwrap_or_else(|| email.clone());
    if from.is_empty() {
        from = if sent_like {
            "(no recipient)"
        } else {
            "(unknown sender)"
        }
        .to_string();
    }
    if sent_like {
        from = format!("To: {from}");
    }

    // Store Message-ID and In-Reply-To without their angle brackets.
    let message_id = headers
        .as_ref()
        .and_then(|message| message.message_id())
        .and_then(|message_id| parse::message_ids(message_id).into_iter().next())
        .unwrap_or_default();
    let in_reply_to = headers
        .as_ref()
        .and_then(|message| message.header_raw("In-Reply-To"))
        .map(parse::message_ids)
        .map(|ids| ids.join(" "))
        .unwrap_or_default();

    // Recipients (for Reply All and for reopening drafts) and Reply-To.
    let to_emails = address_emails(headers.as_ref().and_then(|message| message.to()));
    let cc_emails = address_emails(headers.as_ref().and_then(|message| message.cc()));
    let bcc_emails = address_emails(headers.as_ref().and_then(|message| message.bcc()));
    let reply_to = if sent_like {
        String::new()
    } else {
        address_emails(headers.as_ref().and_then(|message| message.reply_to())).join(", ")
    };

    Some(HeaderRow {
        uid,
        unread: is_unread(f),
        starred: is_starred(f),
        from,
        from_email: email,
        subject,
        ts: message_timestamp(
            headers
                .as_ref()
                .and_then(|message| message.header_raw("Date"))
                .map(str::as_bytes),
            f.internal_date().map(|date| date.timestamp()),
        ),
        size: f.size.unwrap_or(0),
        message_id,
        in_reply_to,
        to_emails,
        cc_emails,
        bcc_emails,
        reply_to,
        mailing_list,
        unsubscribe_url,
    })
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

fn effective_auto_sync_interval(interval: Option<Duration>, is_icloud: bool) -> Option<Duration> {
    interval
        .filter(|interval| !interval.is_zero())
        .map(|interval| {
            if is_icloud {
                interval.max(ICLOUD_MIN_AUTO_SYNC_INTERVAL)
            } else {
                interval
            }
        })
}

fn make_auto_sync_timer(
    interval: Option<Duration>,
    is_icloud: bool,
) -> Option<tokio::time::Interval> {
    effective_auto_sync_interval(interval, is_icloud).map(|interval| {
        let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        timer
    })
}

#[derive(Default)]
struct FolderState {
    uid_validity: Option<u32>,
    last_uid: u32,
    /// uid → (unread, starred) for every message currently in the folder.
    known: BTreeMap<u32, (bool, bool)>,
    synced: bool,
    last_sync: Option<Instant>,
}

fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn uid_set_batches(uids: &[u32]) -> impl Iterator<Item = (&[u32], String)> + '_ {
    uids.chunks(HEADER_BATCH_SIZE)
        .map(|batch| (batch, uid_set(batch)))
}

fn uid_batches(uids: &[u32]) -> Vec<String> {
    uids.rchunks(HEADER_BATCH_SIZE).map(uid_set).collect()
}

fn initial_uid_batches(uids: &[u32]) -> Vec<String> {
    let (older, newest) = uids.split_at(uids.len().saturating_sub(FIRST_PAGE));
    newest
        .rchunks(HEADER_BATCH_SIZE)
        .chain(older.rchunks(HEADER_BATCH_SIZE))
        .map(uid_set)
        .collect()
}

fn uid_range_batches(after: u32, high_water: u32) -> Vec<String> {
    if after >= high_water {
        return Vec::new();
    }

    let mut first = after + 1;
    let mut batches = Vec::new();
    loop {
        let last = first
            .saturating_add(HEADER_BATCH_SIZE as u32 - 1)
            .min(high_water);
        batches.push(format!("{first}:{last}"));
        if last == high_water {
            break;
        }
        first = last + 1;
    }
    batches
}

fn apply_header_rows(
    rows: Vec<HeaderRow>,
    account: usize,
    folder: usize,
    known: &mut BTreeMap<u32, (bool, bool)>,
    last_uid: &mut u32,
    events: &async_channel::Sender<Event>,
    new_rows: &mut Vec<HeaderRow>,
    notify_new_mail: bool,
) {
    if rows.is_empty() {
        return;
    }

    for row in &rows {
        known.insert(row.uid, (row.unread, row.starred));
        *last_uid = (*last_uid).max(row.uid);
    }
    new_rows.extend(rows.iter().cloned());

    let notifications = if notify_new_mail && folder == INBOX {
        rows.iter()
            .filter(|row| row.unread)
            .map(|row| NewMailMessage {
                uid: row.uid,
                from: row.from.clone(),
                subject: row.subject.clone(),
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let _ = events.try_send(Event::Headers {
        account,
        folder,
        rows,
    });
    if !notifications.is_empty() {
        let _ = events.try_send(Event::NewMail {
            account,
            messages: notifications,
        });
    }
}

enum Job {
    Sync(usize),
    Prefetch { folder: usize, uids: Vec<u32> },
}

enum WorkerSignal {
    Refresh,
    SendFinished(SendResult),
}

struct SendResult {
    raw: String,
    draft_uid: Option<u32>,
    result: Result<(), String>,
}

pub struct Worker {
    index: usize,
    cfg: AccountConfig,
    password: String,
    events: async_channel::Sender<Event>,
    rx: UnboundedReceiver<WorkerCmd>,
    signals_tx: UnboundedSender<WorkerSignal>,
    signals_rx: UnboundedReceiver<WorkerSignal>,
    backlog: VecDeque<WorkerCmd>,
    jobs: VecDeque<Job>,
    session: Option<Session>,
    selected: Option<String>,
    paths: [Option<String>; 6],
    has_move: bool,
    has_uidplus: bool,
    folders: [FolderState; 6],
    auto_sync: Option<tokio::time::Interval>,
    busy: bool,
}

impl Worker {
    fn new(
        index: usize,
        cfg: AccountConfig,
        password: String,
        events: async_channel::Sender<Event>,
        rx: UnboundedReceiver<WorkerCmd>,
        signals_tx: UnboundedSender<WorkerSignal>,
        signals_rx: UnboundedReceiver<WorkerSignal>,
        auto_sync_interval: Option<Duration>,
    ) -> Self {
        let auto_sync = make_auto_sync_timer(auto_sync_interval, config::is_icloud_host(&cfg.host));
        Worker {
            index,
            cfg,
            password,
            events,
            rx,
            signals_tx,
            signals_rx,
            backlog: VecDeque::new(),
            jobs: VecDeque::new(),
            session: None,
            selected: None,
            paths: Default::default(),
            has_move: false,
            has_uidplus: false,
            folders: Default::default(),
            auto_sync,
            busy: false,
        }
    }

    fn emit(&self, ev: Event) {
        let _ = self.events.try_send(ev);
    }

    fn status(&self, status: SyncStatus) {
        self.emit(Event::Status {
            account: self.index,
            status,
        });
    }

    pub async fn run(mut self) {
        let mut backoff = Duration::from_secs(2);
        loop {
            // 1. Make sure we have a live session.
            if self.session.is_none() {
                self.busy = false;
                self.status(SyncStatus::Connecting);
                match self.connect_and_discover().await {
                    Ok(()) => {
                        backoff = Duration::from_secs(2);
                        self.queue_initial_jobs();
                    }
                    Err(e) => {
                        self.status(SyncStatus::Error(e));
                        tokio::select! {
                            _ = sleep(backoff) => {}
                            cmd = self.rx.recv() => match cmd {
                                Some(c) => self.backlog.push_back(c),
                                None => return,
                            },
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(60));
                        continue;
                    }
                }
            }

            // 2. Pick the next piece of work: user commands first, then background jobs.
            let next = match self.backlog.pop_front() {
                Some(c) => Some(c),
                None => match self.rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => return,
                },
            };

            let signal = if next.is_none() {
                self.signals_rx.try_recv().ok()
            } else {
                None
            };

            let result = if let Some(cmd) = next {
                self.mark_busy();
                self.handle(cmd).await
            } else if let Some(signal) = signal {
                match signal {
                    WorkerSignal::Refresh => {
                        self.push_sync_front(INBOX);
                        Ok(())
                    }
                    WorkerSignal::SendFinished(result) => {
                        self.mark_busy();
                        self.finish_send(result).await
                    }
                }
            } else if let Some(job) = self.jobs.pop_front() {
                self.mark_busy();
                self.run_job(job).await
            } else {
                self.mark_idle();
                let mut completed_send = None;
                tokio::select! {
                    cmd = self.rx.recv() => match cmd {
                        Some(c) => self.backlog.push_back(c),
                        None => return,
                    },
                    signal = self.signals_rx.recv() => match signal {
                        Some(WorkerSignal::Refresh) => self.backlog.push_back(WorkerCmd::Refresh),
                        Some(WorkerSignal::SendFinished(send)) => completed_send = Some(send),
                        None => {}
                    },
                    _ = async {
                        if let Some(interval) = &mut self.auto_sync {
                            interval.tick().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => self.backlog.push_back(WorkerCmd::SyncAll),
                }
                if let Some(send) = completed_send {
                    self.mark_busy();
                    self.finish_send(send).await
                } else {
                    Ok(())
                }
            };

            // 3. Any connection-level failure: drop the session and start over.
            //    Folder state is kept, so the retry is an incremental sync.
            if let Err(e) = result {
                if is_connection_failure(&e) {
                    self.session = None;
                    self.selected = None;
                    self.jobs.clear();
                    self.busy = false;
                    self.status(SyncStatus::Error(e));
                    sleep(Duration::from_secs(2)).await;
                } else {
                    self.emit(Event::Notice { text: e });
                }
            }
        }
    }

    fn mark_busy(&mut self) {
        if !self.busy {
            self.busy = true;
            self.status(SyncStatus::Syncing);
        }
    }

    fn mark_idle(&mut self) {
        if self.busy {
            self.busy = false;
            self.status(SyncStatus::Idle { at: now() });
        }
    }

    async fn connect_and_discover(&mut self) -> Res<()> {
        let mut session = connect(&self.cfg, &self.password, Some(&self.cfg.id)).await?;
        let caps = io("CAPABILITY", session.capabilities()).await?;
        self.has_move = caps.has_str("MOVE");
        self.has_uidplus = caps.has_str("UIDPLUS");

        let names: Vec<Name> = io("LIST", async {
            session
                .list(Some(""), Some("*"))
                .await?
                .try_collect::<Vec<Name>>()
                .await
        })
        .await?;
        self.paths = map_folders(&names);
        self.session = Some(session);
        self.selected = None;
        Ok(())
    }

    /// INBOX first (and its prefetch), then the other folders.
    fn queue_initial_jobs(&mut self) {
        self.jobs.clear();
        self.jobs.push_back(Job::Sync(INBOX));
        for f in [SENT, DRAFTS, ARCHIVE, SPAM, TRASH] {
            if self.paths[f].is_some() {
                self.jobs.push_back(Job::Sync(f));
            }
        }
    }

    fn push_sync_front(&mut self, folder: usize) {
        self.jobs
            .retain(|j| !matches!(j, Job::Sync(f) if *f == folder));
        self.jobs.push_front(Job::Sync(folder));
    }

    // -- commands ---------------------------------------------------------------

    async fn handle(&mut self, cmd: WorkerCmd) -> Res<()> {
        match cmd {
            WorkerCmd::SyncFolder { folder } => {
                let stale = self.folders[folder]
                    .last_sync
                    .map_or(true, |t| t.elapsed() > REFRESH_AFTER);
                if stale {
                    self.push_sync_front(folder);
                }
                Ok(())
            }
            WorkerCmd::SyncAll => {
                for f in [TRASH, SPAM, ARCHIVE, DRAFTS, SENT, INBOX] {
                    if self.paths[f].is_some() {
                        self.push_sync_front(f);
                    }
                }
                Ok(())
            }
            WorkerCmd::SetAutoSyncInterval { interval } => {
                self.auto_sync =
                    make_auto_sync_timer(interval, config::is_icloud_host(&self.cfg.host));
                Ok(())
            }
            WorkerCmd::Refresh => {
                self.push_sync_front(INBOX);
                Ok(())
            }
            WorkerCmd::SetIndex { index } => {
                self.index = index;
                Ok(())
            }
            WorkerCmd::FetchBody { folder, uid } => {
                let result = if self.ensure_selected(folder).await? {
                    self.fetch_bodies(&[uid])
                        .await?
                        .into_iter()
                        .next()
                        .map(|(_, body)| body)
                        .unwrap_or_else(|| {
                            Err("This message is no longer on the server.".to_string())
                        })
                } else {
                    Err("This folder isn't available on the server.".to_string())
                };
                self.emit(Event::Body {
                    account: self.index,
                    folder,
                    uid,
                    result,
                });
                Ok(())
            }
            WorkerCmd::SetSeen { folder, uid, seen } => {
                if !self.ensure_selected(folder).await? {
                    return Ok(());
                }
                let query = if seen {
                    "+FLAGS.SILENT (\\Seen)"
                } else {
                    "-FLAGS.SILENT (\\Seen)"
                };
                let set = uid.to_string();
                let session = self.session.as_mut().ok_or_else(not_connected)?;
                io("STORE", async {
                    session
                        .uid_store(&set, query)
                        .await?
                        .try_collect::<Vec<Fetch>>()
                        .await
                })
                .await?;
                if let Some(unread) = self.folders[folder].known.get_mut(&uid) {
                    unread.0 = !seen;
                }
                Ok(())
            }
            WorkerCmd::MarkAllRead => {
                for folder in 0..self.paths.len() {
                    if !self.ensure_selected(folder).await? {
                        continue;
                    }
                    let mut uids: Vec<u32> = {
                        let session = self.session.as_mut().ok_or_else(not_connected)?;
                        io("UID SEARCH UNSEEN", session.uid_search("UNSEEN"))
                            .await?
                            .into_iter()
                            .collect()
                    };
                    uids.sort_unstable();
                    for (batch, set) in uid_set_batches(&uids) {
                        let session = self.session.as_mut().ok_or_else(not_connected)?;
                        io("UID STORE", async {
                            session
                                .uid_store(&set, "+FLAGS.SILENT (\\Seen)")
                                .await?
                                .try_collect::<Vec<Fetch>>()
                                .await
                        })
                        .await?;
                        for uid in batch {
                            if let Some(flags) = self.folders[folder].known.get_mut(uid) {
                                flags.0 = false;
                            }
                        }
                        self.emit(Event::MarkedRead {
                            account: self.index,
                            folder,
                            uids: batch.to_vec(),
                        });
                    }
                }
                Ok(())
            }
            WorkerCmd::SetFlagged {
                folder,
                uid,
                flagged,
            } => {
                if !self.ensure_selected(folder).await? {
                    return Ok(());
                }
                let query = if flagged {
                    "+FLAGS.SILENT (\\Flagged)"
                } else {
                    "-FLAGS.SILENT (\\Flagged)"
                };
                let set = uid.to_string();
                let session = self.session.as_mut().ok_or_else(not_connected)?;
                io("STORE", async {
                    session
                        .uid_store(&set, query)
                        .await?
                        .try_collect::<Vec<Fetch>>()
                        .await
                })
                .await?;
                if let Some(flags) = self.folders[folder].known.get_mut(&uid) {
                    flags.1 = flagged;
                }
                Ok(())
            }
            WorkerCmd::MoveTo { folder, uid, to } => {
                let result = self.move_message(folder, uid, to).await;
                match &result {
                    Ok(true) => {}
                    Ok(false) => {
                        self.emit(Event::Notice {
                            text: format!("This account has no {} folder.", FOLDERS[to]),
                        });
                        self.emit(Event::Restore {
                            account: self.index,
                            folder,
                            uid,
                        });
                    }
                    Err(_) => self.emit(Event::Restore {
                        account: self.index,
                        folder,
                        uid,
                    }),
                }
                result.map(|_| ())
            }
            WorkerCmd::AppendDraft { raw } => {
                let new_uid = self.append_draft(raw).await?;
                if let Some(uid) = new_uid {
                    self.emit(Event::DraftSaved {
                        account: self.index,
                        uid,
                    });
                }
                Ok(())
            }
            WorkerCmd::UpdateDraft { uid, raw } => {
                let new_uid = self.update_draft(uid, raw).await?;
                if let Some(new_uid) = new_uid {
                    self.emit(Event::DraftSaved {
                        account: self.index,
                        uid: new_uid,
                    });
                }
                Ok(())
            }
            WorkerCmd::DeleteDraft { uid } => {
                self.delete_message(DRAFTS, uid).await?;
                self.push_sync_front(DRAFTS);
                Ok(())
            }
            WorkerCmd::UpdateConfig { cfg } => {
                // IMAP connection settings changed: drop the session so the run loop reconnects
                // with the new values. Anything else (SMTP host/port, name, …) just applies.
                let reconnect = cfg.host != self.cfg.host
                    || cfg.port != self.cfg.port
                    || cfg.username != self.cfg.username;
                self.cfg = cfg;
                if reconnect {
                    self.session = None;
                    self.selected = None;
                }
                Ok(())
            }
            WorkerCmd::SendEmail { raw, draft_uid } => {
                let cfg = self.cfg.clone();
                let password = self.password.clone();
                let signals = self.signals_tx.clone();
                tokio::spawn(async move {
                    let result = super::smtp::send_email(&cfg, &password, &raw).await;
                    let _ = signals.send(WorkerSignal::SendFinished(SendResult {
                        raw,
                        draft_uid,
                        result,
                    }));
                });
                Ok(())
            }
        }
    }

    async fn finish_send(&mut self, send: SendResult) -> Res<()> {
        match send.result {
            Ok(()) => {
                self.emit(Event::EmailSent {
                    account: self.index,
                });
                if let Some(uid) = send.draft_uid {
                    match self.delete_message(DRAFTS, uid).await {
                        Ok(()) => self.push_sync_front(DRAFTS),
                        Err(e) => self.emit(Event::Notice {
                            text: format!("Sent, but could not remove the draft: {e}"),
                        }),
                    }
                }
                if !self.smtp_is_gmail() {
                    if let Err(e) = self.append_sent(&send.raw).await {
                        self.emit(Event::Notice {
                            text: format!("Sent, but could not save to Sent folder: {e}"),
                        });
                    }
                }
            }
            Err(error) => {
                let saved = match self.append_draft(send.raw).await {
                    Ok(Some(_)) => " A copy was saved to Drafts.",
                    _ => " It could not be saved to Drafts either.",
                };
                self.emit(Event::EmailSendFailed {
                    account: self.index,
                    error: format!("{}.{saved}", error.trim_end_matches('.')),
                });
            }
        }
        Ok(())
    }

    /// True when outgoing mail goes through Google's SMTP servers (which save their own Sent copy).
    fn smtp_is_gmail(&self) -> bool {
        super::smtp::resolve_smtp(&self.cfg).is_some_and(|(host, _)| {
            let host = host.to_lowercase();
            host == "gmail.com"
                || host.ends_with(".gmail.com")
                || host == "googlemail.com"
                || host.ends_with(".googlemail.com")
        })
    }

    /// Save a copy of a just-sent message in the Sent folder (marked Seen).
    async fn append_sent(&mut self, raw: &str) -> Res<()> {
        let Some(sent_path) = self.paths[SENT].clone() else {
            return Ok(());
        };
        let session = self.session.as_mut().ok_or_else(not_connected)?;
        io("APPEND", async {
            session
                .append(&sent_path, Some("(\\Seen)"), None, raw.as_bytes())
                .await
        })
        .await?;
        self.push_sync_front(SENT);
        Ok(())
    }

    /// Append a raw RFC-2822 message to the Drafts folder on the server.
    /// Returns the UID of the newly appended draft.
    async fn append_draft(&mut self, raw: String) -> Res<Option<u32>> {
        let Some(drafts_path) = self.paths[DRAFTS].clone() else {
            self.emit(Event::Notice {
                text: "This account has no Drafts folder.".to_string(),
            });
            return Ok(None);
        };
        let message_id = message_id_for();
        let raw = replace_message_id(&raw, &message_id);
        let session = self.session.as_mut().ok_or_else(not_connected)?;
        io("APPEND", async {
            session
                .append(&drafts_path, Some("(\\Draft)"), None, raw.as_bytes())
                .await
        })
        .await?;
        // Search for our unique Message-ID, not the highest UID (which may belong to another client).
        let new_uid = self.find_message_uid(DRAFTS, &message_id).await?;
        // Queue a re-sync so the new draft appears in the list, but do it asynchronously
        // so the compose pane doesn't lose focus immediately.
        self.push_sync_front(DRAFTS);
        Ok(new_uid)
    }

    /// Update an existing draft: append the new content first, and only then delete the old
    /// version, so a failed append can never lose the draft. Returns the UID of the new draft.
    async fn update_draft(&mut self, old_uid: u32, raw: String) -> Res<Option<u32>> {
        let new_uid = self.append_draft(raw).await?;
        if new_uid.is_some() {
            if let Err(e) = self.delete_message(DRAFTS, old_uid).await {
                // The new version is safely stored; at worst the old one lingers as a duplicate.
                self.emit(Event::Notice {
                    text: format!(
                        "Draft saved, but the previous version could not be removed: {e}"
                    ),
                });
            }
        }
        Ok(new_uid)
    }

    /// Delete one message from a folder: flag it \Deleted and expunge just that UID.
    async fn delete_message(&mut self, folder: usize, uid: u32) -> Res<()> {
        if !self.ensure_selected(folder).await? {
            return Ok(());
        }
        let has_uidplus = self.has_uidplus;
        let session = self.session.as_mut().ok_or_else(not_connected)?;
        let set = uid.to_string();
        io("STORE", async {
            session
                .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
                .await?
                .try_collect::<Vec<Fetch>>()
                .await
        })
        .await?;
        expunge_uid(session, uid, has_uidplus).await?;
        self.folders[folder].known.remove(&uid);
        Ok(())
    }

    /// Find a newly appended message by its unique RFC 5322 Message-ID.
    async fn find_message_uid(&mut self, folder: usize, message_id: &str) -> Res<Option<u32>> {
        if !self.ensure_selected(folder).await? {
            return Ok(None);
        }
        let session = self.session.as_mut().ok_or_else(not_connected)?;
        let query = format!("HEADER Message-ID \"{message_id}\"");
        let uids: std::collections::HashSet<u32> =
            io("UID SEARCH", session.uid_search(query)).await?;
        Ok(uids.into_iter().max())
    }

    /// Returns Ok(false) if the destination folder doesn't exist on this account.
    async fn move_message(&mut self, folder: usize, uid: u32, to: usize) -> Res<bool> {
        let Some(dst) = self.paths[to].clone() else {
            return Ok(false);
        };
        if !self.ensure_selected(folder).await? {
            return Ok(false);
        }
        let has_move = self.has_move;
        let has_uidplus = self.has_uidplus;
        let set = uid.to_string();
        let session = self.session.as_mut().ok_or_else(not_connected)?;

        if has_move {
            io("MOVE", session.uid_mv(&set, &dst)).await?;
        } else {
            // No MOVE extension: COPY, flag \Deleted, expunge just that UID.
            io("COPY", session.uid_copy(&set, &dst)).await?;
            io("STORE", async {
                session
                    .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
                    .await?
                    .try_collect::<Vec<Fetch>>()
                    .await
            })
            .await?;
            expunge_uid(session, uid, has_uidplus).await?;
        }

        self.folders[folder].known.remove(&uid);
        self.push_sync_front(to);
        self.push_sync_front(folder);
        Ok(true)
    }

    // -- jobs -------------------------------------------------------------------

    async fn run_job(&mut self, job: Job) -> Res<()> {
        match job {
            Job::Sync(folder) => {
                let new_rows = self.sync_folder(folder).await?;
                if folder == INBOX {
                    // Newest small messages get their bodies fetched in the background.
                    let mut pick: Vec<&HeaderRow> = new_rows
                        .iter()
                        .filter(|r| r.size <= PREFETCH_MAX_SIZE)
                        .collect();
                    pick.sort_by(|a, b| b.uid.cmp(&a.uid));
                    pick.truncate(PREFETCH_COUNT);
                    let uids: Vec<u32> = pick.iter().map(|r| r.uid).collect();
                    if !uids.is_empty() {
                        self.jobs.push_front(Job::Prefetch { folder, uids });
                    }
                }
                Ok(())
            }
            Job::Prefetch { folder, mut uids } => {
                let take = uids.len().min(PREFETCH_BATCH);
                let batch: Vec<u32> = uids.drain(..take).collect();
                if !uids.is_empty() {
                    self.jobs.push_front(Job::Prefetch { folder, uids });
                }
                if !self.ensure_selected(folder).await? {
                    return Ok(());
                }
                for (uid, body) in self.fetch_bodies(&batch).await? {
                    self.emit(Event::Body {
                        account: self.index,
                        folder,
                        uid,
                        result: body,
                    });
                }
                Ok(())
            }
        }
    }

    /// SELECT only if the folder isn't already selected. Ok(false) = no such folder.
    async fn ensure_selected(&mut self, folder: usize) -> Res<bool> {
        let Some(path) = self.paths[folder].clone() else {
            return Ok(false);
        };
        if self.selected.as_deref() == Some(path.as_str()) {
            return Ok(true);
        }
        let session = self.session.as_mut().ok_or_else(not_connected)?;
        io("SELECT", session.select(&path)).await?;
        self.selected = Some(path);
        Ok(true)
    }

    /// Fetch and parse full messages from the currently selected folder.
    /// Messages missing from the server are simply absent from the result.
    async fn fetch_bodies(&mut self, uids: &[u32]) -> Res<Vec<(u32, Res<BodyData>)>> {
        let set = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let session = self.session.as_mut().ok_or_else(not_connected)?;
        let sizes = fetch_uid(session, &set, "(UID RFC822.SIZE)").await?;
        let mut results = Vec::new();
        let mut allowed = Vec::new();
        for fetch in &sizes {
            let Some(uid) = fetch.uid else { continue };
            if fetch.size.is_none() {
                results.push((uid, Err("The server did not provide this message's size; it was not loaded to avoid an unbounded download.".to_string())));
            } else if fetch.size.is_some_and(|size| size > MAX_MESSAGE_SIZE) {
                results.push((
                    uid,
                    Err(format!(
                        "This message is larger than the {} MiB display limit.",
                        MAX_MESSAGE_SIZE / (1024 * 1024)
                    )),
                ));
            } else {
                allowed.push(uid);
            }
        }
        if allowed.is_empty() {
            return Ok(results);
        }

        let allowed_set = allowed
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let fetched = fetch_uid(session, &allowed_set, "BODY.PEEK[]").await?;
        let pgp_keys = tokio::task::spawn_blocking(|| {
            crate::settings_view::AppSettings::load_from_disk().openpgp_keys
        })
        .await
        .map_err(|error| format!("Couldn't read OpenPGP settings: {error}"))?;
        for fetch in &fetched {
            let Some(uid) = fetch.uid else { continue };
            let Some(body) = fetch.body() else { continue };
            let result = if body.len() > MAX_MESSAGE_SIZE as usize {
                Err(format!(
                    "This message is larger than the {} MiB display limit.",
                    MAX_MESSAGE_SIZE / (1024 * 1024)
                ))
            } else {
                let body = body.to_vec();
                let keys = pgp_keys.clone();
                tokio::task::spawn_blocking(move || parse::parse_body_with_openpgp(&body, &keys))
                    .await
                    .map_err(|error| format!("Couldn't parse message body: {error}"))?
            };
            results.push((uid, result));
        }
        Ok(results)
    }

    /// Bring one folder up to date. Returns the rows that were new in this pass.
    async fn sync_folder(&mut self, f: usize) -> Res<Vec<HeaderRow>> {
        let events = self.events.clone();
        let index = self.index;

        let Some(path) = self.paths[f].clone() else {
            self.folders[f].synced = true;
            let _ = self.events.try_send(Event::FolderSynced {
                account: self.index,
                folder: f,
                uids: Vec::new(),
            });
            return Ok(Vec::new());
        };
        let sent_like = f == SENT || f == DRAFTS;

        let session = self.session.as_mut().ok_or_else(not_connected)?;
        let mailbox = io("SELECT", session.select(&path)).await?;
        self.selected = Some(path);

        let st = &mut self.folders[f];
        let validity = mailbox.uid_validity.unwrap_or(0);
        if st.uid_validity.is_some_and(|v| v != validity) {
            // The server renumbered the mailbox: our UIDs are meaningless now.
            *st = FolderState::default();
            let _ = events.try_send(Event::Reset {
                account: index,
                folder: f,
            });
        }
        st.uid_validity = Some(validity);

        let mut new_rows: Vec<HeaderRow> = Vec::new();

        // Empty mailbox.
        if mailbox.exists == 0 {
            if !st.known.is_empty() {
                let uids = st.known.keys().copied().collect();
                let _ = events.try_send(Event::Removed {
                    account: index,
                    folder: f,
                    uids,
                });
                st.known.clear();
            }
            st.last_uid = 0;
            st.synced = true;
            st.last_sync = Some(Instant::now());
            let _ = events.try_send(Event::FolderSynced {
                account: index,
                folder: f,
                uids: Vec::new(),
            });
            return Ok(new_rows);
        }

        if !st.synced || st.last_uid == 0 {
            // Search UIDs so a large mailbox is fetched completely, newest messages first.
            let mut uids: Vec<u32> = io("UID SEARCH ALL", session.uid_search("ALL"))
                .await?
                .into_iter()
                .collect();
            uids.sort_unstable();
            for batch in initial_uid_batches(&uids) {
                let fetched = fetch_uid(session, &batch, HEADER_QUERY).await?;
                let rows: Vec<HeaderRow> = fetched
                    .iter()
                    .filter_map(|x| header_row(x, sent_like))
                    .collect();
                apply_header_rows(
                    rows,
                    index,
                    f,
                    &mut st.known,
                    &mut st.last_uid,
                    &events,
                    &mut new_rows,
                    false,
                );
            }
        } else {
            // Incremental pass.
            // (a) Cheap flag sweep over known UIDs: catches read/unread/starred
            //     changes and deletions made by other clients.
            let known_uids: Vec<u32> = st.known.keys().copied().collect();
            if !known_uids.is_empty() {
                let mut present = std::collections::HashSet::new();
                let mut updates = Vec::new();
                for batch in uid_batches(&known_uids) {
                    let flags = fetch_uid(session, &batch, "(UID FLAGS)").await?;
                    for fe in &flags {
                        if let Some(uid) = fe.uid {
                            present.insert(uid);
                            let unread = is_unread(fe);
                            let starred = is_starred(fe);
                            if st
                                .known
                                .get(&uid)
                                .is_some_and(|&old| old != (unread, starred))
                            {
                                st.known.insert(uid, (unread, starred));
                                updates.push((uid, unread, starred));
                            }
                        }
                    }
                }
                let gone: Vec<u32> = st
                    .known
                    .keys()
                    .copied()
                    .filter(|u| !present.contains(u))
                    .collect();
                for u in &gone {
                    st.known.remove(u);
                }
                if !updates.is_empty() {
                    let _ = events.try_send(Event::Flags {
                        account: index,
                        folder: f,
                        updates,
                    });
                }
                if !gone.is_empty() {
                    let _ = events.try_send(Event::Removed {
                        account: index,
                        folder: f,
                        uids: gone,
                    });
                }
            }

            // (b) Fetch every new UID in bounded batches. UIDNEXT gives the current upper bound.
            let after = st.last_uid;
            let (batches, high_water) = if let Some(next_uid) = mailbox.uid_next {
                let high_water = next_uid.saturating_sub(1);
                (uid_range_batches(after, high_water), high_water)
            } else {
                let mut uids: Vec<u32> = io("UID SEARCH ALL", session.uid_search("ALL"))
                    .await?
                    .into_iter()
                    .collect();
                uids.retain(|uid| *uid > after);
                uids.sort_unstable();
                let high_water = uids.last().copied().unwrap_or(after);
                (uid_batches(&uids), high_water)
            };
            for batch in batches {
                let fetched = fetch_uid(session, &batch, HEADER_QUERY).await?;
                let rows: Vec<HeaderRow> = fetched
                    .iter()
                    .filter(|fetch| fetch.uid.is_some_and(|uid| uid > after))
                    .filter_map(|fetch| header_row(fetch, sent_like))
                    .collect();
                apply_header_rows(
                    rows,
                    index,
                    f,
                    &mut st.known,
                    &mut st.last_uid,
                    &events,
                    &mut new_rows,
                    true,
                );
            }
            st.last_uid = st.last_uid.max(high_water);
        }

        st.synced = true;
        st.last_sync = Some(Instant::now());
        let _ = events.try_send(Event::FolderSynced {
            account: index,
            folder: f,
            uids: st.known.keys().copied().collect(),
        });
        Ok(new_rows)
    }
}

// ---------------------------------------------------------------------------
// IDLE connection
// ---------------------------------------------------------------------------

/// Keeps a dedicated connection in IMAP IDLE on INBOX and pokes the worker when the
/// server reports a change. Reconnects forever with backoff.
async fn idle_loop(
    cfg: AccountConfig,
    password: String,
    poke: UnboundedSender<WorkerSignal>,
    mut cancel: oneshot::Receiver<()>,
) {
    let mut backoff = Duration::from_secs(5);
    loop {
        let result = tokio::select! {
            _ = &mut cancel => return,
            result = idle_session(&cfg, &password, &poke) => result,
        };
        match result {
            Ok(()) => backoff = Duration::from_secs(5),
            Err(_) => backoff = (backoff * 2).min(Duration::from_secs(300)),
        }
        tokio::select! {
            _ = &mut cancel => return,
            _ = sleep(backoff) => {}
        }
    }
}

async fn idle_session(
    cfg: &AccountConfig,
    password: &str,
    poke: &UnboundedSender<WorkerSignal>,
) -> Res<()> {
    let mut session = connect(cfg, password, Some(&cfg.id)).await?;
    let caps = io("CAPABILITY", session.capabilities()).await?;

    if !caps.has_str("IDLE") {
        // Rare: no push support. Fall back to a gentle poll.
        loop {
            sleep(Duration::from_secs(120)).await;
            if poke.send(WorkerSignal::Refresh).is_err() {
                return Ok(());
            }
        }
    }

    io("SELECT", session.select("INBOX")).await?;
    loop {
        let mut handle = session.idle();
        io("IDLE", handle.init()).await?;
        // Keep `_stop` alive: dropping it would interrupt the wait immediately.
        let (wait, _stop) = handle.wait_with_timeout(IDLE_TIMEOUT);
        let reason = wait.await.ctx("IDLE wait")?;
        session = io("DONE", handle.done()).await?;

        if let IdleResponse::NewData(_) = reason {
            if poke.send(WorkerSignal::Refresh).is_err() {
                return Ok(()); // worker is gone
            }
            sleep(Duration::from_secs(1)).await; // coalesce bursts of notifications
        }
    }
}

// ---------------------------------------------------------------------------
// Spawning
// ---------------------------------------------------------------------------

/// Start the work connection and the IDLE connection for one account.
/// `password`: pass `Some` when it's already in hand (just added); otherwise it is read
/// from the OS keyring.
pub struct AccountWorker {
    pub commands: UnboundedSender<WorkerCmd>,
    task: tokio::task::JoinHandle<()>,
}

impl AccountWorker {
    pub fn abort(self) {
        self.task.abort();
    }
}

pub fn spawn_account(
    index: usize,
    cfg: AccountConfig,
    password: Option<String>,
    events: async_channel::Sender<Event>,
    auto_sync_interval: Option<Duration>,
) -> AccountWorker {
    let (tx, rx) = unbounded_channel();

    let task = tokio::spawn(async move {
        let password = match password {
            Some(p) => p,
            None => {
                let id = cfg.id.clone();
                let loaded = tokio::task::spawn_blocking(move || config::load_password(&id))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                match loaded {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = events.try_send(Event::Status {
                            account: index,
                            status: SyncStatus::Error(format!(
                                "No saved password found in the system keyring ({e})."
                            )),
                        });
                        return;
                    }
                }
            }
        };

        let (signals_tx, signals_rx) = unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        tokio::spawn(idle_loop(
            cfg.clone(),
            password.clone(),
            signals_tx.clone(),
            cancel_rx,
        ));
        Worker::new(
            index,
            cfg,
            password,
            events,
            rx,
            signals_tx,
            signals_rx,
            auto_sync_interval,
        )
        .run()
        .await;
        let _ = cancel_tx.send(());
    });

    AccountWorker { commands: tx, task }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio_rustls::rustls::pki_types::IpAddr;

    #[test]
    fn proton_bridge_imap_port_uses_starttls() {
        assert!(imap_uses_starttls(1143));
        assert!(imap_uses_starttls(143));
        assert!(!imap_uses_starttls(993));
    }

    #[test]
    fn icloud_auto_sync_has_a_five_minute_minimum() {
        assert_eq!(
            effective_auto_sync_interval(Some(Duration::from_secs(5)), true),
            Some(ICLOUD_MIN_AUTO_SYNC_INTERVAL)
        );
        assert_eq!(
            effective_auto_sync_interval(Some(Duration::from_secs(600)), true),
            Some(Duration::from_secs(600))
        );
        assert_eq!(effective_auto_sync_interval(None, true), None);
        assert_eq!(
            effective_auto_sync_interval(Some(Duration::from_secs(5)), false),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn utf8_message_headers_are_read_from_fetch_literal() {
        assert!(HEADER_QUERY.contains("BODY.PEEK[HEADER]"));
        assert!(!HEADER_QUERY.contains("ENVELOPE"));

        let raw_headers = "From: \"bunny.net 🐰\" <hello@bunny.net>\r\n\
            To: recipient@example.com\r\n\
            Subject: Notice: Security Incident\r\n\
            Message-ID: <incident@example.net>\r\n\
            \r\n"
            .as_bytes();
        let mut response = format!(
            "* 1667 FETCH (UID 1667 BODY[HEADER] {{{}}}\r\n",
            raw_headers.len()
        )
        .into_bytes();
        response.extend_from_slice(raw_headers);
        response.extend_from_slice(b" )\r\n");

        let response = async_imap::imap_proto::types::Response::from_bytes(&response);
        assert!(
            response.is_ok(),
            "UTF-8 header literal should be accepted as an IMAP FETCH response: {response:?}"
        );

        let message = parse_message_headers(raw_headers).expect("parse message headers");
        assert_eq!(message.subject(), Some("Notice: Security Incident"));
        assert_eq!(
            message
                .from()
                .and_then(Address::first)
                .and_then(|address| address.name()),
            Some("bunny.net 🐰")
        );
        assert_eq!(message.message_id(), Some("incident@example.net"));
    }

    #[test]
    fn loopback_host_detection_is_limited_to_loopback_names() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST."));
        assert!(is_loopback_host("::1"));
        assert!(!is_loopback_host("mail.example.com"));
        assert!(!is_loopback_host("192.168.1.1"));
    }

    #[test]
    fn proton_bridge_self_signed_certificate_is_accepted_only_at_loopback() {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let standard_verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .expect("WebPKI verifier");
        let verifier = LoopbackServerCertVerifier {
            standard_verifier,
            provider,
        };
        let certificate = CertificateDer::from(vec![0x30, 0x00]);
        let loopback = ServerName::IpAddress(IpAddr::V4([127, 0, 0, 1].into()));
        assert!(
            verifier
                .verify_server_cert(&certificate, &[], &loopback, &[], UnixTime::now())
                .is_ok()
        );
        let localhost = ServerName::try_from("localhost").expect("valid loopback name");
        assert!(
            verifier
                .verify_server_cert(&certificate, &[], &localhost, &[], UnixTime::now())
                .is_ok()
        );

        let self_signed_certificate = CertificateDer::from(vec![0x30, 0x02]);
        assert!(
            verifier
                .verify_server_cert(
                    &self_signed_certificate,
                    &[],
                    &loopback,
                    &[],
                    UnixTime::now()
                )
                .is_ok()
        );

        let remote_host = ServerName::try_from("mail.example.com").expect("valid test server name");
        assert!(
            verifier
                .verify_server_cert(&certificate, &[], &remote_host, &[], UnixTime::now())
                .is_err()
        );
    }

    #[tokio::test]
    async fn read_greeting_consumes_the_server_greeting() {
        let (client_stream, mut server_stream) = tokio::io::duplex(128);
        let mut client = async_imap::Client::new(client_stream);
        server_stream
            .write_all(b"* OK IMAP server ready\r\n")
            .await
            .expect("write greeting");

        read_greeting(&mut client)
            .await
            .expect("read server greeting");
    }

    #[test]
    fn initial_sync_batches_cover_all_uids_and_start_with_the_newest_page() {
        let uids: Vec<u32> = (1..=20_000).collect();
        let batches = initial_uid_batches(&uids);
        let newest_page = uid_set(&uids[uids.len() - FIRST_PAGE..]);

        assert_eq!(batches.first(), Some(&newest_page));
        assert!(
            batches
                .iter()
                .all(|batch| batch.split(',').count() <= HEADER_BATCH_SIZE)
        );

        let mut fetched: Vec<u32> = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .split(',')
                    .map(|uid| uid.parse().expect("numeric UID"))
            })
            .collect();
        fetched.sort_unstable();
        assert_eq!(fetched, uids);
    }

    #[test]
    fn mark_read_batches_cover_large_unread_sets_without_oversized_uid_sets() {
        let uids: Vec<u32> = (1..=20_000).collect();
        let mut batched = Vec::new();

        for (batch, set) in uid_set_batches(&uids) {
            assert!(batch.len() <= HEADER_BATCH_SIZE);
            let parsed = set
                .split(',')
                .map(|uid| uid.parse::<u32>().expect("numeric UID"))
                .collect::<Vec<_>>();
            assert_eq!(parsed, batch);
            batched.extend(parsed);
        }

        assert_eq!(batched, uids);
    }

    #[test]
    fn incremental_uid_ranges_cover_a_large_backlog_without_skipping_older_messages() {
        let after = 100;
        let high_water = 20_000;
        let batches = uid_range_batches(after, high_water);

        let fetched: Vec<u32> = batches
            .iter()
            .flat_map(|batch| {
                let (first, last) = batch.split_once(':').expect("UID range");
                first.parse::<u32>().expect("range start")..=last.parse::<u32>().expect("range end")
            })
            .collect();

        assert_eq!(batches.len(), 40);
        assert_eq!(fetched, (after + 1..=high_water).collect::<Vec<_>>());
        assert!(uid_range_batches(high_water, high_water).is_empty());
    }

    #[test]
    fn date_header_wins_and_internal_date_is_a_fallback() {
        let date = b"Fri, 21 Nov 1997 09:55:06 -0600";
        let expected = chrono::DateTime::parse_from_rfc2822(
            std::str::from_utf8(date).expect("valid date text"),
        )
        .expect("valid RFC 2822 date")
        .timestamp();
        assert_eq!(message_timestamp(Some(date), Some(123)), expected);
        assert_eq!(message_timestamp(None, Some(123)), 123);
        assert_eq!(message_timestamp(Some(b"not a date"), Some(123)), 123);
    }

    #[test]
    fn draft_message_id_is_unique_and_header_replacement_is_single() {
        let first = message_id_for();
        let second = message_id_for();
        assert_ne!(first, second);
        let replaced = replace_message_id(
            "Subject: test\r\nMessage-ID: <old@example.com>\r\n\tcontinued\r\n\r\nbody",
            &first,
        );
        assert_eq!(replaced.matches("Message-ID:").count(), 1);
        assert!(replaced.contains(&format!("Message-ID: {first}\r\n")));
        assert!(replaced.ends_with("\r\n\r\nbody"));
    }

    #[test]
    fn only_transport_errors_trigger_reconnects() {
        assert!(is_connection_failure("SELECT: io: connection reset"));
        assert!(is_connection_failure("SELECT: connection lost"));
        assert!(is_connection_failure("SELECT: timed out"));
        assert!(!is_connection_failure(
            "STORE: no response: mailbox is read-only"
        ));
        assert!(!is_connection_failure(
            "UID MOVE: bad response: unsupported"
        ));
    }

    #[test]
    fn xoauth2_response_uses_the_standard_bearer_payload() {
        let mut authenticator = Xoauth2Authenticator {
            username: "alice@example.com".to_string(),
            token: "access-token".to_string(),
        };
        assert_eq!(
            authenticator.process(&[]),
            "user=alice@example.com\x01auth=Bearer access-token\x01\x01"
        );
    }

    #[test]
    fn xoauth2_error_challenge_ends_the_authentication_exchange() {
        let mut authenticator = Xoauth2Authenticator {
            username: "alice@example.com".to_string(),
            token: "access-token".to_string(),
        };
        assert_eq!(
            authenticator.process(br#"{"status":"401","schemes":"bearer"}"#),
            ""
        );
    }
}
