//! Mail backend: account config, IMAP workers, and the command/event types that
//! connect them to the UI.
//!
//! Architecture (all I/O lives off the UI thread):
//!
//! ```text
//!   UI thread (Freya)                       "photon-mail-io" thread (tokio)
//!   ─────────────────                       ───────────────────────────────
//!   AppState ── Command ──────────────────▶ manager ──▶ Worker (1 per account)
//!      ▲                                                  │  work connection: sync, bodies, flags, moves
//!      └──────────── Event (async_channel) ◀──────────────┤
//!                                                         └─ idle task: 2nd connection, IMAP IDLE on INBOX
//! ```

pub mod config;
pub mod discovery;
pub mod engine;
pub(crate) mod formatting;
pub(crate) mod google_oauth;
mod imap;
pub(crate) mod microsoft_oauth;
mod oauth;
pub mod parse;
pub mod quoting;
mod smtp;

pub use config::AccountConfig;
pub use engine::Engine;

use std::sync::Arc;

use crate::data::MailContentType;

// Folder slots. These match the order of `data::FOLDERS` so the existing sidebar and
// Ctrl+1..6 shortcuts keep working. Each account maps its server mailboxes onto these
// six roles (via RFC 6154 SPECIAL-USE attributes, falling back to common names).
pub const INBOX: usize = 0;
pub const DRAFTS: usize = 1;
pub const SENT: usize = 2;
pub const ARCHIVE: usize = 3;
pub const SPAM: usize = 4;
pub const TRASH: usize = 5;

#[derive(Clone, PartialEq)]
pub enum SyncStatus {
    Connecting,
    Syncing,
    /// Unix timestamp of the last completed sync pass.
    Idle {
        at: i64,
    },
    Error(String),
}

/// Everything the message list needs, fetched without touching message bodies.
#[derive(Clone)]
pub struct HeaderRow {
    pub uid: u32,
    pub unread: bool,
    pub starred: bool,
    /// Sender name (or "To: …" for Sent/Drafts).
    pub from: String,
    pub from_email: String,
    pub subject: String,
    /// RFC 5322 Date header as a unix timestamp, falling back to IMAP INTERNALDATE.
    pub ts: i64,
    pub size: u32,
    /// RFC 5322 Message-ID from the ENVELOPE, angle brackets removed.
    pub message_id: String,
    /// RFC 5322 In-Reply-To from the ENVELOPE: space-separated ids, angle brackets removed.
    pub in_reply_to: String,
    /// All To / Cc / Bcc addresses (bare `user@host`, group markers skipped).
    pub to_emails: Vec<String>,
    pub cc_emails: Vec<String>,
    pub bcc_emails: Vec<String>,
    /// Reply-To addresses, comma-separated. Empty when the header is absent, and always
    /// empty in Sent/Drafts (where it would just point back at the user).
    pub reply_to: String,
    /// Whether RFC mailing-list headers were present.
    pub mailing_list: bool,
    /// Safe URI from the `List-Unsubscribe` header, if one was advertised.
    pub unsubscribe_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMailMessage {
    pub uid: u32,
    pub from: String,
    pub subject: String,
}

/// Metadata about a single email attachment.
#[derive(Clone, Debug, PartialEq)]
pub struct AttachmentInfo {
    /// Suggested filename from Content-Disposition or Content-Type.
    pub name: String,
    /// Size in bytes of the decoded attachment data.
    pub size: usize,
    /// MIME content type (e.g. "application/pdf").
    pub content_type: String,
    /// Decoded binary data of the attachment, if inlined with the body.
    pub data: Option<Vec<u8>>,
    /// Content-ID (without angle brackets) for inline parts referenced as `cid:` from the HTML.
    pub content_id: Option<String>,
}

#[derive(Clone)]
pub struct BodyData {
    pub content_type: MailContentType,
    pub text: Arc<str>,
    /// Original RFC 822 bytes, retained for the message source inspector.
    pub source: Arc<[u8]>,
    pub preview: String,
    /// Attachments found in the message.
    pub attachments: Vec<AttachmentInfo>,
    /// Ids from the References header (angle brackets removed), oldest first.
    pub references: Vec<String>,
    /// False for OpenPGP-protected content, which must not be written to the disk cache.
    pub cacheable: bool,
}

/// Worker → UI.
pub enum Event {
    Status {
        account: usize,
        status: SyncStatus,
    },
    /// New or updated rows (upsert by uid).
    Headers {
        account: usize,
        folder: usize,
        rows: Vec<HeaderRow>,
    },
    /// Marks the end of a successful folder sync and lists the UIDs retained by the worker.
    FolderSynced {
        account: usize,
        folder: usize,
        uids: Vec<u32>,
    },
    /// Newly received unread messages, emitted only after the initial inbox sync.
    NewMail {
        account: usize,
        messages: Vec<NewMailMessage>,
    },
    /// Flag changes made elsewhere: (uid, unread, starred).
    Flags {
        account: usize,
        folder: usize,
        updates: Vec<(u32, bool, bool)>,
    },
    /// Messages successfully marked read by an account-wide request.
    MarkedRead {
        account: usize,
        folder: usize,
        uids: Vec<u32>,
    },
    /// Messages that no longer exist on the server.
    Removed {
        account: usize,
        folder: usize,
        uids: Vec<u32>,
    },
    /// UIDVALIDITY changed: every cached uid in this folder is meaningless.
    Reset {
        account: usize,
        folder: usize,
    },
    /// A move failed; bring the optimistically removed message back.
    Restore {
        account: usize,
        folder: usize,
        uid: u32,
    },
    Body {
        account: usize,
        folder: usize,
        uid: u32,
        result: Result<BodyData, String>,
    },
    Notice {
        text: String,
    },
    AccountAdded {
        cfg: AccountConfig,
    },
    AccountRemoved {
        index: usize,
    },
    AddAccountFailed {
        error: String,
    },
    /// A draft was saved on the server; `uid` is the (possibly new) UID of the draft.
    DraftSaved {
        account: usize,
        uid: u32,
    },
    /// Email was sent successfully.
    EmailSent {
        account: usize,
    },
    /// Email sending failed.
    EmailSendFailed {
        account: usize,
        error: String,
    },
}

/// UI → one account's worker.
pub enum WorkerCmd {
    /// Sync a folder if it has never been synced or is stale.
    SyncFolder {
        folder: usize,
    },
    /// Re-sync every folder now.
    SyncAll,
    /// Change the periodic sync interval for this worker; `None` disables it.
    SetAutoSyncInterval {
        interval: Option<std::time::Duration>,
    },
    /// Incremental INBOX sync (sent by the IDLE task).
    Refresh,
    /// Update the account index after an earlier account was removed.
    SetIndex {
        index: usize,
    },
    FetchBody {
        folder: usize,
        uid: u32,
    },
    SetSeen {
        folder: usize,
        uid: u32,
        seen: bool,
    },
    /// Mark every unread message in every mapped mailbox as read.
    MarkAllRead,
    SetFlagged {
        folder: usize,
        uid: u32,
        flagged: bool,
    },
    MoveTo {
        folder: usize,
        uid: u32,
        to: usize,
    },
    /// Append a new draft message to the Drafts folder on the server.
    AppendDraft {
        raw: String,
    },
    /// Update an existing draft: append the new content, then delete the old one (by UID).
    UpdateDraft {
        uid: u32,
        raw: String,
    },
    /// Delete a draft from the Drafts folder (e.g. it moved to another account).
    DeleteDraft {
        uid: u32,
    },
    /// Send an email via SMTP. `raw` is the RFC-2822 message. If the message was being edited
    /// as a draft, `draft_uid` is that draft's UID; it is deleted once the send succeeds.
    /// If sending fails, a copy of the message is saved to Drafts so nothing is lost.
    SendEmail {
        raw: String,
        draft_uid: Option<u32>,
    },
    /// Apply changed account settings (SMTP host/port, …) to this running worker.
    UpdateConfig {
        cfg: AccountConfig,
    },
}

/// UI → manager.
pub enum Command {
    Account {
        account: usize,
        cmd: WorkerCmd,
    },
    AddAccount {
        cfg: AccountConfig,
        password: String,
    },
    /// Update an existing account's config (e.g. SMTP settings) and persist to disk.
    UpdateAccount {
        index: usize,
        cfg: AccountConfig,
    },
    RemoveAccount {
        index: usize,
    },
    /// Update periodic syncing for every running account worker.
    SetAutoSyncInterval {
        interval: Option<std::time::Duration>,
    },
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
