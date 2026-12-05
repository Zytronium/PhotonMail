use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
};

use serde::{Deserialize, Serialize};

use crate::data::MailContentType;

const CACHE_VERSION: u8 = 2;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct EmailCache {
    version: u8,
    pub emails: Vec<CachedEmail>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CachedEmail {
    pub account_id: String,
    pub folder: usize,
    pub uid: u32,
    pub unread: bool,
    #[serde(default)]
    pub starred: bool,
    pub from: String,
    pub from_email: String,
    pub to: String,
    pub to_email: String,
    pub cc_email: String,
    pub bcc_email: String,
    pub reply_to: String,
    #[serde(default)]
    pub mailing_list: bool,
    #[serde(default)]
    pub unsubscribe_url: Option<String>,
    pub subject: String,
    pub preview: String,
    pub body: Option<CachedBody>,
    pub date: String,
    pub ts: i64,
    pub message_id: String,
    pub in_reply_to: String,
    pub references: Vec<String>,
    #[serde(default)]
    pub custom_label_ids: Vec<u64>,
    #[serde(default)]
    pub label_rule_revisions: std::collections::HashMap<u64, u64>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CachedBody {
    pub content_type: MailContentType,
    pub text: String,
    pub source: Vec<u8>,
    pub attachments: Vec<CachedAttachment>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CachedAttachment {
    pub name: String,
    pub size: usize,
    pub content_type: String,
    pub data: Option<Vec<u8>>,
    pub content_id: Option<String>,
}

impl EmailCache {
    pub fn new(emails: Vec<CachedEmail>) -> Self {
        Self {
            version: CACHE_VERSION,
            emails,
        }
    }
}

#[derive(Clone)]
pub(crate) struct CacheWriter {
    pending: Arc<Mutex<Option<EmailCache>>>,
    tx: mpsc::SyncSender<()>,
}

impl CacheWriter {
    pub fn start() -> Self {
        let pending = Arc::new(Mutex::new(None));
        let writer_pending = Arc::clone(&pending);
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        thread::Builder::new()
            .name("photon-mail-cache".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    loop {
                        let cache = writer_pending
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .take();
                        let Some(cache) = cache else { break };
                        if let Err(error) = save_to_disk(&cache) {
                            eprintln!("Could not save email cache: {error}");
                        }
                    }
                }
            })
            .expect("failed to spawn the email cache writer");
        Self { pending, tx }
    }

    pub fn save(&self, cache: EmailCache) {
        schedule_cache_save(&self.pending, &self.tx, cache);
    }
}

fn schedule_cache_save(
    pending: &Mutex<Option<EmailCache>>,
    tx: &mpsc::SyncSender<()>,
    cache: EmailCache,
) {
    *pending.lock().unwrap_or_else(|error| error.into_inner()) = Some(cache);
    // A queued wake-up is enough: the writer always takes the newest pending snapshot.
    let _ = tx.try_send(());
}

pub fn load_async() -> async_channel::Receiver<EmailCache> {
    let (tx, rx) = async_channel::bounded(1);
    thread::Builder::new()
        .name("photon-mail-cache-load".into())
        .spawn(move || {
            let _ = tx.send_blocking(load_from_disk());
        })
        .expect("failed to spawn the email cache loader");
    rx
}

fn load_from_disk() -> EmailCache {
    let Some(path) = cache_path() else {
        return EmailCache::default();
    };
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<EmailCache>(&bytes).ok())
        .filter(|cache| cache.version == CACHE_VERSION)
        .unwrap_or_default()
}

fn save_to_disk(cache: &EmailCache) -> io::Result<()> {
    let Some(path) = cache_path() else {
        return Ok(());
    };
    save_to_path(cache, &path)
}

fn cache_path() -> Option<PathBuf> {
    dirs::cache_dir().map(|directory| directory.join("PhotonMail").join("emails.json"))
}

fn save_to_path(cache: &EmailCache, path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "email cache path has no parent",
        )
    })?;
    fs::create_dir_all(parent)?;
    let contents = serde_json::to_vec(cache).map_err(io::Error::other)?;
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!("{file_name}.tmp"));
    fs::write(&temporary, contents)?;
    fs::rename(temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_cache_snapshots_are_coalesced() {
        let pending = Mutex::new(None);
        let (tx, rx) = mpsc::sync_channel(1);

        for version in 1..=3 {
            schedule_cache_save(
                &pending,
                &tx,
                EmailCache {
                    version,
                    emails: Vec::new(),
                },
            );
        }

        assert_eq!(rx.try_iter().count(), 1);
        assert_eq!(pending.lock().unwrap().take().unwrap().version, 3);
    }
}
