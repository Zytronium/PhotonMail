use std::{borrow::Cow, cmp::Reverse, collections::HashSet, io::Cursor, time::Duration};

use freya::prelude::*;
#[cfg(not(all(unix, not(target_os = "macos"))))]
use notify_rust::Notification as DesktopNotification;
use notify_rust::NotificationResponse;
use rodio::{Decoder, OutputStreamBuilder, Sink};

use crate::{
    cache::CacheWriter,
    keyboard::FocusState,
    link_prefs::LinkPrefs,
    mail::{ARCHIVE, Engine, INBOX, NewMailMessage, SPAM, TRASH, WorkerCmd, config},
    model::{BodyState, Mail, NoticeSeverity, Store},
    settings_view::{AppSettings, NotificationSound},
};

#[derive(Clone, Copy, PartialEq)]
pub enum View {
    Mail,
    Compose,
    AddAccount,
    Preferences,
    Labels,
    Settings(usize),
    EditAccount(usize),
}

impl View {
    pub fn is_full_page(self) -> bool {
        matches!(
            self,
            Self::Preferences
                | Self::Labels
                | Self::Settings(_)
                | Self::AddAccount
                | Self::EditAccount(_)
        )
    }
}

#[cfg(test)]
mod view_tests {
    use super::View;

    #[test]
    fn settings_and_account_views_use_the_full_page() {
        assert!(View::Preferences.is_full_page());
        assert!(View::Labels.is_full_page());
        assert!(View::Settings(0).is_full_page());
        assert!(View::AddAccount.is_full_page());
        assert!(View::EditAccount(0).is_full_page());
    }

    #[test]
    fn mail_and_compose_keep_the_three_pane_layout() {
        assert!(!View::Mail.is_full_page());
        assert!(!View::Compose.is_full_page());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NotificationTarget {
    account: usize,
    uid: u32,
}

#[derive(Clone)]
pub(crate) struct NotificationChannels {
    pub open_rx: async_channel::Receiver<Option<String>>,
    pub open_tx: async_channel::Sender<Option<String>>,
    pub target_rx: async_channel::Receiver<NotificationTarget>,
    pub target_tx: async_channel::Sender<NotificationTarget>,
}

#[derive(Clone, Copy, PartialEq)]
pub struct AppState {
    pub account: State<Option<usize>>, // None = all accounts
    pub folder: State<usize>,
    pub selected: State<Option<usize>>,
    pub bulk_selected: State<HashSet<usize>>,
    /// Mail indices on the message list page currently shown (at most one page).
    pub visible_page: State<Vec<usize>>,
    pub store: State<Store>,        // accounts + message headers/bodies
    pub engine: State<Engine>,      // channel to the background IMAP workers
    pub expanded: State<Vec<bool>>, // per-account sidebar group (missing = open)
    pub sidebar_labels_expanded: State<bool>,
    pub view: State<View>,
    pub settings: State<AppSettings>,
    cache_writer: State<Option<CacheWriter>>,
    pub mark_read_generation: State<u64>,
    pub pending_sends: State<Vec<PendingSend>>,
    pub next_pending_send_id: State<u64>,
    pub unread_only: State<bool>,
    unread_filter_selection: State<Option<(usize, usize, u32)>>,
    pub starred_only: State<bool>,
    pub selected_custom_label: State<Option<u64>>,
    pub signature_settings_target: State<Option<String>>,
    pub sidebar_width: State<f32>,
    pub message_list_width: State<f32>,
    pub focus_state: State<FocusState>,    // keyboard focus state
    pub link_prefs: State<LinkPrefs>,      // "do not show again" link preferences
    pub link_dialog_url: State<String>,    // URL for the link confirmation dialog
    pub link_dialog_sender: State<String>, // Sender email for the link confirmation dialog
    pub link_dialog_concern: State<Option<crate::link_safety::Concern>>,
    pub link_dialog_open: State<bool>, // Whether the link confirmation dialog is visible
    pub search_query: State<String>,   // Search query for filtering messages
    pub attachment_preview_mail: State<Option<usize>>, // Mail index of the attachment being previewed
    pub attachment_preview_index: State<usize>,        // Index within the mail's attachments list
    pub attachment_preview_open: State<bool>,          // Whether the preview modal is open
    pub attachment_preview_fullscreen: State<bool>,    // Whether the preview is fullscreen
    pub update_available: State<Option<crate::updater::Update>>,
    pub update_status: State<Option<String>>,
    pub update_installing: State<bool>,
    pub draft_mail: State<Option<(usize, usize, u32)>>, // (account, folder, uid) of the draft being edited (None = new message)
    /// Pins the compose pane's mount key across saves. `(key, None)` = a save is pending;
    /// `(key, Some(uid))` = the save finished and `uid` is the draft's new UID. While the
    /// pin matches `draft_mail`, the compose pane keeps its key and is NOT remounted.
    pub draft_pin: State<Option<(String, Option<u32>)>>,
    /// Pre-filled compose data for Reply/Reply All/Forward. When Some, the compose pane
    /// uses these values instead of starting with a blank message.
    pub compose_pre: State<Option<ComposePre>>,
    /// Monotonically increasing counter that changes whenever `compose_pre` is set to `Some`.
    /// Used as part of the compose pane's mount key so the pane remounts for new replies/forwards
    /// but stays stable after `.take()` consumes the data.
    pub compose_pre_gen: State<u32>,
    /// Set of message indices that have their quoted text expanded.
    pub quoted_expanded: State<std::collections::HashSet<usize>>,
    cache_ready: State<bool>,
    /// Set when the store changed in a way worth persisting; the cache saver picks it up.
    cache_save_requested: State<bool>,
    synced_folders: State<HashSet<(usize, usize)>>,
    reset_folders: State<HashSet<(usize, usize)>>,
}

#[derive(Clone)]
pub struct PendingSend {
    pub id: u64,
    pub remaining_seconds: u32,
    account: usize,
    raw: String,
    draft_origin: Option<(usize, u32)>,
}

impl PendingSend {
    fn tick(&mut self) -> bool {
        self.remaining_seconds = self.remaining_seconds.saturating_sub(1);
        self.remaining_seconds == 0
    }
}

#[cfg(test)]
mod pending_send_tests {
    use super::PendingSend;

    #[test]
    fn pending_send_countdown_expires_at_zero() {
        let mut pending = PendingSend {
            id: 1,
            remaining_seconds: 5,
            account: 0,
            raw: String::new(),
            draft_origin: None,
        };

        for expected in (0..5).rev() {
            assert_eq!(pending.tick(), expected == 0);
            assert_eq!(pending.remaining_seconds, expected);
        }
    }
}

/// Pre-filled compose data for reply and forward actions.
#[derive(Clone, Default)]
pub struct ComposePre {
    pub to: String,
    pub cc: String,
    pub subject: String,
    /// Plain text body pre-filled in the editor (plain-text forwards).
    /// When `html_body` is Some, this field is empty so the editor starts blank.
    pub body: String,
    /// HTML body for quoted or forwarded messages, shown separately from the editable body.
    pub html_body: Option<String>,
    /// Plain-text version of the supplemental content for the text/plain MIME part.
    pub forwarded_plain: Option<String>,
    /// Mail index used to collapse a reply's quoted original in the compose preview.
    pub quote_toggle_idx: Option<usize>,
    /// Account index to send from (the account that received the original email).
    pub from_account: usize,
    /// Original message's Message-ID (for In-Reply-To/References headers).
    pub original_message_id: String,
    /// Original message's In-Reply-To (space-separated ids, no angle brackets).
    pub original_in_reply_to: String,
    /// The original's ancestors for the References header: its own References chain (or its
    /// In-Reply-To when it has none), space-separated, no angle brackets, oldest first.
    pub original_references: String,
}

pub fn use_app_state() -> AppState {
    let demo = crate::is_demo();

    // Saved accounts are read from disk exactly once.
    let configs = use_hook(move || {
        if demo {
            Vec::new()
        } else {
            config::load_accounts()
        }
    });
    let first_run = !demo && configs.is_empty();
    let settings = use_state(AppSettings::load_from_disk);
    let auto_sync_interval = settings.peek().auto_sync_interval();
    let run_on_startup = settings.peek().run_on_startup;
    let initial_custom_labels = settings.peek().custom_labels.clone();

    let store_configs = configs.clone();
    let store = use_state(move || {
        let mut store = if demo {
            Store::demo()
        } else {
            Store::from_configs(&store_configs)
        };
        store.set_custom_labels(&initial_custom_labels);
        store
    });
    // Starting the engine spawns the I/O thread, which connects every saved account.
    let engine = use_state(move || {
        if demo {
            Engine::offline()
        } else {
            Engine::start(configs.clone(), auto_sync_interval)
        }
    });
    let cache_writer = use_state(move || (!demo).then(CacheWriter::start));

    let app = AppState {
        account: use_state(|| None),
        folder: use_state(|| 0),
        selected: use_state(|| None),
        bulk_selected: use_state(HashSet::new),
        visible_page: use_state(Vec::new),
        store,
        engine,
        expanded: use_state(Vec::new),
        sidebar_labels_expanded: use_state(|| true),
        // No accounts yet: land on the Add account screen instead of an empty inbox.
        view: use_state(move || {
            if first_run {
                View::AddAccount
            } else {
                View::Mail
            }
        }),
        settings,
        cache_writer,
        mark_read_generation: use_state(|| 0),
        pending_sends: use_state(Vec::new),
        next_pending_send_id: use_state(|| 0),
        unread_only: use_state(|| false),
        unread_filter_selection: use_state(|| None),
        starred_only: use_state(|| false),
        selected_custom_label: use_state(|| None),
        signature_settings_target: use_state(|| None),
        sidebar_width: use_state(|| 260.),
        message_list_width: use_state(|| 380.),
        focus_state: use_state(|| FocusState::default()),
        link_prefs: use_state(|| LinkPrefs::load_from_disk()),
        link_dialog_url: use_state(|| String::new()),
        link_dialog_sender: use_state(|| String::new()),
        link_dialog_concern: use_state(|| None),
        link_dialog_open: use_state(|| false),
        search_query: use_state(|| String::new()),
        attachment_preview_mail: use_state(|| None),
        attachment_preview_index: use_state(|| 0),
        attachment_preview_open: use_state(|| false),
        attachment_preview_fullscreen: use_state(|| false),
        update_available: use_state(|| None),
        update_status: use_state(|| None),
        update_installing: use_state(|| false),
        draft_mail: use_state(|| None),
        draft_pin: use_state(|| None),
        compose_pre: use_state(|| None),
        compose_pre_gen: use_state(|| 0),
        quoted_expanded: use_state(|| std::collections::HashSet::new()),
        cache_ready: use_state(|| false),
        cache_save_requested: use_state(|| false),
        synced_folders: use_state(HashSet::new),
        reset_folders: use_state(HashSet::new),
    };

    use_hook(move || {
        if run_on_startup && let Err(error) = crate::startup::set_enabled(true) {
            eprintln!("Could not update startup registration: {error}");
        }
        let cache_writer = cache_writer.peek().clone();
        if let Some(writer) = cache_writer.clone() {
            start_cache_load(app, writer.clone());
        }
        start_event_pump(app, cache_writer);
        if !demo {
            let mut update_available = app.update_available.clone();
            let receiver = crate::updater::check_for_update_in_background();
            spawn(async move {
                if let Ok(Ok(Some(update))) = receiver.recv().await {
                    update_available.set(Some(update));
                }
            });
        }
    });

    app
}

fn start_cache_load(app: AppState, _writer: CacheWriter) {
    let cache_rx = crate::cache::load_async();
    spawn(async move {
        let mut app = app;
        let Ok(cache) = cache_rx.recv().await else {
            return;
        };
        let synced_folders = app.synced_folders.peek().clone();
        let reset_folders = app.reset_folders.peek().clone();
        app.store
            .write()
            .restore_cache(cache, &synced_folders, &reset_folders);
        let labels = app.settings.peek().custom_labels.clone();
        app.store.write().set_custom_labels(&labels);
        app.cache_ready.set(true);
        app.request_cache_save();
    });
}

/// Saves the email cache without stalling the UI. Mail events used to snapshot the whole
/// mailbox on the UI thread every time (100-300 ms each with tens of thousands of emails).
/// Now events only raise a flag, and this task, at most every few seconds, builds the
/// snapshot a small slice at a time, yielding between slices, and hands the finished
/// snapshot to the writer thread. The snapshot is eventually consistent: anything that
/// changes while it is built raises the flag again and is picked up by the next one.
fn start_cache_saver(app: AppState, writer: CacheWriter) {
    spawn(async move {
        let mut app = app;
        loop {
            futures_timer::Delay::new(Duration::from_secs(3)).await;
            if !*app.cache_save_requested.peek() || !*app.cache_ready.peek() {
                continue;
            }
            app.cache_save_requested.set(false);
            let mut builder = app.store.peek().begin_cache_snapshot();
            loop {
                let done = {
                    let _span = crate::profile::span("cache snapshot slice");
                    app.store
                        .peek()
                        .advance_cache_snapshot(&mut builder, CACHE_SNAPSHOT_SLICE)
                };
                if done {
                    break;
                }
                futures_timer::Delay::new(Duration::from_millis(8)).await;
            }
            writer.save(builder.finish());
        }
    });
}

/// Mails converted per slice of an incremental cache snapshot.
const CACHE_SNAPSHOT_SLICE: usize = 150;

/// Runs on the UI thread as a Freya task: waits for events from the IMAP workers
/// and applies them to the store, which re-renders whatever reads it.
fn start_event_pump(app: AppState, cache_writer: Option<CacheWriter>) {
    let rx = app.engine.peek().events.clone();
    let is_app_focused = Platform::get().current_window().is_app_focused;
    let notification_channels = GlobalContexts::get().get_context::<NotificationChannels>();
    let notification_target_rx = notification_channels.target_rx.clone();
    let mut navigation_app = app;
    if let Some(writer) = cache_writer.clone() {
        start_cache_saver(app, writer);
    }
    spawn(async move {
        while let Ok(target) = notification_target_rx.recv().await {
            open_notification_mail(&mut navigation_app, target);
        }
    });

    spawn(async move {
        let mut app = app;
        while let Ok(event) = rx.recv().await {
            let _pump_span = crate::profile::span("pump event");
            let should_save_cache = matches!(
                &event,
                crate::mail::Event::Headers { .. }
                    | crate::mail::Event::FolderSynced { .. }
                    | crate::mail::Event::Flags { .. }
                    | crate::mail::Event::MarkedRead { .. }
                    | crate::mail::Event::Removed { .. }
                    | crate::mail::Event::Reset { .. }
                    | crate::mail::Event::Restore { .. }
                    | crate::mail::Event::Body { .. }
                    | crate::mail::Event::AccountAdded { .. }
                    | crate::mail::Event::AccountRemoved { .. }
            );
            let selection_removed = if let Some(selected) = *app.selected.read() {
                let store = app.store.read();
                store
                    .mails
                    .get(selected)
                    .is_some_and(|mail| event_removes_mail(mail, &event))
            } else {
                false
            };
            if let crate::mail::Event::AccountRemoved { index } = &event {
                let removed_id = app
                    .store
                    .peek()
                    .accounts
                    .get(*index)
                    .map(|account| account.id.clone());
                if let Some(removed_id) = removed_id {
                    let remaining_accounts = app.store.peek().accounts.len() - 1;
                    let selected_account = *app.account.read();
                    app.account.set(adjust_account_index(
                        selected_account,
                        *index,
                        remaining_accounts,
                    ));
                    {
                        let mut expanded = app.expanded.write();
                        if *index < expanded.len() {
                            expanded.remove(*index);
                        }
                    }
                    remap_account_folders(&mut *app.synced_folders.write(), *index);
                    remap_account_folders(&mut *app.reset_folders.write(), *index);

                    let mut draft_removed = false;
                    let draft_mail = *app.draft_mail.read();
                    if let Some((draft_account, folder, uid)) = draft_mail {
                        if draft_account == *index {
                            app.draft_mail.set(None);
                            draft_removed = true;
                        } else if draft_account > *index {
                            app.draft_mail.set(Some((draft_account - 1, folder, uid)));
                        }
                    }
                    if draft_removed {
                        app.draft_pin.set(None);
                    }
                    {
                        let mut compose_pre = app.compose_pre.write();
                        if compose_pre
                            .as_ref()
                            .is_some_and(|pre| pre.from_account == *index)
                        {
                            *compose_pre = None;
                        } else if let Some(pre) = compose_pre.as_mut()
                            && pre.from_account > *index
                        {
                            pre.from_account -= 1;
                        }
                    }
                    {
                        let mut pending_sends = app.pending_sends.write();
                        pending_sends.retain(|pending| {
                            pending.account != *index
                                && pending
                                    .draft_origin
                                    .is_none_or(|(account, _)| account != *index)
                        });
                        for pending in pending_sends.iter_mut() {
                            if pending.account > *index {
                                pending.account -= 1;
                            }
                            if let Some((account, uid)) = pending.draft_origin
                                && account > *index
                            {
                                pending.draft_origin = Some((account - 1, uid));
                            }
                        }
                    }
                    app.attachment_preview_mail.set(None);
                    app.attachment_preview_open.set(false);
                    app.update_settings(|settings| settings.remove_account(&removed_id));
                    app.set_view(if remaining_accounts == 0 {
                        View::AddAccount
                    } else {
                        View::Mail
                    });
                }
            }
            match &event {
                crate::mail::Event::FolderSynced {
                    account, folder, ..
                } => {
                    app.synced_folders.write().insert((*account, *folder));
                    app.reset_folders.write().remove(&(*account, *folder));
                }
                crate::mail::Event::Reset { account, folder } => {
                    app.synced_folders.write().remove(&(*account, *folder));
                    app.reset_folders.write().insert((*account, *folder));
                }
                _ => {}
            }
            if let crate::mail::Event::NewMail { account, messages } = &event {
                let account_id = app
                    .store
                    .peek()
                    .accounts
                    .get(*account)
                    .map(|account| account.id.clone());
                let settings = app.settings.peek().clone();
                if !*is_app_focused.read()
                    && account_id
                        .as_deref()
                        .is_some_and(|id| settings.notifications_for_account(id))
                {
                    let (summary, body) = new_mail_notification(messages);
                    let sound = settings.notification_sound;
                    let target = messages.first().map(|message| NotificationTarget {
                        account: *account,
                        uid: message.uid,
                    });
                    let notification_channels = notification_channels.clone();
                    if sound != NotificationSound::Muted {
                        std::thread::spawn(move || {
                            if let Some(sound) = notification_sound_data(sound) {
                                play_notification_sound(sound);
                            }
                        });
                    }
                    std::thread::spawn(move || {
                        #[cfg(all(unix, not(target_os = "macos")))]
                        show_notification_and_wait(&summary, &body, notification_channels, target);

                        #[cfg(not(all(unix, not(target_os = "macos"))))]
                        {
                            let mut notification = DesktopNotification::new();
                            notification.summary(&summary).body(&body);
                            if let Ok(handle) = notification.show() {
                                let _ =
                                    handle.wait_for_response(|response: &NotificationResponse| {
                                        if is_notification_open_response(response) {
                                            let _ = notification_channels.open_tx.try_send(None);
                                            if let Some(target) = target {
                                                let _ = notification_channels
                                                    .target_tx
                                                    .try_send(target);
                                            }
                                        }
                                    });
                            }
                        }
                    });
                }
            }
            // Handle DraftSaved before applying to store. The server gives the saved draft a
            // new UID; track it (also for brand-new drafts) and pin the compose pane's key so
            // the pane keeps its contents instead of remounting.
            if let crate::mail::Event::DraftSaved { account, uid } = &event {
                let pin = app.draft_pin.read().clone();
                if let Some((key, _)) = pin {
                    let in_compose = matches!(*app.view.read(), View::Compose);
                    if in_compose {
                        app.draft_pin.set(Some((key, Some(*uid))));
                        app.draft_mail
                            .set(Some((*account, crate::mail::DRAFTS, *uid)));
                    }
                }
            }
            // Handle email send results: show a notice and close the compose window on success.
            if let crate::mail::Event::EmailSent { account } = &event {
                let revision = {
                    let mut store = app.store.write();
                    store.send_error = None;
                    let message = store.accounts.get(*account).map_or_else(
                        || "Message sent successfully.".to_string(),
                        |account| format!("Message sent successfully for {}.", account.name),
                    );
                    store.set_notice(message, NoticeSeverity::Info)
                };
                // Clear the notice after a delay — use futures-timer instead of tokio::time::sleep
                // because Freya's spawn runs on futures-lite, not a Tokio runtime.
                let mut app_clone = app.clone();
                freya::prelude::spawn(async move {
                    futures_timer::Delay::new(std::time::Duration::from_secs(3)).await;
                    app_clone.store.write().clear_notice_if_revision(revision);
                });
            }
            if let crate::mail::Event::EmailSendFailed { account, error } = &event {
                // Keep failures visible in the compose banner until the user dismisses them.
                let mut store = app.store.write();
                let message = store.accounts.get(*account).map_or_else(
                    || format!("Message not sent: {error}"),
                    |account| format!("Message not sent for {}: {error}", account.name),
                );
                store.send_error = Some(message);
            }
            let (added, remap) = {
                let mut store = app.store.write();
                let added = store.apply(event);
                let remap = store.compact_removed();
                (added, remap)
            };
            if selection_removed {
                app.selected.set(None);
                app.unread_filter_selection.set(None);
                app.cancel_mark_read_timer();
                app.attachment_preview_mail.set(None);
                app.attachment_preview_open.set(false);
            }
            if let Some(remap) = remap {
                let selected = *app.selected.read();
                app.selected
                    .set(selected.and_then(|selected| remap.get(selected).copied().flatten()));

                let bulk_selected = app.bulk_selected.read().clone();
                app.bulk_selected.set(
                    bulk_selected
                        .into_iter()
                        .filter_map(|index| remap.get(index).copied().flatten())
                        .collect(),
                );

                let preview = *app.attachment_preview_mail.read();
                if let Some(preview) = preview {
                    if let Some(Some(new_index)) = remap.get(preview) {
                        app.attachment_preview_mail.set(Some(*new_index));
                    } else {
                        app.attachment_preview_mail.set(None);
                        app.attachment_preview_open.set(false);
                    }
                }
            }
            let bulk_selected = app.bulk_selected.read().clone();
            let valid_bulk_selected = {
                let store = app.store.read();
                bulk_selected
                    .into_iter()
                    .filter(|&index| store.mails.get(index).is_some_and(|mail| !mail.removed))
                    .collect::<HashSet<_>>()
            };
            if *app.bulk_selected.read() != valid_bulk_selected {
                app.bulk_selected.set(valid_bulk_selected);
            }
            if added {
                // A new account just finished signing in: show its inbox.
                let last = app.store.peek().accounts.len().saturating_sub(1);
                app.account.set(Some(last));
                app.folder.set(INBOX);
                app.set_view(View::Mail);
            }
            if should_save_cache && *app.cache_ready.peek() && cache_writer.is_some() {
                // Just note that a save is due; the saver builds it in small slices.
                app.request_cache_save();
            }
        }
    });
}

fn notification_sound_data(sound: NotificationSound) -> Option<Cow<'static, [u8]>> {
    match sound {
        NotificationSound::Muted => None,
        NotificationSound::Classic => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-classic.mp3")[..],
        )),
        NotificationSound::Center => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-center.mp3")[..],
        )),
        NotificationSound::Document => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-document.mp3")[..],
        )),
        NotificationSound::GameBonus => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-game-bonus.mp3")[..],
        )),
        NotificationSound::Good => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-good.mp3")[..],
        )),
        NotificationSound::Mars => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-mars.mp3")[..],
        )),
        NotificationSound::Mercury => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-mercury.mp3")[..],
        )),
        NotificationSound::Message => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-message.mp3")[..],
        )),
        NotificationSound::Simple => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-simple.mp3")[..],
        )),
        NotificationSound::Space => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-space.mp3")[..],
        )),
        NotificationSound::Ufo => Some(Cow::Borrowed(
            &include_bytes!("../assets/sounds/notification-ufo.mp3")[..],
        )),
        NotificationSound::WhyThePhotonWouldYouUseThisSound => Some(Cow::Borrowed(
            &include_bytes!(
                "../assets/sounds/notification-why-the-photon-would-you-use-this-sound.mp3"
            )[..],
        )),
    }
}

fn event_removes_mail(mail: &crate::model::Mail, event: &crate::mail::Event) -> bool {
    match event {
        crate::mail::Event::FolderSynced {
            account,
            folder,
            uids,
        } => {
            mail.account == *account
                && mail.folder == *folder
                && mail.uid != 0
                && !uids.contains(&mail.uid)
        }
        crate::mail::Event::Removed {
            account,
            folder,
            uids,
        } => mail.account == *account && mail.folder == *folder && uids.contains(&mail.uid),
        crate::mail::Event::Reset { account, folder } => {
            mail.account == *account && mail.folder == *folder
        }
        crate::mail::Event::AccountRemoved { index } => mail.account == *index,
        _ => false,
    }
}

fn adjust_account_index(
    account: Option<usize>,
    removed_index: usize,
    remaining_accounts: usize,
) -> Option<usize> {
    account.and_then(|account| {
        if remaining_accounts == 0 {
            return None;
        }
        if account == removed_index {
            Some(removed_index.min(remaining_accounts - 1))
        } else if account > removed_index {
            Some(account - 1)
        } else {
            Some(account)
        }
    })
}

fn remap_account_folders(folders: &mut HashSet<(usize, usize)>, removed_index: usize) {
    let existing = std::mem::take(folders);
    *folders = existing
        .into_iter()
        .filter_map(|(account, folder)| {
            if account == removed_index {
                None
            } else if account > removed_index {
                Some((account - 1, folder))
            } else {
                Some((account, folder))
            }
        })
        .collect();
}

fn play_notification_sound(sound: Cow<'static, [u8]>) {
    let Ok(stream) = OutputStreamBuilder::open_default_stream() else {
        return;
    };
    let sink = Sink::connect_new(stream.mixer());
    let Ok(decoder) = Decoder::try_from(Cursor::new(sound)) else {
        return;
    };
    sink.append(decoder);
    sink.sleep_until_end();
}

pub fn preview_notification_sound(sound: NotificationSound) {
    if let Some(sound) = notification_sound_data(sound) {
        std::thread::spawn(move || play_notification_sound(sound));
    }
}

fn mail_in_folder_view(
    mail: &Mail,
    account: Option<usize>,
    folder: usize,
    unread_only: bool,
    starred_only: bool,
    retained_unread_mail: Option<(usize, usize, u32)>,
) -> bool {
    !mail.removed
        && (!starred_only || mail.starred)
        && (starred_only || mail.folder == folder)
        && account.map_or(true, |a| mail.account == a)
        && (!unread_only
            || mail.unread
            || retained_unread_mail == Some((mail.account, mail.folder, mail.uid)))
}

#[cfg_attr(not(test), allow(dead_code))]
fn visible_mail_indices(
    mails: &[Mail],
    account: Option<usize>,
    folder: usize,
    unread_only: bool,
    starred_only: bool,
    retained_unread_mail: Option<(usize, usize, u32)>,
) -> Vec<usize> {
    let mut visible = visible_mail_indices_unsorted(
        mails,
        account,
        folder,
        unread_only,
        starred_only,
        retained_unread_mail,
    );
    visible.sort_by_key(|&index| Reverse((mails[index].ts, mails[index].uid)));
    visible
}

/// The mails in a view, in store order (no sorting).
fn visible_mail_indices_unsorted(
    mails: &[Mail],
    account: Option<usize>,
    folder: usize,
    unread_only: bool,
    starred_only: bool,
    retained_unread_mail: Option<(usize, usize, u32)>,
) -> Vec<usize> {
    mails
        .iter()
        .enumerate()
        .filter(|(_, mail)| {
            mail_in_folder_view(
                mail,
                account,
                folder,
                unread_only,
                starred_only,
                retained_unread_mail,
            )
        })
        .map(|(index, _)| index)
        .collect()
}

/// Rows `page * per_page ..` of `indices` in newest-first order, without sorting all of
/// them: a partial selection is O(n), a full sort is O(n log n) on every render.
/// Ties keep store order, matching the stable sort in `visible_mail_indices`.
fn newest_first_page(
    mails: &[Mail],
    mut indices: Vec<usize>,
    page: usize,
    per_page: usize,
) -> (usize, Vec<usize>) {
    let total = indices.len();
    let end = page.saturating_add(1).saturating_mul(per_page).min(total);
    let start = (page * per_page).min(end);
    if end == 0 {
        return (total, Vec::new());
    }
    let key = |&index: &usize| (Reverse((mails[index].ts, mails[index].uid)), index);
    if end < total {
        indices.select_nth_unstable_by_key(end - 1, key);
        indices.truncate(end);
    }
    indices.sort_by_key(key);
    (total, indices.split_off(start))
}

/// Case-insensitive substring test that never allocates. `needle` must already be
/// lowercase. ASCII needles compare bytes directly (safe on UTF-8 because ASCII bytes never
/// occur inside multi-byte sequences); other needles fall back to `to_lowercase`.
pub(crate) fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if !needle.is_ascii() {
        return haystack.to_lowercase().contains(needle);
    }
    let hay = haystack.as_bytes();
    let pat = needle.as_bytes();
    if pat.len() > hay.len() {
        return false;
    }
    let first = pat[0];
    let last_start = hay.len() - pat.len();
    let mut i = 0;
    while i <= last_start {
        if hay[i].to_ascii_lowercase() == first
            && hay[i + 1..i + pat.len()]
                .iter()
                .zip(&pat[1..])
                .all(|(h, p)| h.to_ascii_lowercase() == *p)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// `query` must already be trimmed and lowercase.
pub(crate) fn mail_matches_search_query(mail: &Mail, query: &str) -> bool {
    contains_ignore_case(&mail.subject, query)
        || contains_ignore_case(&mail.from, query)
        || contains_ignore_case(&mail.from_email, query)
        || contains_ignore_case(&mail.to, query)
        || contains_ignore_case(&mail.to_email, query)
        || contains_ignore_case(&mail.preview, query)
        || match &mail.body {
            BodyState::Loaded { text, .. } => contains_ignore_case(text, query),
            _ => false,
        }
}

impl AppState {
    /// Mails in the current account + folder, or starred mail for the selected account scope.
    pub fn visible(&self) -> Vec<usize> {
        let (_, all) = self.visible_page_of(0, usize::MAX / 2);
        all
    }

    /// Total number of mails in the current view and one newest-first page of them
    /// (`page` counts from 0). Much cheaper than `visible()` for big mailboxes.
    pub fn visible_page_of(&self, page: usize, per_page: usize) -> (usize, Vec<usize>) {
        let folder = *self.folder.read();
        let unread_only = *self.unread_only.read();
        let starred_only = *self.starred_only.read();
        let account = *self.account.read();
        let retained_unread_mail = if unread_only {
            *self.unread_filter_selection.read()
        } else {
            None
        };
        let _span = crate::profile::span("visible_page_of");
        let store = self.store.read();
        let unsorted = if let Some(label_id) = *self.selected_custom_label.read() {
            visible_mail_indices_unsorted(&store.mails, None, folder, false, false, None)
                .into_iter()
                .filter(|&index| store.mails[index].custom_label_ids.contains(&label_id))
                .collect()
        } else {
            visible_mail_indices_unsorted(
                &store.mails,
                account,
                folder,
                unread_only,
                starred_only,
                retained_unread_mail,
            )
        };
        newest_first_page(&store.mails, unsorted, page, per_page)
    }

    /// Filter visible mails by a search query, checking subject, sender, recipient,
    /// preview text, and loaded body content.
    #[allow(dead_code)]
    pub fn search_visible(&self, query: &str) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return self.visible();
        }

        let visible = self.visible();
        let store = self.store.read();
        visible
            .into_iter()
            .filter(|&i| mail_matches_search_query(&store.mails[i], &query))
            .collect()
    }

    /// The mails on the message list page currently shown (at most one page), for keyboard
    /// navigation. Never scans the mailbox, so it is safe to call on every key press.
    pub fn filtered_visible(&self) -> Vec<usize> {
        self.visible_page.peek().clone()
    }

    /// Whether mail `i` belongs to the current view and matches the active search. O(1).
    fn mail_in_current_view(&self, i: usize) -> bool {
        let folder = *self.folder.read();
        let unread_only = *self.unread_only.read();
        let starred_only = *self.starred_only.read();
        let account = *self.account.read();
        let store = self.store.read();
        let Some(mail) = store.mails.get(i) else {
            return false;
        };
        let in_view = if let Some(label_id) = *self.selected_custom_label.read() {
            mail_in_folder_view(mail, None, folder, false, false, None)
                && mail.custom_label_ids.contains(&label_id)
        } else {
            let retained = if unread_only {
                *self.unread_filter_selection.read()
            } else {
                None
            };
            mail_in_folder_view(mail, account, folder, unread_only, starred_only, retained)
        };
        if !in_view {
            return false;
        }
        let query = self.search_query.peek().trim().to_lowercase();
        query.is_empty() || mail_matches_search_query(mail, &query)
    }

    /// The selected mail, if it's in the current view (respects search filter). Stays open
    /// when the list moves to another page.
    pub fn open(&self) -> Option<usize> {
        (*self.selected.read()).filter(|&i| self.mail_in_current_view(i))
    }

    pub fn is_unread(&self, i: usize) -> bool {
        self.store.read().mails.get(i).is_some_and(|m| m.unread)
    }

    /// Unread mails in one folder of one account.
    pub fn account_folder_unread(&self, a: usize, f: usize) -> usize {
        self.folder_unread(Some(a), f)
    }

    /// Unread mails in one folder across the selected account scope.
    pub fn folder_unread(&self, account: Option<usize>, folder: usize) -> usize {
        self.store
            .read()
            .mails
            .iter()
            .filter(|m| {
                !m.removed
                    && account.map_or(true, |a| m.account == a)
                    && m.folder == folder
                    && m.unread
            })
            .count()
    }

    /// Unread inbox mails for one account, or all accounts for `None`.
    pub fn inbox_unread(&self, a: Option<usize>) -> usize {
        self.folder_unread(a, INBOX)
    }

    /// Unread starred mails across all folders of one account.
    pub fn account_starred_unread(&self, account: usize) -> usize {
        self.store
            .read()
            .mails
            .iter()
            .filter(|m| !m.removed && m.account == account && m.starred && m.unread)
            .count()
    }

    /// Unread starred mails across all accounts and folders.
    pub fn starred_unread(&self) -> usize {
        self.store
            .read()
            .mails
            .iter()
            .filter(|m| !m.removed && m.starred && m.unread)
            .count()
    }

    pub fn custom_label_unread(&self, label_id: u64) -> usize {
        self.store
            .read()
            .mails
            .iter()
            .filter(|mail| {
                mail.unread && !mail.removed && mail.custom_label_ids.contains(&label_id)
            })
            .count()
    }

    pub fn sidebar_account_indices(&self) -> Vec<usize> {
        let account_ids: Vec<String> = self
            .store
            .read()
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .collect();
        self.settings
            .read()
            .ordered_account_ids(&account_ids)
            .iter()
            .filter_map(|id| account_ids.iter().position(|account_id| account_id == id))
            .collect()
    }

    pub fn reorder_sidebar_accounts(&mut self, from_id: &str, to_id: &str) {
        let account_ids: Vec<String> = self
            .store
            .read()
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .collect();
        self.update_settings(|settings| {
            settings.reorder_sidebar_accounts(&account_ids, from_id, to_id);
        });
    }

    pub fn set_account_color(&mut self, index: usize, color: crate::theme::Rgb) {
        if self.store.read().demo {
            if let Some(account) = self.store.write().accounts.get_mut(index) {
                account.color = color;
            }
            return;
        }

        let mut configs = config::load_accounts();
        let Some(cfg) = configs.get_mut(index) else {
            return;
        };
        if cfg.color == Some(color) {
            return;
        }
        cfg.color = Some(color);
        let cfg = cfg.clone();
        if let Some(account) = self.store.write().accounts.get_mut(index) {
            account.color = color;
        }
        self.update_account_config(index, cfg);
    }

    pub fn send(&self, account: usize, cmd: WorkerCmd) {
        self.engine.peek().account(account, cmd);
    }

    pub fn go(&mut self, account: Option<usize>, folder: usize) {
        self.cancel_mark_read_timer();
        self.unread_filter_selection.set(None);
        self.clear_bulk_selection();
        self.account.set(account);
        self.folder.set(folder);
        self.starred_only.set(false);
        self.selected_custom_label.set(None);
        self.set_view(View::Mail);

        // Make sure what's on screen is fresh. Workers skip folders synced in the last
        // few seconds, so this is cheap to call on every navigation.
        let accounts = self.store.peek().accounts.len();
        match account {
            Some(a) => self.send(a, WorkerCmd::SyncFolder { folder }),
            None => (0..accounts).for_each(|a| self.send(a, WorkerCmd::SyncFolder { folder })),
        }
    }

    pub fn go_starred(&mut self, account: usize) {
        self.cancel_mark_read_timer();
        self.unread_filter_selection.set(None);
        self.clear_bulk_selection();
        self.account.set(Some(account));
        self.folder.set(INBOX);
        self.starred_only.set(true);
        self.selected_custom_label.set(None);
        self.set_view(View::Mail);
    }

    pub fn go_global_starred(&mut self) {
        self.cancel_mark_read_timer();
        self.unread_filter_selection.set(None);
        self.clear_bulk_selection();
        self.account.set(None);
        self.folder.set(INBOX);
        self.starred_only.set(true);
        self.selected_custom_label.set(None);
        self.set_view(View::Mail);
    }

    pub fn go_custom_label(&mut self, label_id: u64) {
        self.cancel_mark_read_timer();
        self.unread_filter_selection.set(None);
        self.clear_bulk_selection();
        self.account.set(None);
        self.folder.set(INBOX);
        self.unread_only.set(false);
        self.starred_only.set(false);
        self.selected_custom_label.set(Some(label_id));
        self.selected.set(None);
        self.set_view(View::Mail);
    }

    pub fn set_view(&self, view: View) {
        if *self.view.peek() != view {
            self.cancel_mark_read_timer();
            let mut bulk_selected = self.bulk_selected.clone();
            bulk_selected.write().clear();
        }
        let mut current_view = self.view.clone();
        current_view.set(view);
    }

    pub fn cancel_mark_read_timer(&self) {
        let mut generation = self.mark_read_generation.clone();
        let mut generation = generation.write();
        *generation = generation.wrapping_add(1);
    }

    pub fn set_unread_only(&mut self, unread_only: bool) {
        if *self.unread_only.read() != unread_only {
            self.unread_filter_selection.set(None);
            self.clear_bulk_selection();
            self.unread_only.set(unread_only);
        }
    }

    /// Ask the cache saver to persist the store soon.
    pub fn request_cache_save(&self) {
        let mut requested = self.cache_save_requested;
        if !*requested.peek() {
            requested.set(true);
        }
    }

    pub fn toggle_bulk_selection(&mut self, index: usize) {
        let mut selected = self.bulk_selected.write();
        toggle_index_selection(&mut selected, index);
    }

    pub fn set_bulk_selection(&mut self, indices: &[usize], selected: bool) {
        let mut bulk_selected = self.bulk_selected.write();
        set_visible_selection(&mut bulk_selected, indices, selected);
    }

    pub fn clear_bulk_selection(&mut self) {
        self.bulk_selected.write().clear();
    }

    /// Select a mail and fetch its body if it isn't already cached. Unread messages
    /// are marked read immediately or after the configured delay.
    pub fn select(&mut self, i: usize) {
        self.set_view(View::Mail);
        self.selected.set(Some(i));
        let previously_retained = *self.unread_filter_selection.read();
        self.unread_filter_selection.set(None);
        let mark_read_generation = {
            let mut generation = self.mark_read_generation.write();
            *generation = generation.wrapping_add(1);
            *generation
        };
        let mark_read_after = self.settings.read().mark_read_after_millis;

        let (account, folder, uid, was_unread, needs_body) = {
            let store = self.store.read();
            let Some(m) = store.mails.get(i) else { return };
            (
                m.account,
                m.folder,
                m.uid,
                m.unread,
                matches!(m.body, BodyState::NotLoaded),
            )
        };
        if (was_unread || previously_retained == Some((account, folder, uid)))
            && *self.unread_only.read()
        {
            self.unread_filter_selection
                .set(Some((account, folder, uid)));
        }

        {
            let mut store = self.store.write();
            if needs_body && uid != 0 {
                store.mails[i].body = BodyState::Loading;
            }
        }
        if uid != 0 {
            if needs_body {
                self.send(account, WorkerCmd::FetchBody { folder, uid });
            }
        }
        if was_unread {
            if mark_read_after == 0 {
                self.mark_mail_read(i, account, folder, uid);
            } else {
                let mut state = *self;
                spawn(async move {
                    futures_timer::Delay::new(Duration::from_millis(u64::from(mark_read_after)))
                        .await;
                    if *state.mark_read_generation.read() == mark_read_generation
                        && *state.selected.read() == Some(i)
                        && *state.view.read() == View::Mail
                    {
                        state.mark_mail_read(i, account, folder, uid);
                    }
                });
            }
        }
    }

    fn mark_mail_read(&mut self, index: usize, account: usize, folder: usize, uid: u32) {
        let should_mark = {
            let mut store = self.store.write();
            let Some(mail) = store.mails.get_mut(index) else {
                return;
            };
            if mail.account != account || mail.uid != uid || !mail.unread {
                false
            } else {
                mail.unread = false;
                true
            }
        };
        if should_mark && uid != 0 {
            self.send(
                account,
                WorkerCmd::SetSeen {
                    folder,
                    uid,
                    seen: true,
                },
            );
        }
    }

    pub fn toggle_expanded(&mut self, a: usize) {
        let mut expanded = self.expanded.write();
        if expanded.len() <= a {
            expanded.resize(a + 1, true);
        }
        expanded[a] = !expanded[a];
    }

    pub fn is_expanded(&self, a: usize) -> bool {
        self.expanded.read().get(a).copied().unwrap_or(true)
    }

    pub fn set_all_expanded(&mut self, account_count: usize, expanded: bool) {
        let mut account_expansion = self.expanded.write();
        account_expansion.resize(account_count, true);
        account_expansion.fill(expanded);
    }

    pub fn archive(&mut self, i: usize) {
        self.move_mail(i, ARCHIVE);
    }

    pub fn unarchive(&mut self, i: usize) {
        self.move_mail(i, INBOX);
    }

    pub fn mark_as_spam(&mut self, i: usize) {
        self.move_mail(i, SPAM);
    }

    pub fn mark_as_not_spam(&mut self, i: usize) {
        self.move_mail(i, INBOX);
    }

    pub fn trash(&mut self, i: usize) {
        self.move_mail(i, TRASH);
    }

    fn move_mail(&mut self, i: usize, to: usize) {
        let (account, folder, uid, demo) = {
            let store = self.store.read();
            let Some(m) = store.mails.get(i) else { return };
            (m.account, m.folder, m.uid, store.demo)
        };
        if folder == to {
            return;
        }
        self.bulk_selected.write().remove(&i);
        if demo || uid == 0 {
            // Demo mail has no server: just file it locally.
            self.store.write().mails[i].folder = to;
            return;
        }
        // Optimistic: disappear now; the worker moves it and re-syncs both folders
        // (and sends `Restore` if the server refuses).
        self.store.write().tombstone(i);
        self.send(account, WorkerCmd::MoveTo { folder, uid, to });
    }

    pub fn toggle_read(&mut self, i: usize) {
        let unread = self
            .store
            .read()
            .mails
            .get(i)
            .is_some_and(|mail| mail.unread);
        self.set_unread(i, !unread);
    }

    pub fn set_unread(&mut self, i: usize, unread: bool) {
        let (account, folder, uid, now_unread) = {
            let mut store = self.store.write();
            let Some(m) = store.mails.get_mut(i) else {
                return;
            };
            if m.unread == unread {
                return;
            }
            m.unread = unread;
            (m.account, m.folder, m.uid, m.unread)
        };
        if uid != 0 {
            self.send(
                account,
                WorkerCmd::SetSeen {
                    folder,
                    uid,
                    seen: !now_unread,
                },
            );
        }
    }

    pub fn bulk_archive(&mut self, indices: &[usize]) {
        let target_archived = {
            let store = self.store.read();
            bulk_toggle_target(indices.iter().map(|index| {
                store
                    .mails
                    .get(*index)
                    .is_some_and(|mail| mail.folder == ARCHIVE)
            }))
        };
        let destination = if target_archived { ARCHIVE } else { INBOX };
        for &index in indices {
            self.move_mail(index, destination);
        }
        self.clear_bulk_selection();
    }

    pub fn bulk_spam(&mut self, indices: &[usize]) {
        let target_spam = {
            let store = self.store.read();
            bulk_toggle_target(indices.iter().map(|index| {
                store
                    .mails
                    .get(*index)
                    .is_some_and(|mail| mail.folder == SPAM)
            }))
        };
        let destination = if target_spam { SPAM } else { INBOX };
        for &index in indices {
            self.move_mail(index, destination);
        }
        self.clear_bulk_selection();
    }

    pub fn bulk_toggle_trash(&mut self, indices: &[usize]) {
        let target_trashed = {
            let store = self.store.read();
            bulk_toggle_target(indices.iter().map(|index| {
                store
                    .mails
                    .get(*index)
                    .is_some_and(|mail| mail.folder == TRASH)
            }))
        };
        let destination = if target_trashed { TRASH } else { INBOX };
        for &index in indices {
            self.move_mail(index, destination);
        }
        self.clear_bulk_selection();
    }

    pub fn bulk_trash(&mut self, indices: &[usize]) {
        for &index in indices {
            self.trash(index);
        }
        self.clear_bulk_selection();
    }

    pub fn bulk_set_unread(&mut self, indices: &[usize], unread: bool) {
        for &index in indices {
            self.set_unread(index, unread);
        }
        self.clear_bulk_selection();
    }

    pub fn toggle_star(&mut self, i: usize) {
        let target_starred = self
            .store
            .read()
            .mails
            .get(i)
            .is_some_and(|mail| !mail.starred);
        self.set_starred(i, target_starred);
    }

    pub fn bulk_toggle_star(&mut self, indices: &[usize]) {
        let target_starred = {
            let store = self.store.read();
            bulk_toggle_target(
                indices
                    .iter()
                    .map(|index| store.mails.get(*index).is_some_and(|mail| mail.starred)),
            )
        };
        for &index in indices {
            self.set_starred(index, target_starred);
        }
        self.clear_bulk_selection();
    }

    fn set_starred(&mut self, i: usize, starred: bool) {
        let (account, folder, uid, starred) = {
            let mut store = self.store.write();
            let Some(mail) = store.mails.get_mut(i) else {
                return;
            };
            if mail.starred == starred {
                return;
            }
            mail.starred = starred;
            (mail.account, mail.folder, mail.uid, mail.starred)
        };
        if uid != 0 {
            self.send(
                account,
                WorkerCmd::SetFlagged {
                    folder,
                    uid,
                    flagged: starred,
                },
            );
        }
    }

    /// Sync every folder of one account now (the "Sync now" button).
    pub fn sync_account(&self, account: usize) {
        self.send(account, WorkerCmd::SyncAll);
    }

    /// Sync every folder for every configured account.
    pub fn sync_all_accounts(&self) {
        let accounts = self.store.peek().accounts.len();
        for account in 0..accounts {
            self.sync_account(account);
        }
    }

    pub fn update_settings(&mut self, update: impl FnOnce(&mut AppSettings)) {
        let previous = self.settings.read().clone();
        let updated = {
            let mut settings = self.settings.write();
            update(&mut settings);
            settings.normalize_custom_label_revisions(&previous);
            settings.clone()
        };
        if updated == previous {
            return;
        }
        if updated.run_on_startup != previous.run_on_startup
            && let Err(error) = crate::startup::set_enabled(updated.run_on_startup)
        {
            eprintln!("Could not update startup registration: {error}");
            self.settings.set(previous);
            return;
        }
        updated.save_to_disk();
        if updated.custom_labels != previous.custom_labels {
            self.store.write().set_custom_labels(&updated.custom_labels);
            if *self.cache_ready.peek() && self.cache_writer.peek().is_some() {
                self.request_cache_save();
            }
        }
        if updated.auto_sync_interval() != previous.auto_sync_interval() {
            self.engine
                .peek()
                .set_auto_sync_interval(updated.auto_sync_interval());
        }
    }

    pub fn refresh_openpgp_bodies(&mut self) {
        let selected = *self.selected.peek();
        let selected_message = {
            let mut store = self.store.write();
            for mail in &mut store.mails {
                if !mail.body_cacheable {
                    mail.body = BodyState::NotLoaded;
                    mail.body_cacheable = true;
                    mail.preview = "OpenPGP-encrypted message".to_string();
                    mail.attachments.clear();
                    mail.references.clear();
                    mail.body_cache_stamp = 0;
                }
            }
            selected.and_then(|index| {
                let mail = store.mails.get_mut(index)?;
                if mail.uid == 0 {
                    return None;
                }
                mail.body = BodyState::Loading;
                Some((mail.account, mail.folder, mail.uid))
            })
        };
        if let Some((account, folder, uid)) = selected_message {
            self.send(account, WorkerCmd::FetchBody { folder, uid });
        }
    }

    /// Save a new draft (no existing UID) to the server.
    pub fn save_new_draft(&self, account: usize, raw: String) {
        self.send(account, WorkerCmd::AppendDraft { raw });
    }

    /// Update an existing draft on the server (append the new version, then delete the old).
    pub fn update_draft(&self, account: usize, uid: u32, raw: String) {
        self.send(account, WorkerCmd::UpdateDraft { uid, raw });
    }

    /// Delete a draft from an account's Drafts folder.
    pub fn delete_draft(&self, account: usize, uid: u32) {
        self.send(account, WorkerCmd::DeleteDraft { uid });
    }

    /// Move a draft to a different account: append the new version to the new account and
    /// delete the old one from the old account.
    pub fn move_draft_to_account(
        &self,
        old_account: usize,
        uid: u32,
        new_account: usize,
        raw: String,
    ) {
        self.send(new_account, WorkerCmd::AppendDraft { raw });
        self.delete_draft(old_account, uid);
    }

    /// Switching the sender account of an opened draft: remove the old copy from the account
    /// being left. The next save then creates the draft in the new account.
    pub fn update_draft_move(&self, old_account: usize, uid: u32, _new_account: usize) {
        self.delete_draft(old_account, uid);
    }

    /// Send an email via SMTP. `raw` is the RFC-2822 message. `draft_uid` is the UID of the
    /// draft (in the sending account's Drafts) this message was written from, if any; the
    /// worker deletes it once the message has gone out.
    pub fn send_email(&self, account: usize, raw: String, draft_uid: Option<u32>) {
        self.send(account, WorkerCmd::SendEmail { raw, draft_uid });
    }

    pub fn queue_send_email(
        &mut self,
        account: usize,
        raw: String,
        same_account_draft: Option<u32>,
        other_account_draft: Option<(usize, u32)>,
    ) {
        let delay_seconds = self.settings.read().undo_send_seconds;
        let id = {
            let mut next_id = self.next_pending_send_id.write();
            *next_id = next_id.wrapping_add(1);
            *next_id
        };
        let pending = PendingSend {
            id,
            remaining_seconds: delay_seconds,
            account,
            raw,
            draft_origin: same_account_draft
                .map(|uid| (account, uid))
                .or(other_account_draft),
        };

        if delay_seconds == 0 {
            self.dispatch_pending_send(pending);
        } else {
            self.pending_sends.write().push(pending);
            let mut state = *self;
            spawn_in_window(async move {
                for _ in 0..delay_seconds {
                    futures_timer::Delay::new(Duration::from_secs(1)).await;
                    let expired = {
                        let mut pending_sends = state.pending_sends.write();
                        pending_sends
                            .iter_mut()
                            .find(|pending| pending.id == id)
                            .map(PendingSend::tick)
                    };

                    match expired {
                        Some(true) => {
                            state.commit_pending_send(id);
                            return;
                        }
                        Some(false) => {}
                        None => return,
                    }
                }
            });
        }
    }

    pub fn undo_pending_send(&mut self, id: u64) {
        let pending = {
            let mut pending_sends = self.pending_sends.write();
            pending_sends
                .iter()
                .position(|pending| pending.id == id)
                .map(|index| pending_sends.remove(index))
        };
        let Some(pending) = pending else {
            return;
        };

        if let Some((account, uid)) = pending.draft_origin {
            self.update_draft(account, uid, pending.raw);
        } else {
            self.save_new_draft(pending.account, pending.raw);
        }
        self.store.write().set_notice(
            "Send canceled; message saved to Drafts.",
            NoticeSeverity::Info,
        );
    }

    fn commit_pending_send(&mut self, id: u64) {
        let pending = {
            let mut pending_sends = self.pending_sends.write();
            pending_sends
                .iter()
                .position(|pending| pending.id == id)
                .map(|index| pending_sends.remove(index))
        };
        if let Some(pending) = pending {
            self.dispatch_pending_send(pending);
        }
    }

    fn dispatch_pending_send(&self, pending: PendingSend) {
        let draft_uid = pending.draft_origin.and_then(|(draft_account, uid)| {
            if draft_account == pending.account {
                Some(uid)
            } else {
                self.delete_draft(draft_account, uid);
                None
            }
        });
        self.send_email(pending.account, pending.raw, draft_uid);
    }

    /// Update an account's persisted config (e.g. SMTP settings) and save to disk.
    pub fn update_account_config(&self, index: usize, cfg: crate::mail::AccountConfig) {
        self.engine
            .peek()
            .send(crate::mail::Command::UpdateAccount { index, cfg });
    }

    pub fn remove_account(&self, index: usize) {
        self.engine
            .peek()
            .send(crate::mail::Command::RemoveAccount { index });
    }

    pub fn mark_account_read(&mut self, account: usize) {
        if self.store.read().demo {
            for mail in &mut self.store.write().mails {
                if mail.account == account {
                    mail.unread = false;
                }
            }
            self.request_cache_save();
        } else {
            self.send(account, WorkerCmd::MarkAllRead);
        }
    }
}

fn is_notification_open_response(response: &NotificationResponse) -> bool {
    match response {
        NotificationResponse::Default => true,
        NotificationResponse::Action(action) => action == "default",
        NotificationResponse::Reply(_) | NotificationResponse::Closed(_) => false,
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn show_notification_and_wait(
    summary: &str,
    body: &str,
    notification_channels: NotificationChannels,
    target: Option<NotificationTarget>,
) {
    use dbus::{
        Message,
        arg::messageitem::{MessageItem, MessageItemArray},
        ffidisp::{BusType, Connection, ConnectionItem},
    };

    const NOTIFICATIONS_INTERFACE: &str = "org.freedesktop.Notifications";
    const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

    let Ok(connection) = Connection::get_private(BusType::Session) else {
        return;
    };
    for member in ["ActivationToken", "ActionInvoked", "NotificationClosed"] {
        let rule = format!(
            "path='{NOTIFICATIONS_PATH}',interface='{NOTIFICATIONS_INTERFACE}',member='{member}'"
        );
        if connection.add_match(&rule).is_err() {
            return;
        }
    }

    let Ok(mut notification) = Message::new_method_call(
        NOTIFICATIONS_INTERFACE,
        NOTIFICATIONS_PATH,
        NOTIFICATIONS_INTERFACE,
        "Notify",
    ) else {
        return;
    };
    let actions = MessageItem::new_array(vec![
        "default".to_owned().into(),
        "Open Photon Mail".to_owned().into(),
    ])
    .expect("notification action list must have string values");
    let hints = MessageItem::Array(
        MessageItemArray::new(Vec::new(), "a{sv}".into())
            .expect("empty notification hints must be a dictionary"),
    );
    notification.append_items(&[
        "Photon Mail".to_owned().into(),
        0u32.into(),
        String::new().into(),
        summary.to_owned().into(),
        body.to_owned().into(),
        actions,
        hints,
        (-1i32).into(),
    ]);

    let Ok(reply) = connection.send_with_reply_and_block(notification, 2000) else {
        return;
    };
    let reply_items = reply.get_items();
    let Some(MessageItem::UInt32(notification_id)) = reply_items.first() else {
        return;
    };
    let notification_id = *notification_id;
    let mut activation_token = None;

    for item in connection.iter(1000) {
        let ConnectionItem::Signal(message) = item else {
            continue;
        };
        let member = message.member().map_or_else(String::new, |member| {
            member.into_cstring().to_string_lossy().into_owned()
        });
        let items = message.get_items();

        match member.as_str() {
            "ActivationToken" => {
                if let (Some(MessageItem::UInt32(signal_id)), Some(MessageItem::Str(token))) =
                    (items.first(), items.get(1))
                {
                    if let Some(token) = activation_token_for_notification(
                        notification_id,
                        *signal_id,
                        token.clone(),
                    ) {
                        activation_token = Some(token);
                    }
                }
            }
            "ActionInvoked" => {
                if let (Some(MessageItem::UInt32(signal_id)), Some(MessageItem::Str(action))) =
                    (items.first(), items.get(1))
                {
                    if *signal_id == notification_id
                        && is_notification_open_response(&NotificationResponse::Action(
                            action.clone(),
                        ))
                    {
                        let _ = notification_channels.open_tx.try_send(activation_token);
                        if let Some(target) = target {
                            let _ = notification_channels.target_tx.try_send(target);
                        }
                        return;
                    }
                }
            }
            "NotificationClosed" => {
                if let Some(MessageItem::UInt32(signal_id)) = items.first() {
                    if *signal_id == notification_id {
                        return;
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn activation_token_for_notification(
    notification_id: u32,
    signal_id: u32,
    token: String,
) -> Option<String> {
    (notification_id == signal_id && !token.is_empty()).then_some(token)
}

fn open_notification_mail(app: &mut AppState, target: NotificationTarget) {
    let index = find_notification_mail_index(&app.store.read(), target);
    app.search_query.set(String::new());
    app.set_unread_only(false);
    app.go(Some(target.account), crate::mail::INBOX);
    if let Some(index) = index {
        app.select(index);
    }
}

fn find_notification_mail_index(store: &Store, target: NotificationTarget) -> Option<usize> {
    store.mails.iter().position(|mail| {
        !mail.removed
            && mail.account == target.account
            && mail.folder == crate::mail::INBOX
            && mail.uid == target.uid
    })
}

fn new_mail_notification(messages: &[NewMailMessage]) -> (String, String) {
    let Some(first) = messages.first() else {
        return ("New mail".to_string(), "You have new mail.".to_string());
    };

    let from = if first.from.trim().is_empty() {
        "Unknown sender"
    } else {
        first.from.trim()
    };
    let subject = if first.subject.trim().is_empty() {
        "(no subject)"
    } else {
        first.subject.trim()
    };

    if messages.len() == 1 {
        (format!("New email from {from}"), subject.to_string())
    } else {
        (
            format!("{} new emails", messages.len()),
            format!("{from}: {subject}\nand {} more", messages.len() - 1),
        )
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn single_message_notification_shows_sender_and_subject() {
        let (summary, body) = new_mail_notification(&[NewMailMessage {
            uid: 1,
            from: "Alice".to_string(),
            subject: "Project update".to_string(),
        }]);

        assert_eq!(summary, "New email from Alice");
        assert_eq!(body, "Project update");
    }

    #[test]
    fn grouped_notification_reports_the_number_of_remaining_messages() {
        let messages = vec![
            NewMailMessage {
                uid: 1,
                from: "Alice".to_string(),
                subject: "Project update".to_string(),
            },
            NewMailMessage {
                uid: 2,
                from: "Bob".to_string(),
                subject: "Schedule".to_string(),
            },
        ];
        let (summary, body) = new_mail_notification(&messages);

        assert_eq!(summary, "2 new emails");
        assert_eq!(body, "Alice: Project update\nand 1 more");
    }

    #[test]
    fn default_notification_response_opens_the_app() {
        assert!(is_notification_open_response(
            &NotificationResponse::Default
        ));
        assert!(is_notification_open_response(
            &NotificationResponse::Action("default".to_string())
        ));
        assert!(!is_notification_open_response(
            &NotificationResponse::Action("archive".to_string())
        ));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn activation_token_is_matched_to_its_notification() {
        assert_eq!(
            activation_token_for_notification(7, 7, "plasma-token".to_string()),
            Some("plasma-token".to_string())
        );
        assert_eq!(
            activation_token_for_notification(7, 8, "other-token".to_string()),
            None
        );
        assert_eq!(activation_token_for_notification(7, 7, String::new()), None);
    }

    #[test]
    fn notification_target_resolves_the_matching_inbox_message() {
        let mut store = Store::demo();
        for (index, mail) in store.mails.iter_mut().enumerate() {
            mail.uid = index as u32 + 1;
        }
        let index = store
            .mails
            .iter()
            .position(|mail| mail.folder == crate::mail::INBOX)
            .unwrap();
        let mail = &store.mails[index];
        let target = NotificationTarget {
            account: mail.account,
            uid: mail.uid,
        };

        assert_eq!(find_notification_mail_index(&store, target), Some(index));
        assert_eq!(
            find_notification_mail_index(
                &store,
                NotificationTarget {
                    account: usize::MAX,
                    uid: target.uid,
                }
            ),
            None
        );
    }

    #[test]
    fn sync_completion_invalidates_a_selected_cached_message_only_when_missing() {
        let mut mail = Store::demo().mails[0].clone();
        mail.uid = 42;
        let event = crate::mail::Event::FolderSynced {
            account: mail.account,
            folder: mail.folder,
            uids: vec![43],
        };
        assert!(event_removes_mail(&mail, &event));

        let event = crate::mail::Event::FolderSynced {
            account: mail.account,
            folder: mail.folder,
            uids: vec![42],
        };
        assert!(!event_removes_mail(&mail, &event));
    }
}

#[cfg(test)]
fn visible_selection(selected: Option<usize>, visible: &[usize]) -> Option<usize> {
    selected.filter(|selected| visible.contains(selected))
}

fn toggle_index_selection(selected: &mut HashSet<usize>, index: usize) {
    if !selected.remove(&index) {
        selected.insert(index);
    }
}

fn set_visible_selection(selected: &mut HashSet<usize>, indices: &[usize], select: bool) {
    if select {
        selected.extend(indices.iter().copied());
    } else {
        selected.clear();
    }
}

pub(crate) fn bulk_toggle_target(statuses: impl IntoIterator<Item = bool>) -> bool {
    !statuses.into_iter().all(|active| active)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        bulk_toggle_target, set_visible_selection, toggle_index_selection, visible_mail_indices,
        visible_selection,
    };
    use crate::{
        mail::{ARCHIVE, INBOX, SPAM, TRASH},
        model::Store,
    };

    #[test]
    fn account_starred_view_includes_other_folders_but_excludes_other_accounts_and_removed_mail() {
        let base = Store::demo().mails[0].clone();

        let mut inbox = base.clone();
        inbox.account = 0;
        inbox.folder = INBOX;
        inbox.uid = 1;
        inbox.ts = 10;
        inbox.starred = false;

        let mut archived_star = base.clone();
        archived_star.account = 1;
        archived_star.folder = ARCHIVE;
        archived_star.uid = 2;
        archived_star.ts = 20;
        archived_star.starred = true;
        archived_star.unread = false;

        let mut unread_star = base.clone();
        unread_star.account = 0;
        unread_star.folder = TRASH;
        unread_star.uid = 3;
        unread_star.ts = 30;
        unread_star.starred = true;
        unread_star.unread = true;

        let mut removed_star = base;
        removed_star.account = 0;
        removed_star.folder = INBOX;
        removed_star.uid = 4;
        removed_star.ts = 40;
        removed_star.starred = true;
        removed_star.removed = true;

        let mails = vec![inbox, archived_star, unread_star, removed_star];

        assert_eq!(
            visible_mail_indices(&mails, None, INBOX, false, true, None),
            vec![2, 1]
        );
        assert_eq!(
            visible_mail_indices(&mails, None, INBOX, true, true, None),
            vec![2]
        );
        assert_eq!(
            visible_mail_indices(&mails, Some(0), INBOX, false, true, None),
            vec![2]
        );
        assert_eq!(
            visible_mail_indices(&mails, Some(0), INBOX, true, true, None),
            vec![2]
        );
        assert_eq!(
            visible_mail_indices(&mails, Some(1), INBOX, false, true, None),
            vec![1]
        );
        assert_eq!(
            visible_mail_indices(&mails, Some(0), INBOX, false, false, None),
            vec![0]
        );
    }

    #[test]
    fn global_spam_view_includes_spam_from_all_accounts_only() {
        let base = Store::demo().mails[0].clone();

        let mut spam_first_account = base.clone();
        spam_first_account.account = 0;
        spam_first_account.folder = SPAM;
        spam_first_account.uid = 1;
        spam_first_account.ts = 10;

        let mut spam_second_account = base.clone();
        spam_second_account.account = 1;
        spam_second_account.folder = SPAM;
        spam_second_account.uid = 2;
        spam_second_account.ts = 20;

        let mut inbox = base.clone();
        inbox.account = 0;
        inbox.folder = INBOX;
        inbox.uid = 3;
        inbox.ts = 30;

        let mut removed_spam = base;
        removed_spam.account = 1;
        removed_spam.folder = SPAM;
        removed_spam.uid = 4;
        removed_spam.ts = 40;
        removed_spam.removed = true;

        let mails = vec![spam_first_account, spam_second_account, inbox, removed_spam];

        assert_eq!(
            visible_mail_indices(&mails, None, SPAM, false, false, None),
            vec![1, 0]
        );
    }

    #[test]
    fn unread_filter_keeps_the_selected_message_visible_after_it_is_read() {
        let mut selected_mail = Store::demo().mails[0].clone();
        selected_mail.account = 0;
        selected_mail.folder = INBOX;
        selected_mail.uid = 1;
        selected_mail.ts = 10;
        selected_mail.unread = false;
        let mut unread_mail = selected_mail.clone();
        unread_mail.uid = 2;
        unread_mail.ts = 20;
        unread_mail.unread = true;
        let mut other_read_mail = selected_mail.clone();
        other_read_mail.uid = 3;
        other_read_mail.ts = 30;
        let mails = vec![selected_mail, unread_mail, other_read_mail];

        assert_eq!(
            visible_mail_indices(&mails, None, INBOX, true, false, None),
            vec![1]
        );
        assert_eq!(
            visible_mail_indices(&mails, None, INBOX, true, false, Some((0, INBOX, 1))),
            vec![1, 0]
        );
    }

    #[test]
    fn no_selection_does_not_open_first_visible_message() {
        assert_eq!(visible_selection(None, &[0, 1]), None);
    }

    #[test]
    fn selection_opens_only_when_message_is_visible() {
        assert_eq!(visible_selection(Some(1), &[0, 1]), Some(1));
        assert_eq!(visible_selection(Some(1), &[0]), None);
    }

    #[test]
    fn bulk_selection_supports_row_toggles_and_selecting_or_clearing_all() {
        let mut selected = HashSet::from([9]);

        toggle_index_selection(&mut selected, 1);
        assert_eq!(selected, HashSet::from([1, 9]));
        toggle_index_selection(&mut selected, 1);
        assert_eq!(selected, HashSet::from([9]));

        set_visible_selection(&mut selected, &[1, 2, 3], true);
        assert_eq!(selected, HashSet::from([1, 2, 3, 9]));
        set_visible_selection(&mut selected, &[1, 2, 3], false);
        assert!(selected.is_empty());
    }

    #[test]
    fn bulk_toggle_targets_enable_mixed_or_inactive_statuses() {
        assert!(bulk_toggle_target([false, false]));
        assert!(bulk_toggle_target([true, false]));
        assert!(!bulk_toggle_target([true, true]));
    }
}
