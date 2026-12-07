//! UI-side mail model. One `Store` holds every account and every message header we
//! know about; `AppState` keeps it in a single Freya `State` and the list/reader
//! components read from it. Removed messages are tombstoned until periodic compaction,
//! which returns an index map so `AppState::selected` remains valid.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crate::{
    cache::{CachedAttachment, CachedBody, CachedEmail, EmailCache},
    data::{DEMO_ACCOUNTS, DEMO_MAILS, MailContentType},
    labels::{AssignedLabel, CustomLabel},
    mail::{
        AccountConfig, AttachmentInfo, BodyData, Event, HeaderRow, SyncStatus, parse::fmt_date,
    },
    theme::{ACCOUNT_COLORS, Rgb},
};

const MAX_CACHED_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_MAIL_RECORDS: usize = 1_200;
const MAX_PERSISTED_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Account {
    pub id: String,
    /// Display name shown in the sidebar (account label).
    pub name: String,
    /// Sender display name — the name recipients see in the From header.
    pub sender_name: String,
    pub addr: String,
    pub host: String,
    pub color: Rgb,
    pub status: SyncStatus,
    /// Fixed "synced X ago" text for demo accounts (they never sync).
    demo_sync: Option<String>,
}

impl Account {
    pub fn sync_label(&self) -> String {
        if let Some(s) = &self.demo_sync {
            return format!("Synced {s}");
        }
        match &self.status {
            SyncStatus::Connecting => "Connecting…".to_string(),
            SyncStatus::Syncing => "Syncing…".to_string(),
            SyncStatus::Idle { at } => format!("Synced {}", ago(*at)),
            SyncStatus::Error(e) => format!("Error: {e}"),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self.status, SyncStatus::Error(_))
    }
}

fn ago(at: i64) -> String {
    let secs = (crate::mail::now() - at).max(0);
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86400),
    }
}

#[derive(Clone)]
pub enum BodyState {
    NotLoaded,
    Loading,
    Loaded {
        content_type: MailContentType,
        text: Arc<str>,
        source: Arc<[u8]>,
    },
    Failed(String),
}

#[derive(Clone)]
pub struct Mail {
    pub account: usize,
    pub folder: usize,
    /// IMAP UID within (account, folder). 0 for demo mail.
    pub uid: u32,
    pub unread: bool,
    pub starred: bool,
    pub from: String,
    pub from_email: String,
    /// Recipient (populated for Sent/Drafts; empty for Inbox).
    pub to: String,
    /// All To recipients, comma-separated bare addresses (empty for demo mail without any).
    pub to_email: String,
    /// All Cc / Bcc recipients, comma-separated bare addresses.
    pub cc_email: String,
    pub bcc_email: String,
    /// Reply-To addresses, comma-separated; empty when the sender set none.
    pub reply_to: String,
    pub mailing_list: bool,
    pub unsubscribe_url: Option<String>,
    pub subject: String,
    pub preview: String,
    pub body: BodyState,
    pub(crate) body_cacheable: bool,
    /// Attachments found in the message body.
    pub attachments: Vec<AttachmentInfo>,
    pub date: String,
    /// For sorting; higher = newer.
    pub ts: i64,
    /// RFC 5322 Message-ID (without angle brackets). Used for In-Reply-To/References.
    pub message_id: String,
    /// RFC 5322 In-Reply-To: space-separated ids, without angle brackets.
    pub in_reply_to: String,
    /// Ids from the References header (without angle brackets), oldest first. Known once the
    /// body has been loaded.
    pub references: Vec<String>,
    /// IDs of custom labels assigned by their current rules.
    pub custom_label_ids: HashSet<u64>,
    /// Rule revision last evaluated for each custom label, including non-matches.
    pub label_rule_revisions: HashMap<u64, u64>,
    /// Tombstone: deleted or moved away. Kept so indices stay stable.
    pub removed: bool,
    pub(crate) body_cache_stamp: u64,
}

/// What the sidebar footer should say.
pub enum Summary {
    NoAccounts,
    Error(String),
    Notice(String),
    Syncing,
    Synced,
}

#[derive(Clone, Copy, PartialEq)]
pub enum NoticeSeverity {
    Info,
    Error,
}

#[derive(Default)]
pub struct Store {
    pub accounts: Vec<Account>,
    pub mails: Vec<Mail>,
    custom_labels: Vec<CustomLabel>,
    index: HashMap<(usize, usize, u32), usize>,
    pub demo: bool,
    /// Current informational or error notice shown in the footer.
    notice: Option<(String, NoticeSeverity, u64)>,
    notice_revision: u64,
    /// Set by a failed "Add account"; shown on the form.
    pub add_error: Option<String>,
    /// Set when sending fails; shown as a dismissible banner until the user closes it.
    pub send_error: Option<String>,
    body_cache_clock: u64,
}

/// A cache snapshot being built a few mails at a time.
pub struct CacheSnapshotBuilder {
    order: Vec<(usize, usize, u32)>,
    cursor: usize,
    body_bytes_left: usize,
    emails: Vec<CachedEmail>,
}

impl CacheSnapshotBuilder {
    pub fn finish(self) -> EmailCache {
        EmailCache::new(self.emails)
    }
}

impl Store {
    /// Real accounts from disk. Each starts as "Connecting…" until its worker reports.
    pub fn from_configs(configs: &[AccountConfig]) -> Self {
        let mut store = Store::default();
        for cfg in configs {
            store.push_account(cfg);
        }
        store
    }

    /// The built-in placeholder accounts and mail (`--demo`).
    pub fn demo() -> Self {
        let accounts = DEMO_ACCOUNTS
            .iter()
            .map(|a| Account {
                id: a.addr.to_string(),
                name: a.name.to_string(),
                sender_name: a.name.to_string(),
                addr: a.addr.to_string(),
                host: "demo".to_string(),
                color: a.color,
                status: SyncStatus::Idle { at: 0 },
                demo_sync: Some(a.sync.to_string()),
            })
            .collect();
        let mails = DEMO_MAILS
            .iter()
            .map(|m| Mail {
                account: m.account,
                folder: m.folder,
                uid: 0,
                unread: m.unread,
                starred: false,
                from: m.from.to_string(),
                from_email: m.from_email.to_string(),
                to: m.to.to_string(),
                to_email: m.to_email.to_string(),
                cc_email: String::new(),
                bcc_email: String::new(),
                reply_to: String::new(),
                mailing_list: false,
                unsubscribe_url: None,
                subject: m.subject.to_string(),
                preview: m.preview.to_string(),
                body: BodyState::Loaded {
                    content_type: m.content_type,
                    text: Arc::from(m.body),
                    source: Arc::from(&b""[..]),
                },
                body_cacheable: true,
                attachments: Vec::new(),
                date: m.date.to_string(),
                ts: m.ts as i64,
                message_id: String::new(),
                in_reply_to: String::new(),
                references: Vec::new(),
                custom_label_ids: HashSet::new(),
                label_rule_revisions: HashMap::new(),
                removed: false,
                body_cache_stamp: 0,
            })
            .collect();
        Store {
            accounts,
            mails,
            demo: true,
            ..Store::default()
        }
    }

    fn push_account(&mut self, cfg: &AccountConfig) {
        let color = cfg
            .color
            .unwrap_or(ACCOUNT_COLORS[self.accounts.len() % ACCOUNT_COLORS.len()]);
        self.accounts.push(Account {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            sender_name: cfg.sender_name.clone(),
            addr: cfg.email.clone(),
            host: cfg.host.clone(),
            color,
            status: SyncStatus::Connecting,
            demo_sync: None,
        });
    }

    // -- queries ----------------------------------------------------------------

    pub fn summary(&self) -> Summary {
        if self.accounts.is_empty() {
            return Summary::NoAccounts;
        }
        if let Some((text, severity, _)) = &self.notice {
            return match severity {
                NoticeSeverity::Info => Summary::Notice(text.clone()),
                NoticeSeverity::Error => Summary::Error(text.clone()),
            };
        }
        if let Some(a) = self.accounts.iter().find(|a| a.is_error()) {
            return Summary::Error(format!("{}: sync problem", a.name));
        }
        let busy = self
            .accounts
            .iter()
            .any(|a| matches!(a.status, SyncStatus::Connecting | SyncStatus::Syncing));
        if busy {
            Summary::Syncing
        } else {
            Summary::Synced
        }
    }

    pub fn set_notice(&mut self, text: impl Into<String>, severity: NoticeSeverity) -> u64 {
        self.notice_revision = self.notice_revision.wrapping_add(1);
        self.notice = Some((text.into(), severity, self.notice_revision));
        self.notice_revision
    }

    pub fn clear_notice_if_revision(&mut self, revision: u64) {
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, _, current)| *current == revision)
        {
            self.notice = None;
        }
    }

    // -- mutation ---------------------------------------------------------------

    /// Apply a worker event. Returns true if it added an account.
    pub fn apply(&mut self, event: Event) -> bool {
        match event {
            Event::Status { account, status } => {
                if let Some(a) = self.accounts.get_mut(account) {
                    a.status = status;
                }
            }
            Event::Headers {
                account,
                folder,
                rows,
            } => {
                for row in rows {
                    self.upsert(account, folder, row);
                }
            }
            Event::FolderSynced {
                account,
                folder,
                uids,
            } => {
                let present: HashSet<u32> = uids.into_iter().collect();
                let removed: Vec<usize> = self
                    .mails
                    .iter()
                    .enumerate()
                    .filter(|(_, mail)| {
                        mail.account == account
                            && mail.folder == folder
                            && mail.uid != 0
                            && !present.contains(&mail.uid)
                    })
                    .map(|(index, _)| index)
                    .collect();
                for index in removed {
                    self.remove_payload(index);
                }
                self.index.retain(|&(a, f, uid), _| {
                    a != account || f != folder || present.contains(&uid)
                });
            }
            Event::Flags {
                account,
                folder,
                updates,
            } => {
                for (uid, unread, starred) in updates {
                    if let Some(&i) = self.index.get(&(account, folder, uid)) {
                        self.mails[i].unread = unread;
                        self.mails[i].starred = starred;
                    }
                }
            }
            Event::MarkedRead {
                account,
                folder,
                uids,
            } => {
                for uid in uids {
                    if let Some(&i) = self.index.get(&(account, folder, uid)) {
                        self.mails[i].unread = false;
                    }
                }
            }
            Event::Removed {
                account,
                folder,
                uids,
            } => {
                for uid in uids {
                    if let Some(&i) = self.index.get(&(account, folder, uid)) {
                        self.remove_payload(i);
                    }
                }
            }
            Event::Reset { account, folder } => {
                for m in self.mails.iter_mut() {
                    if m.account == account && m.folder == folder {
                        m.body = BodyState::NotLoaded;
                        m.body_cacheable = true;
                        m.attachments.clear();
                        m.references.clear();
                        m.body_cache_stamp = 0;
                    }
                }
            }
            Event::Restore {
                account,
                folder,
                uid,
            } => {
                if let Some(&i) = self.index.get(&(account, folder, uid)) {
                    self.mails[i].removed = false;
                }
            }
            Event::Body {
                account,
                folder,
                uid,
                result,
            } => {
                if let Some(&i) = self.index.get(&(account, folder, uid)) {
                    match result {
                        Ok(BodyData {
                               content_type,
                               text,
                               source,
                               preview,
                               attachments,
                               references,
                               cacheable,
                           }) => {
                            let body_unsubscribe_url =
                                if cacheable && content_type == MailContentType::Html {
                                    crate::mail::parse::body_unsubscribe_url(&text)
                                } else {
                                    None
                                };
                            self.body_cache_clock = self.body_cache_clock.wrapping_add(1);
                            let stamp = self.body_cache_clock;
                            let m = &mut self.mails[i];
                            if cacheable && !preview.is_empty() {
                                m.preview = preview;
                            } else if !cacheable {
                                m.preview = "OpenPGP-encrypted message".to_string();
                            }
                            m.body_cacheable = cacheable;
                            m.body = BodyState::Loaded {
                                content_type,
                                text,
                                source,
                            };
                            m.attachments = attachments;
                            m.references = references;
                            if let Some(url) = body_unsubscribe_url {
                                m.mailing_list = true;
                                if m.unsubscribe_url.is_none() {
                                    m.unsubscribe_url = Some(url);
                                }
                            }
                            m.body_cache_stamp = stamp;
                            self.enforce_body_cache_budget();
                        }
                        Err(e) => self.mails[i].body = BodyState::Failed(e),
                    }
                }
            }
            Event::Notice { text } => {
                self.set_notice(text, NoticeSeverity::Error);
            }
            Event::AccountAdded { cfg } => {
                self.push_account(&cfg);
                self.add_error = None;
                return true;
            }
            Event::AccountRemoved { index } => {
                if index >= self.accounts.len() {
                    return false;
                }
                self.accounts.remove(index);
                for mail_index in 0..self.mails.len() {
                    if self.mails[mail_index].account == index {
                        self.remove_payload(mail_index);
                    } else if self.mails[mail_index].account > index {
                        self.mails[mail_index].account -= 1;
                    }
                }
                self.index.clear();
                for (mail_index, mail) in self.mails.iter().enumerate() {
                    if !mail.removed && mail.uid != 0 {
                        self.index
                            .insert((mail.account, mail.folder, mail.uid), mail_index);
                    }
                }
            }
            Event::AddAccountFailed { error } => self.add_error = Some(error),
            Event::DraftSaved { .. } => {
                // Handled by the event pump in state.rs, nothing to do in the store.
            }
            Event::EmailSent { .. } => {
                // Cleared in state.rs event pump to show a success notice.
            }
            Event::EmailSendFailed { .. } => {
                // Cleared in state.rs event pump to show an error notice.
            }
            Event::NewMail { .. } => {
                // Handled by the event pump in state.rs to show a desktop notification.
            }
        }
        false
    }

    /// Current index of the mail with this identity, in O(1).
    pub fn index_of(&self, account: usize, folder: usize, uid: u32) -> Option<usize> {
        self.index.get(&(account, folder, uid)).copied()
    }

    fn upsert(&mut self, account: usize, folder: usize, row: HeaderRow) {
        let key = (account, folder, row.uid);
        if let Some(&i) = self.index.get(&key) {
            let to = if matches!(folder, crate::mail::DRAFTS | crate::mail::SENT) {
                row.from
                    .strip_prefix("To: ")
                    .unwrap_or(&row.from)
                    .to_string()
            } else {
                String::new()
            };
            let to_email = row.to_emails.join(", ");
            let m = &mut self.mails[i];
            let label_inputs_changed = m.from != row.from
                || m.from_email != row.from_email
                || m.to != to
                || m.to_email != to_email
                || m.subject != row.subject;
            m.unread = row.unread;
            m.starred = row.starred;
            m.removed = false;
            m.from = row.from;
            m.from_email = row.from_email;
            m.to = to;
            m.to_email = to_email;
            m.cc_email = row.cc_emails.join(", ");
            m.bcc_email = row.bcc_emails.join(", ");
            m.reply_to = row.reply_to;
            m.mailing_list |= row.mailing_list;
            if row.unsubscribe_url.is_some() {
                m.unsubscribe_url = row.unsubscribe_url;
            }
            m.subject = row.subject;
            m.date = fmt_date(row.ts);
            m.ts = row.ts;
            m.message_id = row.message_id;
            m.in_reply_to = row.in_reply_to;
            if label_inputs_changed {
                self.evaluate_mail_labels(i);
            }
            return;
        }
        let to = if matches!(folder, crate::mail::DRAFTS | crate::mail::SENT) {
            row.from
                .strip_prefix("To: ")
                .unwrap_or(&row.from)
                .to_string()
        } else {
            String::new()
        };
        self.mails.push(Mail {
            account,
            folder,
            uid: row.uid,
            unread: row.unread,
            starred: row.starred,
            from: row.from,
            from_email: row.from_email,
            to,
            to_email: row.to_emails.join(", "),
            cc_email: row.cc_emails.join(", "),
            bcc_email: row.bcc_emails.join(", "),
            reply_to: row.reply_to,
            mailing_list: row.mailing_list,
            unsubscribe_url: row.unsubscribe_url,
            subject: row.subject,
            preview: String::new(),
            body: BodyState::NotLoaded,
            body_cacheable: true,
            attachments: Vec::new(),
            date: fmt_date(row.ts),
            ts: row.ts,
            message_id: row.message_id,
            in_reply_to: row.in_reply_to,
            references: Vec::new(),
            custom_label_ids: HashSet::new(),
            label_rule_revisions: HashMap::new(),
            removed: false,
            body_cache_stamp: 0,
        });
        self.index.insert(key, self.mails.len() - 1);
        self.evaluate_mail_labels(self.mails.len() - 1);
    }

    pub fn set_custom_labels(&mut self, labels: &[CustomLabel]) {
        let previous = std::mem::replace(&mut self.custom_labels, labels.to_vec());
        let active_ids: HashSet<u64> = labels.iter().map(|label| label.id).collect();
        for mail in &mut self.mails {
            mail.custom_label_ids.retain(|id| active_ids.contains(id));
            mail.label_rule_revisions
                .retain(|id, _| active_ids.contains(id));
            for label in labels {
                let rule_changed = previous
                    .iter()
                    .find(|old| old.id == label.id)
                    .is_none_or(|old| !old.rule_matches(label) || old.revision != label.revision);
                let stale = rule_changed
                    || mail.label_rule_revisions.get(&label.id) != Some(&label.revision);
                if stale {
                    if label.matches(mail) {
                        mail.custom_label_ids.insert(label.id);
                    } else {
                        mail.custom_label_ids.remove(&label.id);
                    }
                    mail.label_rule_revisions.insert(label.id, label.revision);
                }
            }
        }
    }

    pub fn labels_for_mail(&self, index: usize) -> Vec<AssignedLabel> {
        let Some(mail) = self.mails.get(index) else {
            return Vec::new();
        };
        self.custom_labels
            .iter()
            .filter(|label| mail.custom_label_ids.contains(&label.id))
            .map(CustomLabel::assignment)
            .collect()
    }

    fn evaluate_mail_labels(&mut self, index: usize) {
        for label in self.custom_labels.clone() {
            self.evaluate_mail_label(index, &label);
        }
    }

    fn evaluate_mail_label(&mut self, index: usize, label: &CustomLabel) {
        let Some(mail) = self.mails.get(index) else {
            return;
        };
        let matches = label.matches(mail);
        let mail = &mut self.mails[index];
        if matches {
            mail.custom_label_ids.insert(label.id);
        } else {
            mail.custom_label_ids.remove(&label.id);
        }
        mail.label_rule_revisions.insert(label.id, label.revision);
    }

    pub fn restore_cache(
        &mut self,
        cache: EmailCache,
        synced_folders: &HashSet<(usize, usize)>,
        reset_folders: &HashSet<(usize, usize)>,
    ) {
        let account_indices: HashMap<&str, usize> = self
            .accounts
            .iter()
            .enumerate()
            .map(|(index, account)| (account.id.as_str(), index))
            .collect();
        for cached in cache.emails {
            let Some(&account) = account_indices.get(cached.account_id.as_str()) else {
                continue;
            };
            let folder_key = (account, cached.folder);
            if cached.uid == 0
                || cached.folder >= crate::data::FOLDERS.len()
                || synced_folders.contains(&folder_key)
                || reset_folders.contains(&folder_key)
            {
                continue;
            }
            let key = (account, cached.folder, cached.uid);
            if self.index.contains_key(&key) {
                continue;
            }
            let mut mailing_list = cached.mailing_list;
            let mut unsubscribe_url = cached.unsubscribe_url;
            let (body, attachments) = match cached.body {
                Some(body) => {
                    self.body_cache_clock = self.body_cache_clock.wrapping_add(1);
                    if body.content_type == MailContentType::Html
                        && let Some(url) = crate::mail::parse::body_unsubscribe_url(&body.text)
                    {
                        mailing_list = true;
                        if unsubscribe_url.is_none() {
                            unsubscribe_url = Some(url);
                        }
                    }
                    let attachments = body
                        .attachments
                        .into_iter()
                        .map(|attachment| AttachmentInfo {
                            name: attachment.name,
                            size: attachment.size,
                            content_type: attachment.content_type,
                            data: attachment.data,
                            content_id: attachment.content_id,
                        })
                        .collect();
                    (
                        BodyState::Loaded {
                            content_type: body.content_type,
                            text: Arc::from(body.text),
                            source: Arc::from(body.source),
                        },
                        attachments,
                    )
                }
                None => (BodyState::NotLoaded, Vec::new()),
            };
            self.mails.push(Mail {
                account,
                folder: cached.folder,
                uid: cached.uid,
                unread: cached.unread,
                starred: cached.starred,
                from: cached.from,
                from_email: cached.from_email,
                to: cached.to,
                to_email: cached.to_email,
                cc_email: cached.cc_email,
                bcc_email: cached.bcc_email,
                reply_to: cached.reply_to,
                mailing_list,
                unsubscribe_url,
                subject: cached.subject,
                preview: cached.preview,
                body,
                body_cacheable: true,
                attachments,
                date: cached.date,
                ts: cached.ts,
                message_id: cached.message_id,
                in_reply_to: cached.in_reply_to,
                references: cached.references,
                custom_label_ids: cached.custom_label_ids.into_iter().collect(),
                label_rule_revisions: cached.label_rule_revisions,
                removed: false,
                body_cache_stamp: self.body_cache_clock,
            });
            self.index.insert(key, self.mails.len() - 1);
        }
        self.enforce_body_cache_budget();
    }

    /// The whole cache in one go. Fine for tests and small stores; the app uses the
    /// incremental builder below so a big mailbox never stalls the UI.
    pub fn cache_snapshot(&self) -> EmailCache {
        let mut builder = self.begin_cache_snapshot();
        while !self.advance_cache_snapshot(&mut builder, usize::MAX) {}
        builder.finish()
    }

    /// Starts an incremental cache snapshot: fixes the (newest first) order of the mails to
    /// save. Mails are identified by (account, folder, uid) rather than index, so removals
    /// and compaction while the snapshot is being built cannot point it at the wrong mail.
    pub fn begin_cache_snapshot(&self) -> CacheSnapshotBuilder {
        let mut order: Vec<(i64, usize, usize, u32)> = self
            .mails
            .iter()
            .filter(|mail| !mail.removed && mail.uid != 0)
            .map(|mail| (mail.ts, mail.account, mail.folder, mail.uid))
            .collect();
        order.sort_by_key(|&(ts, ..)| Reverse(ts));
        CacheSnapshotBuilder {
            order: order
                .into_iter()
                .map(|(_, account, folder, uid)| (account, folder, uid))
                .collect(),
            cursor: 0,
            body_bytes_left: MAX_PERSISTED_BODY_BYTES,
            emails: Vec::new(),
        }
    }

    /// Converts up to `max` more mails. Returns true once every mail has been converted.
    pub fn advance_cache_snapshot(&self, builder: &mut CacheSnapshotBuilder, max: usize) -> bool {
        let end = builder.cursor.saturating_add(max).min(builder.order.len());
        for position in builder.cursor..end {
            let (account, folder, uid) = builder.order[position];
            let Some(&index) = self.index.get(&(account, folder, uid)) else {
                continue;
            };
            let Some(mail) = self.mails.get(index) else {
                continue;
            };
            if mail.removed {
                continue;
            }
            if let Some(email) = self.cached_email(mail, &mut builder.body_bytes_left) {
                builder.emails.push(email);
            }
        }
        builder.cursor = end;
        builder.cursor >= builder.order.len()
    }

    fn cached_email(&self, mail: &Mail, body_bytes_left: &mut usize) -> Option<CachedEmail> {
        let account_id = self.accounts.get(mail.account)?.id.clone();
        let body = match &mail.body {
            BodyState::Loaded {
                content_type,
                text,
                source,
            } if mail.body_cacheable && text.len() <= *body_bytes_left => {
                *body_bytes_left -= text.len();
                let source = if source.len() <= *body_bytes_left {
                    *body_bytes_left -= source.len();
                    source.to_vec()
                } else {
                    Vec::new()
                };
                let attachments = mail
                    .attachments
                    .iter()
                    .map(|attachment| {
                        let data = attachment.data.as_ref().and_then(|data| {
                            if data.len() <= *body_bytes_left {
                                *body_bytes_left -= data.len();
                                Some(data.clone())
                            } else {
                                None
                            }
                        });
                        CachedAttachment {
                            name: attachment.name.clone(),
                            size: attachment.size,
                            content_type: attachment.content_type.clone(),
                            data,
                            content_id: attachment.content_id.clone(),
                        }
                    })
                    .collect();
                Some(CachedBody {
                    content_type: *content_type,
                    text: text.to_string(),
                    source,
                    attachments,
                })
            }
            _ => None,
        };
        let mut custom_label_ids: Vec<_> = mail.custom_label_ids.iter().copied().collect();
        custom_label_ids.sort_unstable();
        Some(CachedEmail {
            account_id,
            folder: mail.folder,
            uid: mail.uid,
            unread: mail.unread,
            starred: mail.starred,
            from: mail.from.clone(),
            from_email: mail.from_email.clone(),
            to: mail.to.clone(),
            to_email: mail.to_email.clone(),
            cc_email: mail.cc_email.clone(),
            bcc_email: mail.bcc_email.clone(),
            reply_to: mail.reply_to.clone(),
            mailing_list: mail.mailing_list,
            unsubscribe_url: mail.unsubscribe_url.clone(),
            subject: mail.subject.clone(),
            preview: if mail.body_cacheable {
                mail.preview.clone()
            } else {
                "OpenPGP-encrypted message".to_string()
            },
            body,
            date: mail.date.clone(),
            ts: mail.ts,
            message_id: mail.message_id.clone(),
            in_reply_to: mail.in_reply_to.clone(),
            references: if mail.body_cacheable {
                mail.references.clone()
            } else {
                Vec::new()
            },
            custom_label_ids,
            label_rule_revisions: mail.label_rule_revisions.clone(),
        })
    }

    /// Drop a message from view right away (archive/trash) without losing its index.
    pub fn tombstone(&mut self, i: usize) {
        self.remove_payload(i);
    }

    /// Compact removed records once the append-only vector crosses a bounded threshold.
    /// Returns old-index → new-index mappings so UI selection can remain coherent.
    pub fn compact_removed(&mut self) -> Option<Vec<Option<usize>>> {
        if self.mails.len() <= MAX_MAIL_RECORDS || !self.mails.iter().any(|mail| mail.removed) {
            return None;
        }

        let mut remap = vec![None; self.mails.len()];
        let mut kept = Vec::with_capacity(self.mails.len());
        for (old_index, mail) in self.mails.drain(..).enumerate() {
            if !mail.removed {
                remap[old_index] = Some(kept.len());
                kept.push(mail);
            }
        }
        self.mails = kept;
        self.index.clear();
        for (index, mail) in self.mails.iter().enumerate() {
            if mail.uid != 0 {
                self.index
                    .insert((mail.account, mail.folder, mail.uid), index);
            }
        }
        Some(remap)
    }

    fn remove_payload(&mut self, index: usize) {
        let mail = &mut self.mails[index];
        mail.removed = true;
        mail.body = BodyState::NotLoaded;
        mail.body_cacheable = true;
        mail.attachments.clear();
        mail.references.clear();
        mail.body_cache_stamp = 0;
    }

    fn enforce_body_cache_budget(&mut self) {
        self.evict_body_cache_to_budget(MAX_CACHED_BODY_BYTES);
    }

    fn evict_body_cache_to_budget(&mut self, budget: usize) {
        while self.cached_body_bytes() > budget {
            let oldest = self
                .mails
                .iter()
                .enumerate()
                .filter(|(_, mail)| matches!(&mail.body, BodyState::Loaded { .. }))
                .min_by_key(|(_, mail)| mail.body_cache_stamp)
                .map(|(index, _)| index);
            let Some(index) = oldest else { break };
            self.mails[index].body = BodyState::NotLoaded;
            self.mails[index].attachments.clear();
            self.mails[index].body_cache_stamp = 0;
        }
    }

    fn cached_body_bytes(&self) -> usize {
        self.mails
            .iter()
            .filter_map(|mail| match &mail.body {
                BodyState::Loaded { text, source, .. } => Some(
                    text.len()
                        + source.len()
                        + mail
                        .attachments
                        .iter()
                        .filter_map(|attachment| attachment.data.as_ref())
                        .map(Vec::len)
                        .sum::<usize>(),
                ),
                _ => None,
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(uid: u32) -> HeaderRow {
        HeaderRow {
            uid,
            unread: false,
            starred: false,
            from: "Sender".to_string(),
            from_email: "sender@example.com".to_string(),
            subject: format!("Message {uid}"),
            ts: uid as i64,
            size: 0,
            message_id: String::new(),
            in_reply_to: String::new(),
            to_emails: Vec::new(),
            cc_emails: Vec::new(),
            bcc_emails: Vec::new(),
            reply_to: String::new(),
            mailing_list: false,
            unsubscribe_url: None,
        }
    }

    fn body(text: &str) -> BodyData {
        BodyData {
            content_type: MailContentType::PlainText,
            text: Arc::from(text),
            source: Arc::from(&b""[..]),
            preview: String::new(),
            attachments: Vec::new(),
            references: Vec::new(),
            cacheable: true,
        }
    }

    fn store_with_idle_account() -> Store {
        let mut store = Store::default();
        store.accounts.push(Account {
            id: "account".to_string(),
            name: "Account".to_string(),
            sender_name: String::new(),
            addr: "user@example.test".to_string(),
            host: "mail.example.test".to_string(),
            color: ACCOUNT_COLORS[0],
            status: SyncStatus::Idle { at: 0 },
            demo_sync: None,
        });
        store
    }

    #[test]
    fn success_notices_are_informational_and_idle_does_not_clear_notices() {
        let mut store = store_with_idle_account();
        let revision = store.set_notice("Message sent successfully.", NoticeSeverity::Info);

        store.apply(Event::Status {
            account: 0,
            status: SyncStatus::Idle { at: 1 },
        });

        assert!(
            matches!(store.summary(), Summary::Notice(message) if message == "Message sent successfully.")
        );
        store.clear_notice_if_revision(revision);
        assert!(matches!(store.summary(), Summary::Synced));
    }

    #[test]
    fn sent_headers_preserve_recipient_name_and_all_recipient_emails() {
        let mut store = Store::default();
        let mut sent = row(1);
        sent.from = "To: Alice Example".to_string();
        sent.from_email = "alice@example.test".to_string();
        sent.to_emails = vec![
            "alice@example.test".to_string(),
            "bob@example.test".to_string(),
        ];

        store.upsert(0, crate::mail::SENT, sent);

        assert_eq!(store.mails[0].to, "Alice Example");
        assert_eq!(
            store.mails[0].to_email,
            "alice@example.test, bob@example.test"
        );
    }

    #[test]
    fn cached_mail_restores_headers_and_loaded_body() {
        let mut source = store_with_idle_account();
        let mut header = row(5);
        header.starred = true;
        header.mailing_list = true;
        header.unsubscribe_url = Some("https://example.test/unsubscribe".to_string());
        source.upsert(0, 0, header);
        let mut cached_body = body("cached body");
        cached_body.source = Arc::from(&b"raw message source"[..]);
        cached_body.attachments.push(AttachmentInfo {
            name: "file.txt".to_string(),
            size: 4,
            content_type: "text/plain".to_string(),
            data: Some(b"data".to_vec()),
            content_id: None,
        });
        source.apply(Event::Body {
            account: 0,
            folder: 0,
            uid: 5,
            result: Ok(cached_body),
        });
        let cache = source.cache_snapshot();

        let mut restored = store_with_idle_account();
        restored.restore_cache(cache, &HashSet::new(), &HashSet::new());

        assert_eq!(restored.mails.len(), 1);
        assert_eq!(restored.mails[0].subject, "Message 5");
        assert!(restored.mails[0].starred);
        assert!(restored.mails[0].mailing_list);
        assert_eq!(
            restored.mails[0].unsubscribe_url.as_deref(),
            Some("https://example.test/unsubscribe")
        );
        assert!(matches!(
            &restored.mails[0].body,
            BodyState::Loaded { text, .. } if text.as_ref() == "cached body"
        ));
        let BodyState::Loaded { source, .. } = &restored.mails[0].body else {
            panic!("cached message body was not restored");
        };
        assert_eq!(source.as_ref(), b"raw message source");
        assert_eq!(
            restored.mails[0].attachments[0].data.as_deref(),
            Some(&b"data"[..])
        );
    }

    #[test]
    fn custom_label_assignments_survive_cache_and_recompute_on_rule_changes() {
        let mut source = store_with_idle_account();
        source.upsert(0, 0, row(5));
        let label = CustomLabel {
            id: 17,
            name: "Messages".to_string(),
            conditions: vec![crate::labels::LabelCondition {
                field: crate::labels::LabelField::Subject,
                operator: crate::labels::LabelOperator::Contains,
                value: "Message".to_string(),
            }],
            ..CustomLabel::default()
        };
        source.set_custom_labels(std::slice::from_ref(&label));
        assert!(source.mails[0].custom_label_ids.contains(&label.id));
        assert_eq!(source.labels_for_mail(0)[0].name, label.name);
        assert_eq!(
            source.mails[0].label_rule_revisions[&label.id],
            label.revision
        );
        source.upsert(0, 0, row(6));
        assert!(source.mails[1].custom_label_ids.contains(&label.id));

        let mut restored = store_with_idle_account();
        restored.restore_cache(source.cache_snapshot(), &HashSet::new(), &HashSet::new());
        restored.set_custom_labels(std::slice::from_ref(&label));
        assert!(restored.mails[0].custom_label_ids.contains(&label.id));
        assert_eq!(restored.labels_for_mail(0)[0].name, label.name);
        assert_eq!(
            restored.mails[0].label_rule_revisions[&label.id],
            label.revision
        );

        let renamed_label = CustomLabel {
            name: "Urgent".to_string(),
            color: (29, 151, 108),
            ..label.clone()
        };
        restored.set_custom_labels(std::slice::from_ref(&renamed_label));
        assert_eq!(restored.labels_for_mail(0)[0].name, "Urgent");
        assert_eq!(restored.labels_for_mail(0)[0].color, (29, 151, 108));
        assert_eq!(
            restored.mails[0].label_rule_revisions[&label.id],
            label.revision
        );

        let changed_label = CustomLabel {
            revision: label.revision + 1,
            conditions: vec![crate::labels::LabelCondition {
                value: "not present".to_string(),
                ..label.conditions[0].clone()
            }],
            ..label.clone()
        };
        restored.set_custom_labels(std::slice::from_ref(&changed_label));
        assert!(!restored.mails[0].custom_label_ids.contains(&label.id));
        assert_eq!(
            restored.mails[0].label_rule_revisions[&label.id],
            changed_label.revision
        );

        restored.set_custom_labels(&[]);
        assert!(restored.mails[0].custom_label_ids.is_empty());
        assert!(restored.mails[0].label_rule_revisions.is_empty());
    }

    #[test]
    fn custom_label_assignments_recompute_when_existing_headers_change() {
        let mut store = store_with_idle_account();
        store.upsert(0, 0, row(5));
        let label = CustomLabel {
            id: 23,
            name: "Important".to_string(),
            conditions: vec![crate::labels::LabelCondition {
                field: crate::labels::LabelField::Subject,
                operator: crate::labels::LabelOperator::Contains,
                value: "important".to_string(),
            }],
            ..CustomLabel::default()
        };
        store.set_custom_labels(std::slice::from_ref(&label));
        assert!(!store.mails[0].custom_label_ids.contains(&label.id));

        let mut updated_row = row(5);
        updated_row.subject = "Important follow-up".to_string();
        store.upsert(0, 0, updated_row);

        assert!(store.mails[0].custom_label_ids.contains(&label.id));
    }

    #[test]
    fn custom_label_assignments_recompute_when_sender_name_changes() {
        let mut store = store_with_idle_account();
        store.upsert(0, 0, row(5));
        let label = CustomLabel {
            id: 24,
            name: "Named sender".to_string(),
            conditions: vec![crate::labels::LabelCondition {
                field: crate::labels::LabelField::From,
                operator: crate::labels::LabelOperator::Contains,
                value: "Alice Example".to_string(),
            }],
            ..CustomLabel::default()
        };
        store.set_custom_labels(std::slice::from_ref(&label));
        assert!(!store.mails[0].custom_label_ids.contains(&label.id));

        let mut updated_row = row(5);
        updated_row.from = "Alice Example".to_string();
        store.upsert(0, 0, updated_row);

        assert!(store.mails[0].custom_label_ids.contains(&label.id));
    }

    #[test]
    fn decrypted_content_is_excluded_from_persistent_cache() {
        let mut store = store_with_idle_account();
        store.upsert(0, 0, row(7));
        let mut decrypted = body("decrypted private text");
        decrypted.preview = "decrypted private preview".to_string();
        decrypted.source = Arc::from(&b"encrypted source"[..]);
        decrypted.references = vec!["private-reference@example.test".to_string()];
        decrypted.cacheable = false;
        decrypted.attachments.push(AttachmentInfo {
            name: "private.txt".to_string(),
            size: 12,
            content_type: "text/plain".to_string(),
            data: Some(b"private data".to_vec()),
            content_id: None,
        });
        store.apply(Event::Body {
            account: 0,
            folder: 0,
            uid: 7,
            result: Ok(decrypted),
        });

        let cache = store.cache_snapshot();
        let cached = &cache.emails[0];
        assert!(cached.body.is_none());
        assert_eq!(cached.preview, "OpenPGP-encrypted message");
        assert!(cached.references.is_empty());
    }

    #[test]
    fn body_unsubscribe_link_marks_mail_and_is_recovered_from_older_cache() {
        let mut source = store_with_idle_account();
        source.upsert(0, 0, row(6));
        source.apply(Event::Body {
            account: 0,
            folder: 0,
            uid: 6,
            result: Ok(BodyData {
                content_type: MailContentType::Html,
                text: Arc::from(r#"<a href="https://example.test/unsubscribe">Unsubscribe</a>"#),
                ..body("")
            }),
        });

        assert!(source.mails[0].mailing_list);
        assert_eq!(
            source.mails[0].unsubscribe_url.as_deref(),
            Some("https://example.test/unsubscribe")
        );

        let mut cache = source.cache_snapshot();
        cache.emails[0].mailing_list = false;
        cache.emails[0].unsubscribe_url = None;
        let mut restored = store_with_idle_account();
        restored.restore_cache(cache, &HashSet::new(), &HashSet::new());

        assert!(restored.mails[0].mailing_list);
        assert_eq!(
            restored.mails[0].unsubscribe_url.as_deref(),
            Some("https://example.test/unsubscribe")
        );
    }

    #[test]
    fn flag_updates_apply_read_and_starred_state_independently() {
        let mut store = store_with_idle_account();
        store.upsert(0, 0, row(5));

        store.apply(Event::Flags {
            account: 0,
            folder: 0,
            updates: vec![(5, true, true)],
        });

        assert!(store.mails[0].unread);
        assert!(store.mails[0].starred);
    }

    #[test]
    fn marked_read_events_clear_only_unread_state_for_their_account_folder_and_uids() {
        let mut store = store_with_idle_account();
        let mut marked = row(5);
        marked.unread = true;
        marked.starred = true;
        let mut other_folder = row(6);
        other_folder.unread = true;
        store.upsert(0, 0, marked);
        store.upsert(0, 1, other_folder);

        store.apply(Event::MarkedRead {
            account: 0,
            folder: 0,
            uids: vec![5],
        });

        assert!(!store.mails[0].unread);
        assert!(store.mails[0].starred);
        assert!(store.mails[1].unread);
    }

    #[test]
    fn completed_folder_sync_removes_only_cached_uids_missing_from_server() {
        let mut store = store_with_idle_account();
        store.upsert(0, 0, row(5));
        store.upsert(0, 0, row(6));
        store.apply(Event::FolderSynced {
            account: 0,
            folder: 0,
            uids: vec![6],
        });

        assert!(store.mails[0].removed);
        assert!(!store.mails[1].removed);
        assert_eq!(store.cache_snapshot().emails.len(), 1);
    }

    #[test]
    fn folder_reset_keeps_cached_rows_visible_until_sync_completes() {
        let mut store = store_with_idle_account();
        store.upsert(0, 0, row(5));
        store.apply(Event::Reset {
            account: 0,
            folder: 0,
        });

        assert!(!store.mails[0].removed);
        assert!(matches!(store.mails[0].body, BodyState::NotLoaded));
    }

    #[test]
    fn stale_notice_timer_cannot_clear_a_newer_error() {
        let mut store = store_with_idle_account();
        let old_revision = store.set_notice("Message sent successfully.", NoticeSeverity::Info);
        store.set_notice(
            "Sent, but could not save to Sent folder.",
            NoticeSeverity::Error,
        );

        store.clear_notice_if_revision(old_revision);

        assert!(matches!(
            store.summary(),
            Summary::Error(message) if message == "Sent, but could not save to Sent folder."
        ));
    }

    #[test]
    fn compaction_remaps_indices_and_rebuilds_uid_index() {
        let mut store = Store::default();
        for uid in 1..=(MAX_MAIL_RECORDS as u32 + 1) {
            store.upsert(0, 0, row(uid));
        }
        store.tombstone(0);

        let remap = store.compact_removed().expect("over-limit records compact");
        assert_eq!(remap[0], None);
        assert_eq!(remap[1], Some(0));
        assert_eq!(store.mails.len(), MAX_MAIL_RECORDS);
        assert_eq!(store.index.get(&(0, 0, 2)), Some(&0));
    }

    #[test]
    fn body_cache_evicts_oldest_loaded_body_and_tombstones_release_payloads() {
        let mut store = Store::default();
        store.upsert(0, 0, row(1));
        store.upsert(0, 0, row(2));
        for uid in [1, 2] {
            store.apply(Event::Body {
                account: 0,
                folder: 0,
                uid,
                result: Ok(body("four")),
            });
        }
        store.evict_body_cache_to_budget(4);
        assert!(matches!(store.mails[0].body, BodyState::NotLoaded));
        assert!(matches!(store.mails[1].body, BodyState::Loaded { .. }));

        store.tombstone(1);
        assert!(matches!(store.mails[1].body, BodyState::NotLoaded));
        assert!(store.mails[1].attachments.is_empty());
    }

    #[test]
    fn removing_an_account_drops_its_mail_and_reindexes_remaining_mail() {
        let mut store = store_with_idle_account();
        let mut second_account = store.accounts[0].clone();
        second_account.id = "second-account".to_string();
        second_account.addr = "second@example.test".to_string();
        store.accounts.push(second_account);
        store.upsert(0, 0, row(5));
        store.upsert(1, 0, row(6));

        store.apply(Event::AccountRemoved { index: 0 });

        assert_eq!(store.accounts.len(), 1);
        assert_eq!(store.accounts[0].id, "second-account");
        assert!(store.mails[0].removed);
        assert_eq!(store.mails[1].account, 0);
        assert_eq!(store.index.get(&(0, 0, 6)), Some(&1));
        store.upsert(0, 0, row(6));
        assert_eq!(store.mails.len(), 2);
    }
}
