use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use freya::prelude::*;
use serde::{Deserialize, Serialize};

use crate::{
    icons::PLAY,
    labels::{CustomLabel, LabelCondition},
    pgp::KeyInfo,
    state::AppState,
    theme::{AccentColor, BackgroundHue, DARK, ThemeMode, current_palette_index, set_current},
    widgets::{divider, icon},
};

const AUTO_SYNC_OPTIONS: &[(u32, &str)] = &[
    (0, "Off"),
    (5, "5 sec"),
    (15, "15 sec"),
    (30, "30 sec"),
    (60, "1 min"),
    (300, "5 min"),
];
const MARK_READ_OPTIONS: &[(u32, &str)] = &[
    (0, "Instant"),
    (500, "0.5 sec"),
    (1000, "1 sec"),
    (2000, "2 sec"),
    (3000, "3 sec"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
pub enum NotificationSound {
    #[serde(rename = "muted")]
    Muted,
    #[default]
    #[serde(rename = "notification-classic")]
    Classic,
    #[serde(rename = "notification-center")]
    Center,
    #[serde(rename = "notification-document")]
    Document,
    #[serde(rename = "notification-game-bonus")]
    GameBonus,
    #[serde(rename = "notification-good")]
    Good,
    #[serde(rename = "notification-mars")]
    Mars,
    #[serde(rename = "notification-mercury")]
    Mercury,
    #[serde(rename = "notification-message")]
    Message,
    #[serde(rename = "notification-simple")]
    Simple,
    #[serde(rename = "notification-space")]
    Space,
    #[serde(rename = "notification-ufo")]
    Ufo,
    #[serde(rename = "notification-why-the-photon-would-you-use-this-sound")]
    WhyThePhotonWouldYouUseThisSound,
}

impl NotificationSound {
    fn id(self) -> &'static str {
        match self {
            Self::Muted => "muted",
            Self::Classic => "notification-classic",
            Self::Center => "notification-center",
            Self::Document => "notification-document",
            Self::GameBonus => "notification-game-bonus",
            Self::Good => "notification-good",
            Self::Mars => "notification-mars",
            Self::Mercury => "notification-mercury",
            Self::Message => "notification-message",
            Self::Simple => "notification-simple",
            Self::Space => "notification-space",
            Self::Ufo => "notification-ufo",
            Self::WhyThePhotonWouldYouUseThisSound => {
                "notification-why-the-photon-would-you-use-this-sound"
            }
        }
    }
}

pub const NOTIFICATION_SOUND_OPTIONS: &[(NotificationSound, &str)] = &[
    (NotificationSound::Muted, "Muted"),
    (NotificationSound::Classic, "Classic"),
    (NotificationSound::Center, "Center"),
    (NotificationSound::Document, "Document"),
    (NotificationSound::GameBonus, "Game Bonus"),
    (NotificationSound::Good, "Good"),
    (NotificationSound::Mars, "Mars"),
    (NotificationSound::Mercury, "Mercury"),
    (NotificationSound::Message, "Message"),
    (NotificationSound::Simple, "Simple"),
    (NotificationSound::Space, "Space"),
    (NotificationSound::Ufo, "UFO"),
    (
        NotificationSound::WhyThePhotonWouldYouUseThisSound,
        "Why the photon would you use this sound",
    ),
];

const NOTIFICATION_SOUND_OPTION_HEIGHT: f32 = 34.;
const LONG_NOTIFICATION_SOUND_OPTION_HEIGHT: f32 = 60.;
const DEFAULT_BACKGROUND_INTENSITY: u8 = 15;

fn notification_sound_option_height(sound: NotificationSound) -> f32 {
    if sound == NotificationSound::WhyThePhotonWouldYouUseThisSound {
        LONG_NOTIFICATION_SOUND_OPTION_HEIGHT
    } else {
        NOTIFICATION_SOUND_OPTION_HEIGHT
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct AppSettings {
    pub block_tracking_pixels: bool,
    pub block_remote_images: bool,
    pub show_gravatar: bool,
    pub force_dark_email_rendering: bool,
    pub minimize_to_tray_on_close: bool,
    pub run_on_startup: bool,
    pub grain_texture_strength: f32,
    pub auto_sync_seconds: u32,
    pub notifications_enabled: bool,
    pub openpgp_keys: Vec<KeyInfo>,
    disabled_notification_accounts: HashSet<String>,
    email_signatures: HashMap<String, String>,
    pub sidebar_account_order: Vec<String>,
    pub notification_sound: NotificationSound,
    pub mark_read_after_millis: u32,
    pub undo_send_seconds: u32,
    pub theme: ThemeMode,
    pub accent_color: AccentColor,
    pub background_hue: BackgroundHue,
    pub background_intensity: u8,
    pub custom_labels: Vec<CustomLabel>,
    next_custom_label_id: u64,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            block_tracking_pixels: true,
            block_remote_images: true,
            show_gravatar: false,
            force_dark_email_rendering: false,
            minimize_to_tray_on_close: true,
            run_on_startup: false,
            grain_texture_strength: 1.0,
            auto_sync_seconds: 300,
            notifications_enabled: true,
            openpgp_keys: Vec::new(),
            disabled_notification_accounts: HashSet::new(),
            email_signatures: HashMap::new(),
            sidebar_account_order: Vec::new(),
            notification_sound: NotificationSound::default(),
            mark_read_after_millis: 0,
            undo_send_seconds: 5,
            theme: ThemeMode::default(),
            accent_color: AccentColor::default(),
            background_hue: BackgroundHue::default(),
            background_intensity: DEFAULT_BACKGROUND_INTENSITY,
            custom_labels: Vec::new(),
            next_custom_label_id: 1,
        }
    }
}

impl AppSettings {
    pub fn add_custom_label(&mut self) {
        let id = self.next_custom_label_id.max(
            self.custom_labels
                .iter()
                .map(|label| label.id.saturating_add(1))
                .max()
                .unwrap_or(1),
        );
        self.next_custom_label_id = id.wrapping_add(1).max(1);
        let mut label = CustomLabel {
            id,
            name: "New label".to_string(),
            ..CustomLabel::default()
        };
        label.conditions.push(LabelCondition::default());
        self.custom_labels.push(label);
    }

    pub(crate) fn normalize_custom_label_revisions(&mut self, previous: &Self) {
        for label in &mut self.custom_labels {
            if let Some(old) = previous.custom_labels.iter().find(|old| old.id == label.id) {
                label.revision = if old.rule_matches(label) {
                    old.revision
                } else {
                    old.revision.wrapping_add(1).max(1)
                };
            } else {
                label.revision = label.revision.max(1);
            }
        }
        self.next_custom_label_id = self.next_custom_label_id.max(
            self.custom_labels
                .iter()
                .map(|label| label.id.saturating_add(1))
                .max()
                .unwrap_or(1),
        );
    }
    pub fn ordered_account_ids(&self, account_ids: &[String]) -> Vec<String> {
        let mut ordered: Vec<String> = self
            .sidebar_account_order
            .iter()
            .filter(|id| account_ids.contains(id))
            .cloned()
            .collect();
        for id in account_ids {
            if !ordered.contains(id) {
                ordered.push(id.clone());
            }
        }
        ordered
    }

    pub fn reorder_sidebar_accounts(&mut self, account_ids: &[String], from_id: &str, to_id: &str) {
        if from_id == to_id {
            return;
        }
        let mut order = self.ordered_account_ids(account_ids);
        let Some(from_index) = order.iter().position(|id| id == from_id) else {
            return;
        };
        let Some(target_index) = order.iter().position(|id| id == to_id) else {
            return;
        };
        let account_id = order.remove(from_index);
        order.insert(target_index, account_id);
        self.sidebar_account_order = order;
    }

    pub fn auto_sync_interval(&self) -> Option<Duration> {
        match self.auto_sync_seconds {
            0 => None,
            5 | 15 | 30 | 60 | 300 => Some(Duration::from_secs(u64::from(self.auto_sync_seconds))),
            _ => Some(Duration::from_secs(300)),
        }
    }

    pub fn notifications_for_account(&self, account_id: &str) -> bool {
        self.notifications_enabled && self.account_notifications_enabled(account_id)
    }

    pub fn gravatar_enabled(&self) -> bool {
        self.show_gravatar
    }

    pub fn account_notifications_enabled(&self, account_id: &str) -> bool {
        !self.disabled_notification_accounts.contains(account_id)
    }

    pub fn set_account_notifications_enabled(&mut self, account_id: &str, enabled: bool) {
        if enabled {
            self.disabled_notification_accounts.remove(account_id);
        } else {
            self.disabled_notification_accounts
                .insert(account_id.to_string());
        }
    }

    pub fn remove_account(&mut self, account_id: &str) {
        self.disabled_notification_accounts.remove(account_id);
        self.email_signatures.remove(account_id);
        self.sidebar_account_order.retain(|id| id != account_id);
    }

    pub fn email_signature(&self, account_id: &str) -> &str {
        self.email_signatures
            .get(account_id)
            .map(String::as_str)
            .unwrap_or_default()
    }

    pub fn set_email_signature(&mut self, account_id: &str, signature: String) {
        if signature.trim().is_empty() {
            self.email_signatures.remove(account_id);
        } else {
            self.email_signatures
                .insert(account_id.to_string(), signature);
        }
    }

    pub fn save_to_disk(&self) {
        if let Some(path) = settings_path()
            && let Err(error) = self.save_to_path(&path)
        {
            eprintln!("Could not save settings: {error}");
        }
    }

    pub fn load_from_disk() -> Self {
        settings_path().map_or_else(Self::default, |path| Self::load_from_path(&path))
    }

    fn load_from_path(path: &Path) -> Self {
        fs::read(path).map_or_else(|_| Self::default(), |bytes| Self::parse(&bytes))
    }

    fn parse(bytes: &[u8]) -> Self {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return Self::default();
        };
        Self::parse_value(value).unwrap_or_default()
    }

    fn parse_value(mut value: serde_json::Value) -> Result<Self, serde_json::Error> {
        if let Some(object) = value.as_object_mut() {
            if !matches!(
                object.get("theme").and_then(serde_json::Value::as_str),
                Some("light" | "dark" | "black")
            ) {
                object.insert("theme".to_string(), "dark".into());
            }
            if !matches!(
                object
                    .get("accent_color")
                    .and_then(serde_json::Value::as_str),
                Some("red" | "yellow" | "green" | "cyan" | "blue" | "purple" | "pink" | "gray")
            ) {
                object.insert("accent_color".to_string(), "purple".into());
            }
            if object
                .get("background_hue")
                .and_then(serde_json::Value::as_str)
                == Some("neutral")
            {
                object.insert("background_hue".to_string(), "purple".into());
            } else if object
                .get("background_hue")
                .and_then(serde_json::Value::as_str)
                == Some("orange")
            {
                object.insert("background_hue".to_string(), "red".into());
            } else if !matches!(
                object
                    .get("background_hue")
                    .and_then(serde_json::Value::as_str),
                Some("red" | "yellow" | "green" | "cyan" | "blue" | "purple" | "pink" | "gray")
            ) {
                object.insert("background_hue".to_string(), "purple".into());
            }
            if !matches!(
                object
                    .get("background_intensity")
                    .and_then(serde_json::Value::as_u64),
                Some(0..=100)
            ) {
                object.insert(
                    "background_intensity".to_string(),
                    DEFAULT_BACKGROUND_INTENSITY.into(),
                );
            }
            if !object.contains_key("auto_sync_seconds") {
                if let Some(minutes) = object
                    .remove("auto_sync_minutes")
                    .and_then(|value| value.as_u64())
                {
                    let seconds = match minutes {
                        0 => 0,
                        1 => 60,
                        5 | 15 | 30 => 300,
                        _ => 300,
                    };
                    object.insert("auto_sync_seconds".to_string(), seconds.into());
                }
            }
            if !object.contains_key("mark_read_after_millis") {
                if let Some(seconds) = object
                    .remove("mark_read_after_seconds")
                    .and_then(|value| value.as_u64())
                {
                    let millis = if seconds == 0 { 0 } else { 3000 };
                    object.insert("mark_read_after_millis".to_string(), millis.into());
                }
            }
            if let Some(value) = object.get("notification_sound").cloned() {
                let sound = match value {
                    serde_json::Value::Bool(true) => "notification-classic".to_string(),
                    serde_json::Value::Bool(false) => "muted".to_string(),
                    serde_json::Value::String(value)
                        if NOTIFICATION_SOUND_OPTIONS
                            .iter()
                            .any(|(sound, _)| sound.id() == value) =>
                    {
                        value
                    }
                    _ => "notification-classic".to_string(),
                };
                object.insert("notification_sound".to_string(), sound.into());
            }
        }

        let mut settings: Self = serde_json::from_value(value)?;
        if ![0, 5, 15, 30, 60, 300].contains(&settings.auto_sync_seconds) {
            settings.auto_sync_seconds = 300;
        }
        if ![0, 500, 1000, 2000, 3000].contains(&settings.mark_read_after_millis) {
            settings.mark_read_after_millis = 0;
        }
        if ![0, 5, 10, 15].contains(&settings.undo_send_seconds) {
            settings.undo_send_seconds = 5;
        }
        if !settings.grain_texture_strength.is_finite()
            || !(0.0..=2.0).contains(&settings.grain_texture_strength)
        {
            settings.grain_texture_strength = 1.0;
        }
        Ok(settings)
    }

    fn save_to_path(&self, path: &Path) -> io::Result<()> {
        if path.exists() {
            let existing = fs::read(path)?;
            let is_valid = serde_json::from_slice::<Self>(&existing).is_ok()
                || serde_json::from_slice::<serde_json::Value>(&existing)
                    .ok()
                    .is_some_and(|value| Self::parse_value(value).is_ok());
            if !is_valid {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "existing settings are invalid; refusing to overwrite them",
                ));
            }
        }

        let parent = path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "settings path has no parent")
        })?;
        fs::create_dir_all(parent)?;
        let contents = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let file_name = path.file_name().unwrap_or_default().to_string_lossy();
        let temporary = path.with_file_name(format!("{file_name}.tmp"));
        fs::write(&temporary, contents)?;
        #[cfg(windows)]
        if path.exists() {
            fs::remove_file(path)?;
        }
        fs::rename(temporary, path)
    }
}

fn settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|directory| directory.join("PhotonMail").join("settings.json"))
}

#[derive(PartialEq)]
pub struct PreferencesView {
    pub state: AppState,
}

impl Component for PreferencesView {
    fn render(&self) -> impl IntoElement {
        let state = self.state;
        let settings = state.settings.read().clone();
        let accounts = state.store.read().accounts.clone();
        let signature_target = state.signature_settings_target.read().clone();
        let show_notification_sound_menu = use_state(|| false);
        let show_account_notifications = use_state(|| true);
        let show_email_signatures = use_state(|| true);

        let mut rows = vec![
            section_title("Appearance"),
            setting_label("Theme", "Choose the overall interface style."),
            theme_picker(state, settings.theme),
            setting_label(
                "Accent color",
                "Choose the color used for highlights and actions.",
            ),
            accent_picker(state, settings.accent_color),
            setting_label(
                "Background hue",
                "Choose the hue of interface backgrounds independently of the accent color.",
            ),
            background_hue_picker(state, settings.background_hue),
            setting_label(
                "Background intensity",
                "Adjust the saturation of the selected background hue.",
            ),
            background_intensity_slider(state, settings.background_intensity),
            setting_label(
                "Grain UI texture strength",
                "Adjust the interface grain intensity multiplier from 0× to 2×.",
            ),
            grain_strength_slider(state, settings.grain_texture_strength),
            toggle_row(
                "Force dark mode for emails",
                "Darken light surfaces and lighten dark text while preserving hues; images are unchanged.",
                settings.force_dark_email_rendering,
                EventHandler::new({
                    let mut state = state;
                    move |_| {
                        state.update_settings(|settings| {
                            settings.force_dark_email_rendering =
                                !settings.force_dark_email_rendering;
                        });
                    }
                }),
            ),
            section_title("Privacy"),
            toggle_row(
                "Block tracking pixels",
                "Keep likely tracking images blocked, even when other remote images are allowed.",
                settings.block_tracking_pixels,
                EventHandler::new({
                    let mut state = state;
                    move |_| {
                        state.update_settings(|settings| {
                            settings.block_tracking_pixels = !settings.block_tracking_pixels;
                        });
                    }
                }),
            ),
            toggle_row(
                "Block remote images",
                "Prevent email images from contacting external servers; individual messages can still load them on request.",
                settings.block_remote_images,
                EventHandler::new({
                    let mut state = state;
                    move |_| {
                        state.update_settings(|settings| {
                            settings.block_remote_images = !settings.block_remote_images;
                        });
                    }
                }),
            ),
            toggle_row(
                "Show Gravatar profile pictures",
                "Fetch sender avatars from Gravatar without allowing images embedded in messages.",
                settings.show_gravatar,
                EventHandler::new({
                    let mut state = state;
                    move |_| {
                        state.update_settings(|settings| {
                            settings.show_gravatar = !settings.show_gravatar
                        });
                    }
                }),
            ),
            section_title("Encryption"),
            setting_label(
                "OpenPGP private keys",
                "Import an ASCII-armored or binary private key. Key material is kept in the OS keyring.",
            ),
            rect().width(Size::fill()).child(OpenPgpKeySettings {
                state,
                keys: settings.openpgp_keys.clone(),
                palette_index: current_palette_index(),
            }),
            section_title("Notifications"),
            toggle_row(
                "Send desktop notifications",
                "Show an alert when unread messages arrive while the window is unfocused.",
                settings.notifications_enabled,
                EventHandler::new({
                    let mut state = state;
                    move |_| {
                        state.update_settings(|settings| {
                            settings.notifications_enabled = !settings.notifications_enabled;
                        });
                    }
                }),
            ),
        ];

        let account_notifications_expanded = *show_account_notifications.read();
        let mut toggle_account_notifications = show_account_notifications;
        let mut account_notification_rows = rect()
            .width(Size::fill())
            .vertical()
            .spacing(14.)
            .child(collapsible_setting_label(
                "Per-account notifications",
                "Disable alerts for selected accounts.",
                account_notifications_expanded,
                EventHandler::new(move |_| {
                    toggle_account_notifications.set(!toggle_account_notifications());
                }),
            ));
        if account_notifications_expanded {
            for account in &accounts {
                let account_id = account.id.clone();
                let enabled = settings.account_notifications_enabled(&account_id);
                let title = account.name.clone();
                let account_id_for_update = account_id.clone();
                account_notification_rows = account_notification_rows.child(toggle_row(
                    &title,
                    &account.addr,
                    enabled,
                    EventHandler::new({
                        let mut state = state;
                        move |_| {
                            state.update_settings(|settings| {
                                settings.set_account_notifications_enabled(
                                    &account_id_for_update,
                                    !enabled,
                                );
                            });
                        }
                    }),
                ));
            }
        }
        rows.push(account_notification_rows);

        let email_signatures_expanded = signature_target.is_some() || *show_email_signatures.read();
        let mut toggle_email_signatures = show_email_signatures;
        let mut signature_target_state = state.signature_settings_target.clone();
        let mut email_signature_rows =
            rect()
                .width(Size::fill())
                .vertical()
                .spacing(14.)
                .child(collapsible_section_title(
                    "Email signatures",
                    email_signatures_expanded,
                    EventHandler::new(move |_| {
                        toggle_email_signatures.set(!email_signatures_expanded);
                        signature_target_state.set(None);
                    }),
                ));
        if email_signatures_expanded {
            email_signature_rows = email_signature_rows.child(setting_label(
                "Per-account signatures",
                "Included in new messages; replies and existing drafts are unchanged.",
            ));
            let mut signature_accounts = accounts.clone();
            if let Some(target) = signature_target.as_ref() {
                signature_accounts.sort_by_key(|account| account.id != *target);
            }
            for account in &signature_accounts {
                email_signature_rows = email_signature_rows.child(
                    rect().key(account.id.clone()).child(SignatureSetting {
                        state,
                        account_id: account.id.clone(),
                        account_name: account.name.clone(),
                        address: account.addr.clone(),
                        value: settings.email_signature(&account.id).to_string(),
                    }),
                );
            }
        }
        rows.extend([
            notification_sound_row(
                state,
                settings.notification_sound,
                show_notification_sound_menu,
            ),
            section_title("Reading and sending"),
            setting_label(
                "Mark as read after opening",
                "Wait before marking a message as read; leaving it cancels the timer.",
            ),
            option_picker(
                state,
                settings.mark_read_after_millis,
                MARK_READ_OPTIONS,
                set_mark_read_after,
            ),
            setting_label(
                "Undo send timer",
                "Messages are held locally until this timer expires.",
            ),
            option_picker(
                state,
                settings.undo_send_seconds,
                &[(0, "Off"), (5, "5 sec"), (10, "10 sec"), (15, "15 sec")],
                set_undo_send,
            ),
        ]);
        rows.extend([
            section_title("General"),
            setting_label(
                "Automatically sync",
                "Choose how often Photon Mail checks every account. iCloud scheduled syncs won't run more often than every five minutes.",
            ),
            option_picker(
                state,
                settings.auto_sync_seconds,
                AUTO_SYNC_OPTIONS,
                set_auto_sync,
            ),
            toggle_row(
                "Hide to system tray on close",
                "Keep Photon Mail running in the system tray when the window is closed.",
                settings.minimize_to_tray_on_close,
                EventHandler::new({
                    let mut state = state;
                    move |_| {
                        state.update_settings(|settings| {
                            settings.minimize_to_tray_on_close =
                                !settings.minimize_to_tray_on_close;
                        });
                    }
                }),
            ),
            toggle_row(
                "Run on startup",
                "Start Photon Mail automatically when you sign in.",
                settings.run_on_startup,
                EventHandler::new({
                    let mut state = state;
                    move |_| {
                        state.update_settings(|settings| {
                            settings.run_on_startup = !settings.run_on_startup;
                        });
                    }
                }),
            ),
        ]);
        if signature_target.is_some() {
            rows.insert(0, email_signature_rows);
        } else {
            rows.push(email_signature_rows);
        }

        rect()
            .width(Size::fill())
            .height(Size::fill())
            .spacing(16.)
            .child(
                rect()
                    .spacing(4.)
                    .child(
                        label()
                            .text("Settings")
                            .font_size(24.)
                            .font_weight(FontWeight::BOLD)
                            .color(DARK.text),
                    )
                    .child(
                        label()
                            .text("Preferences are saved automatically.")
                            .color(DARK.muted),
                    ),
            )
            .child(divider())
            .child(
                rect()
                    .margin((0., -36., 0., 0.))
                    .width(Size::fill())
                    .height(Size::fill())
                    .child(
                        ScrollView::new().height(Size::fill()).child(
                            rect()
                                .width(Size::fill())
                                .padding((0., 36., 0., 0.))
                                .vertical()
                                .spacing(14.)
                                .children(
                                    rows.into_iter()
                                        .enumerate()
                                        .map(|(index, row)| row.key(index)),
                                ),
                        ),
                    ),
            )
    }
}

#[derive(PartialEq)]
struct OpenPgpKeySettings {
    state: AppState,
    keys: Vec<KeyInfo>,
    palette_index: usize,
}

impl Component for OpenPgpKeySettings {
    fn render(&self) -> impl IntoElement {
        let passphrase = use_state(String::new);
        let busy = use_state(|| false);
        let status = use_state(String::new);
        let mut key_rows = rect().width(Size::fill()).spacing(6.);

        for key in &self.keys {
            let key_id = key.id.clone();
            key_rows = key_rows.child(
                rect()
                    .key(key.id.clone())
                    .width(Size::fill())
                    .horizontal()
                    .cross_align(Alignment::Center)
                    .spacing(8.)
                    .child(label().text(key.name.clone()).color(DARK.text))
                    .child(
                        rect()
                            .padding((5., 8., 5., 8.))
                            .corner_radius(6.)
                            .background(DARK.panel)
                            .border(Border::new().fill(DARK.divider).width(1.))
                            .cursor(CursorIcon::Pointer)
                            .on_press(EventHandler::new({
                                let state = self.state;
                                let busy = busy.clone();
                                let status = status.clone();
                                move |_| {
                                    remove_openpgp_key(
                                        state,
                                        key_id.clone(),
                                        busy.clone(),
                                        status.clone(),
                                    );
                                }
                            }))
                            .child(label().text("Remove").color(DARK.text)),
                    ),
            );
        }

        if self.keys.is_empty() {
            key_rows = key_rows.child(label().text("No private keys imported.").color(DARK.muted));
        }

        let import = rect()
            .width(Size::px(100.))
            .padding((6., 10., 6., 10.))
            .corner_radius(6.)
            .background(DARK.panel)
            .border(Border::new().fill(DARK.divider).width(1.))
            .cursor(CursorIcon::Pointer)
            .on_press(EventHandler::new({
                let state = self.state;
                let passphrase = passphrase.clone();
                let busy = busy.clone();
                let status = status.clone();
                move |_| {
                    import_openpgp_key(state, passphrase.clone(), busy.clone(), status.clone());
                }
            }))
            .child(
                label()
                    .text(if *busy.read() {
                        "Working…"
                    } else {
                        "Import key"
                    })
                    .max_lines(1)
                    .color(DARK.text),
            );

        let status_text = status.read().clone();
        rect()
            .width(Size::fill())
            .spacing(8.)
            .child(
                Input::new(passphrase)
                    .placeholder("Key passphrase (optional)")
                    .mode(InputMode::new_password())
                    .compact()
                    .width(Size::fill())
                    .theme_colors(
                        InputColorsThemePartial::new()
                            .color(DARK.text)
                            .placeholder_color(DARK.muted)
                            .background(Color::from(DARK.panel))
                            .focus_background(Color::from(DARK.panel))
                            .border_fill(Color::from(DARK.divider))
                            .focus_border_fill(Color::from(DARK.accent)),
                    ),
            )
            .child(import)
            .child(key_rows)
            .child(if status_text.is_empty() {
                label().text("").color(DARK.muted)
            } else {
                label().text(status_text).color(DARK.muted)
            })
    }
}

fn import_openpgp_key(
    mut state: AppState,
    mut passphrase: State<String>,
    mut busy: State<bool>,
    mut status: State<String>,
) {
    if *busy.read() {
        return;
    }
    let Some(path) = rfd::FileDialog::new()
        .set_title("Import OpenPGP private key")
        .add_filter("OpenPGP private key", &["asc", "pgp", "gpg", "key"])
        .pick_file()
    else {
        return;
    };
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            status.set(format!("Couldn't read the key file: {error}"));
            return;
        }
    };
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let passphrase_value = passphrase.read().clone();
    passphrase.set(String::new());
    busy.set(true);
    status.set("Importing key into the OS keyring…".to_string());
    let (tx, rx) = async_channel::bounded(1);
    if let Err(error) = std::thread::Builder::new()
        .name("photon-openpgp-import".into())
        .spawn(move || {
            let result = crate::pgp::import_key(&bytes, &passphrase_value, name);
            let _ = tx.send_blocking(result);
        })
    {
        busy.set(false);
        status.set(format!("Couldn't start key import: {error}"));
        return;
    }
    spawn_in_window(async move {
        let result = rx
            .recv()
            .await
            .unwrap_or_else(|error| Err(format!("Key import failed: {error}")));
        busy.set(false);
        match result {
            Ok(key) => {
                let name = key.name.clone();
                state.update_settings(|settings| {
                    if let Some(existing) =
                        settings.openpgp_keys.iter_mut().find(|k| k.id == key.id)
                    {
                        existing.name = key.name;
                    } else {
                        settings.openpgp_keys.push(key);
                    }
                });
                state.refresh_openpgp_bodies();
                status.set(format!("Imported {name} and saved it in the OS keyring."));
            }
            Err(error) => status.set(error),
        }
    });
}

fn remove_openpgp_key(
    mut state: AppState,
    id: String,
    mut busy: State<bool>,
    mut status: State<String>,
) {
    if *busy.read() {
        return;
    }
    busy.set(true);
    status.set("Removing key from the OS keyring…".to_string());
    let (tx, rx) = async_channel::bounded(1);
    let removal_id = id.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("photon-openpgp-remove".into())
        .spawn(move || {
            let _ = tx.send_blocking(crate::pgp::remove_key(&removal_id));
        })
    {
        busy.set(false);
        status.set(format!("Couldn't start key removal: {error}"));
        return;
    }
    spawn_in_window(async move {
        let result = rx
            .recv()
            .await
            .unwrap_or_else(|error| Err(format!("Key removal failed: {error}")));
        busy.set(false);
        match result {
            Ok(()) => {
                state.update_settings(|settings| {
                    settings.openpgp_keys.retain(|key| key.id != id);
                });
                state.refresh_openpgp_bodies();
                status.set("Removed the OpenPGP key.".to_string());
            }
            Err(error) => status.set(error),
        }
    });
}

#[derive(PartialEq)]
struct SignatureSetting {
    state: AppState,
    account_id: String,
    account_name: String,
    address: String,
    value: String,
}

impl Component for SignatureSetting {
    fn render(&self) -> impl IntoElement {
        let expanded = use_state(|| false);
        let is_expanded = *expanded.read();
        let mut toggle_expanded = expanded;
        let header = rect()
            .width(Size::fill())
            .horizontal()
            .cross_align(Alignment::Center)
            .spacing(8.)
            .padding((4., 4., 4., 4.))
            .corner_radius(6.)
            .cursor(CursorIcon::Pointer)
            .on_press(EventHandler::new(move |_| {
                toggle_expanded.set(!toggle_expanded());
            }))
            .child(
                label()
                    .text(if is_expanded { "▾" } else { "▸" })
                    .color(DARK.muted)
                    .font_size(13.),
            )
            .child(
                rect()
                    .width(Size::fill())
                    .vertical()
                    .spacing(3.)
                    .child(
                        label()
                            .text(self.account_name.clone())
                            .color(DARK.text)
                            .font_size(14.),
                    )
                    .child(
                        label()
                            .text(self.address.clone())
                            .color(DARK.muted)
                            .font_size(12.),
                    ),
            );
        let mut setting = rect()
            .width(Size::fill())
            .vertical()
            .spacing(4.)
            .child(header);
        if is_expanded {
            setting = setting.child(crate::compose::EmailSignatureEditor {
                state: self.state,
                account_id: self.account_id.clone(),
                value: self.value.clone(),
            });
        }
        setting
    }
}

fn set_auto_sync(settings: &mut AppSettings, value: u32) {
    settings.auto_sync_seconds = value;
}

fn set_mark_read_after(settings: &mut AppSettings, value: u32) {
    settings.mark_read_after_millis = value;
}

fn set_undo_send(settings: &mut AppSettings, value: u32) {
    settings.undo_send_seconds = value;
}

fn theme_picker(state: AppState, current: ThemeMode) -> Rect {
    rect()
        .width(Size::fill())
        .horizontal()
        .content(Content::Flex)
        .spacing(8.)
        .children(ThemeMode::ALL.into_iter().map(|(theme, title)| {
            let selected = theme == current;
            let mut state = state;
            rect()
                .width(Size::flex(1.))
                .height(Size::px(36.))
                .corner_radius(6.)
                .background(if selected { DARK.selected } else { DARK.panel })
                .border(
                    Border::new()
                        .fill(if selected { DARK.accent } else { DARK.divider })
                        .width(1.),
                )
                .center()
                .cursor(CursorIcon::Pointer)
                .on_press(EventHandler::new(move |_| {
                    state.update_settings(|settings| settings.theme = theme);
                }))
                .child(
                    label()
                        .text(title)
                        .color(DARK.text)
                        .font_size(13.)
                        .font_weight(if selected {
                            FontWeight::BOLD
                        } else {
                            FontWeight::NORMAL
                        }),
                )
        }))
}

fn accent_picker(state: AppState, current: AccentColor) -> Rect {
    rect()
        .width(Size::fill())
        .horizontal()
        .content(Content::wrap_spacing(6.))
        .spacing(6.)
        .children(AccentColor::ALL.into_iter().map(|(accent, title, color)| {
            let selected = accent == current;
            let mut state = state;
            rect()
                .height(Size::px(34.))
                .padding((0., 4., 0., 4.))
                .spacing(6.)
                .corner_radius(6.)
                .background(if selected { DARK.selected } else { DARK.panel })
                .border(
                    Border::new()
                        .fill(if selected { DARK.accent } else { DARK.divider })
                        .width(1.),
                )
                .horizontal()
                .cross_align(Alignment::Center)
                .center()
                .cursor(CursorIcon::Pointer)
                .on_press(EventHandler::new(move |_| {
                    state.update_settings(|settings| settings.accent_color = accent);
                }))
                .child(
                    rect()
                        .width(Size::px(12.))
                        .height(Size::px(12.))
                        .corner_radius(6.)
                        .background(color),
                )
                .child(
                    label()
                        .text(title)
                        .color(DARK.text)
                        .font_size(11.)
                        .max_lines(1),
                )
        }))
}

fn background_hue_picker(state: AppState, current: BackgroundHue) -> Rect {
    rect()
        .width(Size::fill())
        .horizontal()
        .content(Content::wrap_spacing(6.))
        .spacing(6.)
        .children(BackgroundHue::ALL.into_iter().map(|(hue, title, color)| {
            let selected = hue == current;
            let mut state = state;
            rect()
                .height(Size::px(34.))
                .padding((0., 4., 0., 4.))
                .spacing(6.)
                .corner_radius(6.)
                .background(if selected { DARK.selected } else { DARK.panel })
                .border(
                    Border::new()
                        .fill(if selected { DARK.accent } else { DARK.divider })
                        .width(1.),
                )
                .horizontal()
                .cross_align(Alignment::Center)
                .center()
                .cursor(CursorIcon::Pointer)
                .on_press(EventHandler::new(move |_| {
                    state.update_settings(|settings| settings.background_hue = hue);
                }))
                .child(
                    rect()
                        .width(Size::px(12.))
                        .height(Size::px(12.))
                        .corner_radius(6.)
                        .background(color),
                )
                .child(
                    label()
                        .text(title)
                        .color(DARK.text)
                        .font_size(11.)
                        .max_lines(1),
                )
        }))
}

fn background_intensity_slider(state: AppState, intensity: u8) -> Rect {
    let mut state = state;
    let intensity = intensity.min(100);

    rect()
        .width(Size::fill())
        .vertical()
        .spacing(4.)
        .child(
            rect()
                .width(Size::fill())
                .horizontal()
                .main_align(Alignment::End)
                .child(
                    label()
                        .text(format!("{intensity}%"))
                        .color(DARK.text)
                        .font_size(12.),
                ),
        )
        .child(
            Slider::new(EventHandler::new(move |value: f64| {
                let intensity = value.clamp(0.0, 100.0).round() as u8;
                let (theme, accent_color, background_hue) = {
                    let settings = state.settings.read();
                    (
                        settings.theme,
                        settings.accent_color,
                        settings.background_hue,
                    )
                };
                set_current(theme, accent_color, background_hue, intensity);
                state.update_settings(|settings| {
                    settings.background_intensity = intensity;
                });
            }))
            .value(f64::from(intensity))
            .step(1.)
            .scroll_enabled(false)
            .theme(
                SliderThemePartial::new()
                    .background(Color::from(DARK.divider))
                    .thumb_background(Color::from(DARK.accent))
                    .thumb_inner_background(Color::from(DARK.accent))
                    .border_fill(Color::TRANSPARENT),
            )
            .size(Size::fill()),
        )
}

fn grain_strength_slider(state: AppState, strength: f32) -> Rect {
    let mut state = state;
    let strength = strength.clamp(0.0, 2.0);
    let percentage = f64::from(strength * 50.0);

    rect()
        .width(Size::fill())
        .vertical()
        .spacing(4.)
        .child(
            rect()
                .width(Size::fill())
                .horizontal()
                .main_align(Alignment::End)
                .child(
                    label()
                        .text(format!("{strength:.2}×"))
                        .color(DARK.text)
                        .font_size(12.),
                ),
        )
        .child(
            Slider::new(EventHandler::new(move |value: f64| {
                state.update_settings(|settings| {
                    settings.grain_texture_strength =
                        ((value.clamp(0.0, 100.0) / 50.0) * 100.0).round() as f32 / 100.0;
                });
            }))
            .value(percentage)
            .step(0.5)
            .scroll_enabled(false)
            .theme(
                SliderThemePartial::new()
                    .background(Color::from(DARK.divider))
                    .thumb_background(Color::from(DARK.accent))
                    .thumb_inner_background(Color::from(DARK.accent))
                    .border_fill(Color::TRANSPARENT),
            )
            .size(Size::fill()),
        )
}

fn section_title(title: &'static str) -> Rect {
    rect().padding((8., 0., 0., 0.)).child(
        label()
            .text(title)
            .font_size(17.)
            .font_weight(FontWeight::BOLD)
            .color(DARK.text),
    )
}

fn collapsible_section_title(
    title: &'static str,
    expanded: bool,
    on_press: EventHandler<Event<PressEventData>>,
) -> Rect {
    rect()
        .width(Size::fill())
        .padding((8., 0., 0., 0.))
        .horizontal()
        .cross_align(Alignment::Center)
        .spacing(8.)
        .cursor(CursorIcon::Pointer)
        .on_press(on_press)
        .child(
            label()
                .text(if expanded { "▾" } else { "▸" })
                .font_size(13.)
                .color(DARK.muted),
        )
        .child(
            label()
                .text(title)
                .font_size(17.)
                .font_weight(FontWeight::BOLD)
                .color(DARK.text),
        )
}

fn collapsible_setting_label(
    title: &'static str,
    description: &'static str,
    expanded: bool,
    on_press: EventHandler<Event<PressEventData>>,
) -> Rect {
    rect()
        .width(Size::fill())
        .horizontal()
        .cross_align(Alignment::Center)
        .spacing(8.)
        .cursor(CursorIcon::Pointer)
        .on_press(on_press)
        .child(
            label()
                .text(if expanded { "▾" } else { "▸" })
                .font_size(13.)
                .color(DARK.muted),
        )
        .child(
            rect()
                .vertical()
                .spacing(3.)
                .child(label().text(title).color(DARK.text).font_size(14.))
                .child(label().text(description).color(DARK.muted).font_size(12.)),
        )
}

fn setting_label(title: &'static str, description: &'static str) -> Rect {
    rect()
        .spacing(3.)
        .child(label().text(title).color(DARK.text).font_size(14.))
        .child(label().text(description).color(DARK.muted).font_size(12.))
}

fn notification_sound_row(
    state: AppState,
    current: NotificationSound,
    show_menu: State<bool>,
) -> Rect {
    let current_label = NOTIFICATION_SOUND_OPTIONS
        .iter()
        .find(|(sound, _)| *sound == current)
        .map(|(_, label)| *label)
        .unwrap_or("Classic");
    let mut toggle_show_menu = show_menu.clone();
    let toggle_menu = EventHandler::new(move |_| toggle_show_menu.set(!toggle_show_menu()));
    let mut selector = rect()
        .width(Size::px(160.))
        .height(Size::px(36.))
        .padding((0., 8., 0., 10.))
        .corner_radius(6.)
        .background(Fill::from(DARK.panel))
        .border(Border::new().fill(DARK.divider).width(1.))
        .horizontal()
        .spacing(8.)
        .content(Content::Flex)
        .cross_align(Alignment::Center)
        .cursor(CursorIcon::Pointer)
        .on_press(toggle_menu)
        .child(
            rect()
                .width(Size::flex(1.))
                .horizontal()
                .main_align(Alignment::End)
                .child(
                    label()
                        .text(current_label)
                        .color(DARK.text)
                        .font_size(13.)
                        .max_lines(1),
                ),
        )
        .child(label().text("▾").color(DARK.muted).font_size(13.));

    if *show_menu.read() {
        let mut menu = rect().vertical().padding((6., 0., 0., 0.));
        for &(sound, title) in NOTIFICATION_SOUND_OPTIONS {
            let selected = sound == current;
            menu = menu.child(NotificationSoundOption {
                state,
                sound,
                title,
                selected,
                show_menu: show_menu.clone(),
            });
        }
        let list_height = NOTIFICATION_SOUND_OPTIONS
            .iter()
            .map(|(sound, _)| notification_sound_option_height(*sound))
            .sum::<f32>()
            .min(204.);
        selector = selector.child(
            rect()
                .layer(Layer::Overlay)
                .position(Position::new_absolute().top(36.).left(0.))
                .width(Size::percent(100.))
                .corner_radius(8.)
                .background(Fill::from(DARK.panel))
                .border(Border::new().fill(DARK.divider).width(1.))
                .child(
                    ScrollView::new()
                        .width(Size::percent(100.))
                        .height(Size::px(list_height))
                        .child(menu.width(Size::percent(100.))),
                ),
        );
    }

    rect()
        .width(Size::fill())
        .horizontal()
        .content(Content::Flex)
        .cross_align(Alignment::Center)
        .spacing(12.)
        .child(
            rect()
                .width(Size::flex(1.))
                .spacing(3.)
                .child(
                    label()
                        .text("Notification sound")
                        .color(DARK.text)
                        .font_size(14.),
                )
                .child(
                    label()
                        .text("Choose a sound for desktop notifications, or mute them.")
                        .color(DARK.muted)
                        .font_size(12.),
                ),
        )
        .child(selector)
}

#[derive(PartialEq)]
struct NotificationSoundOption {
    state: AppState,
    sound: NotificationSound,
    title: &'static str,
    selected: bool,
    show_menu: State<bool>,
}

impl Component for NotificationSoundOption {
    fn render(&self) -> impl IntoElement {
        let mut hovering = use_state(|| false);
        let mut select_state = self.state;
        let mut show_menu = self.show_menu.clone();
        let sound = self.sound;
        let selected = self.selected;
        let background = if selected {
            crate::grain::selected()
        } else if hovering() {
            crate::grain::hover()
        } else {
            Fill::from(DARK.panel)
        };

        let mut option = rect()
            .width(Size::percent(100.))
            .height(Size::px(notification_sound_option_height(self.sound)))
            .padding((0., 12., 0., 0.))
            .background(background)
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .on_pointer_enter(move |_| hovering.set(true))
            .on_pointer_leave(move |_| hovering.set(false))
            .cursor(CursorIcon::Pointer)
            .on_press(EventHandler::new(move |_| {
                select_state.update_settings(|settings| settings.notification_sound = sound);
                show_menu.set(false);
            }));

        if self.sound != NotificationSound::Muted {
            option = option.child(
                rect()
                    .width(Size::px(26.))
                    .height(Size::px(26.))
                    .margin((0., 6., 0., 0.))
                    .corner_radius(5.)
                    .center()
                    .cursor(CursorIcon::Pointer)
                    .on_press(move |event: Event<PressEventData>| {
                        event.stop_propagation();
                        crate::state::preview_notification_sound(sound);
                    })
                    .child(icon(
                        PLAY,
                        14.,
                        if selected { DARK.accent } else { DARK.muted },
                    )),
            );
        }

        option.child(
            rect()
                .width(Size::flex(1.))
                .horizontal()
                .main_align(Alignment::End)
                .child(
                    label()
                        .text(
                            if self.sound == NotificationSound::WhyThePhotonWouldYouUseThisSound {
                                "Why the photon\nwould you use\nthis sound"
                            } else {
                                self.title
                            },
                        )
                        .color(if selected { DARK.accent } else { DARK.text })
                        .font_size(13.),
                ),
        )
    }
}

fn toggle_row(
    title: &str,
    description: &str,
    enabled: bool,
    on_press: EventHandler<Event<PressEventData>>,
) -> Rect {
    rect()
        .width(Size::fill())
        .horizontal()
        .content(Content::Flex)
        .cross_align(Alignment::Center)
        .spacing(12.)
        .child(
            rect()
                .width(Size::flex(1.))
                .spacing(3.)
                .child(
                    label()
                        .text(title.to_string())
                        .color(DARK.text)
                        .font_size(14.),
                )
                .child(
                    label()
                        .text(description.to_string())
                        .color(DARK.muted)
                        .font_size(12.),
                ),
        )
        .child(toggle_control(enabled, on_press))
}

fn toggle_control(enabled: bool, on_press: EventHandler<Event<PressEventData>>) -> Rect {
    let thumb = || {
        rect()
            .width(Size::px(18.))
            .height(Size::px(18.))
            .corner_radius(9.)
            .background(DARK.text)
    };
    let spacer = || rect().width(Size::px(22.)).height(Size::px(1.));
    let control = rect()
        .width(Size::px(46.))
        .height(Size::px(26.))
        .horizontal()
        .cross_align(Alignment::Center)
        .padding(3.)
        .corner_radius(13.)
        .background(if enabled {
            Fill::from(DARK.accent)
        } else {
            crate::grain::hover()
        })
        .border(
            Border::new()
                .width(1.)
                .fill(if enabled { DARK.accent } else { DARK.divider }),
        )
        .cursor(CursorIcon::Pointer)
        .on_press(on_press);
    if enabled {
        control.child(spacer()).child(thumb())
    } else {
        control.child(thumb()).child(spacer())
    }
}

fn option_picker(
    state: AppState,
    current: u32,
    choices: &[(u32, &'static str)],
    set: fn(&mut AppSettings, u32),
) -> Rect {
    rect()
        .horizontal()
        .spacing(8.)
        .children(choices.iter().map(|(value, title)| {
            let value = *value;
            let selected = current == value;
            let mut state = state;
            option_button(
                title,
                selected,
                EventHandler::new(move |_| {
                    state.update_settings(|settings| set(settings, value));
                }),
            )
        }))
}

fn option_button(
    title: &str,
    selected: bool,
    on_press: EventHandler<Event<PressEventData>>,
) -> Rect {
    rect()
        .padding((6., 12., 6., 12.))
        .corner_radius(7.)
        .background(if selected {
            Fill::from(DARK.accent)
        } else {
            crate::grain::hover()
        })
        .border(
            Border::new()
                .width(1.)
                .fill(if selected { DARK.accent } else { DARK.divider }),
        )
        .cursor(CursorIcon::Pointer)
        .on_press(on_press)
        .child(
            label()
                .text(title.to_string())
                .color(DARK.text)
                .font_size(12.),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_label_ids_are_unique_and_only_rule_changes_advance_revisions() {
        let mut settings = AppSettings::default();
        settings.custom_labels.push(CustomLabel {
            id: 1,
            name: "Existing".to_string(),
            ..CustomLabel::default()
        });
        settings.add_custom_label();
        assert_eq!(settings.custom_labels[1].id, 2);

        let previous = settings.clone();
        settings.custom_labels[0].name = "Renamed".to_string();
        settings.normalize_custom_label_revisions(&previous);
        assert_eq!(
            settings.custom_labels[0].revision,
            previous.custom_labels[0].revision
        );

        let previous = settings.clone();
        settings.custom_labels[0].match_any = true;
        settings.normalize_custom_label_revisions(&previous);
        assert_eq!(
            settings.custom_labels[0].revision,
            previous.custom_labels[0].revision + 1
        );
    }

    #[test]
    fn new_preferences_use_multiplier_defaults_and_validate_grain_strength() {
        let legacy = AppSettings::parse(b"{}");
        assert!(legacy.minimize_to_tray_on_close);
        assert!(!legacy.run_on_startup);
        assert_eq!(legacy.grain_texture_strength, 1.0);
        assert_eq!(legacy.theme, ThemeMode::Dark);
        assert_eq!(legacy.accent_color, AccentColor::Purple);
        assert_eq!(legacy.background_hue, BackgroundHue::Purple);
        assert_eq!(legacy.background_intensity, 15);
        assert_eq!(DEFAULT_BACKGROUND_INTENSITY, 15);

        assert_eq!(
            AppSettings::parse(br#"{"grain_texture_strength":99}"#).grain_texture_strength,
            1.0
        );
        assert_eq!(
            AppSettings::parse(br#"{"grain_texture_strength":1}"#).grain_texture_strength,
            1.0
        );
        assert_eq!(
            AppSettings::parse(br#"{"grain_texture_strength":2}"#).grain_texture_strength,
            2.0
        );
        assert_eq!(
            AppSettings::parse(br#"{"grain_texture_strength":3}"#).grain_texture_strength,
            1.0
        );
        assert_eq!(
            AppSettings::parse(br#"{"grain_texture_strength":1.25}"#).grain_texture_strength,
            1.25
        );
    }

    #[test]
    fn appearance_settings_parse_and_recover_invalid_values() {
        let selected = AppSettings::parse(
            br#"{"theme":"light","accent_color":"cyan","background_hue":"blue","background_intensity":42,"force_dark_email_rendering":true}"#,
        );
        assert_eq!(selected.theme, ThemeMode::Light);
        assert_eq!(selected.accent_color, AccentColor::Cyan);
        assert_eq!(selected.background_hue, BackgroundHue::Blue);
        assert_eq!(selected.background_intensity, 42);
        assert!(selected.force_dark_email_rendering);
        assert!(!AppSettings::parse(br#"{}"#).force_dark_email_rendering);

        let invalid = AppSettings::parse(
            br#"{"theme":"unknown","accent_color":false,"background_hue":"invalid","background_intensity":101}"#,
        );
        assert_eq!(invalid.theme, ThemeMode::Dark);
        assert_eq!(invalid.accent_color, AccentColor::Purple);
        assert_eq!(invalid.background_hue, BackgroundHue::Purple);
        assert_eq!(invalid.background_intensity, DEFAULT_BACKGROUND_INTENSITY);

        let migrated = AppSettings::parse(br#"{"background_hue":"neutral"}"#);
        assert_eq!(migrated.background_hue, BackgroundHue::Purple);

        let migrated_orange = AppSettings::parse(br#"{"background_hue":"orange"}"#);
        assert_eq!(migrated_orange.background_hue, BackgroundHue::Red);
    }

    #[test]
    fn account_notification_overrides_respect_global_switch() {
        let mut settings = AppSettings::default();
        settings.set_account_notifications_enabled("personal", false);
        assert!(!settings.notifications_for_account("personal"));
        assert!(settings.notifications_for_account("work"));

        settings.notifications_enabled = false;
        settings.set_account_notifications_enabled("personal", true);
        assert!(!settings.notifications_for_account("personal"));
    }

    #[test]
    fn sidebar_account_order_handles_additions_removals_and_reordering() {
        let account_ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let mut settings = AppSettings {
            sidebar_account_order: vec!["b".to_string(), "removed".to_string()],
            ..AppSettings::default()
        };

        assert_eq!(
            settings.ordered_account_ids(&account_ids),
            vec!["b", "a", "c"]
        );

        settings.reorder_sidebar_accounts(&account_ids, "a", "c");
        assert_eq!(settings.sidebar_account_order, vec!["b", "c", "a"]);

        settings.reorder_sidebar_accounts(&account_ids, "c", "b");
        assert_eq!(settings.sidebar_account_order, vec!["c", "b", "a"]);
    }

    #[test]
    fn gravatar_can_load_while_message_images_are_blocked() {
        let mut settings = AppSettings::default();
        settings.block_remote_images = true;
        settings.show_gravatar = true;
        assert!(settings.gravatar_enabled());
    }

    #[test]
    fn sync_and_read_delay_options_use_the_supported_intervals() {
        assert_eq!(
            AUTO_SYNC_OPTIONS,
            &[
                (0, "Off"),
                (5, "5 sec"),
                (15, "15 sec"),
                (30, "30 sec"),
                (60, "1 min"),
                (300, "5 min"),
            ]
        );
        assert_eq!(
            MARK_READ_OPTIONS,
            &[
                (0, "Instant"),
                (500, "0.5 sec"),
                (1000, "1 sec"),
                (2000, "2 sec"),
                (3000, "3 sec"),
            ]
        );
        assert_eq!(
            AppSettings::default().auto_sync_interval(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            AppSettings {
                auto_sync_seconds: 15,
                ..AppSettings::default()
            }
            .auto_sync_interval(),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            AppSettings {
                auto_sync_seconds: 0,
                ..AppSettings::default()
            }
            .auto_sync_interval(),
            None
        );
    }

    #[test]
    fn legacy_timing_preferences_are_migrated() {
        let settings =
            AppSettings::parse(br#"{"auto_sync_minutes":1,"mark_read_after_seconds":5}"#);
        assert_eq!(settings.auto_sync_seconds, 60);
        assert_eq!(settings.mark_read_after_millis, 3000);
    }

    #[test]
    fn email_signatures_are_account_scoped_persistent_and_removed_with_account() {
        let mut settings = AppSettings::default();
        settings.set_email_signature("personal", "Best,\nAlex".to_string());
        settings.set_email_signature("work", "Regards,\nAlex".to_string());

        let mut loaded = AppSettings::parse(&serde_json::to_vec(&settings).unwrap());
        assert_eq!(loaded.email_signature("personal"), "Best,\nAlex");
        assert_eq!(loaded.email_signature("work"), "Regards,\nAlex");
        assert_eq!(AppSettings::parse(br#"{}"#).email_signature("personal"), "");

        loaded.set_email_signature("work", " \n ".to_string());
        assert_eq!(loaded.email_signature("work"), "");
        loaded.remove_account("personal");
        assert_eq!(loaded.email_signature("personal"), "");
    }

    #[test]
    fn legacy_notification_sound_boolean_and_unknown_choices_are_normalized() {
        assert_eq!(
            AppSettings::parse(br#"{"notification_sound":true}"#).notification_sound,
            NotificationSound::Classic
        );
        assert_eq!(
            AppSettings::parse(br#"{"notification_sound":false}"#).notification_sound,
            NotificationSound::Muted
        );
        assert_eq!(
            AppSettings::parse(br#"{"notification_sound":"missing"}"#).notification_sound,
            NotificationSound::Classic
        );
    }

    #[test]
    fn notification_sound_choices_round_trip_and_legacy_settings_remain_writable() {
        for &(sound, _) in NOTIFICATION_SOUND_OPTIONS {
            let json = serde_json::to_string(&sound).unwrap();
            assert_eq!(
                serde_json::from_str::<NotificationSound>(&json).unwrap(),
                sound
            );
        }

        let path = std::env::temp_dir().join(format!(
            "photon-mail-settings-legacy-sound-{}.json",
            std::process::id()
        ));
        fs::write(&path, br#"{"notification_sound":true}"#).unwrap();
        let settings = AppSettings {
            notification_sound: NotificationSound::Space,
            ..AppSettings::default()
        };
        settings.save_to_path(&path).unwrap();
        assert_eq!(AppSettings::load_from_path(&path), settings);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn settings_round_trip_and_refuse_to_overwrite_invalid_data() {
        let path =
            std::env::temp_dir().join(format!("photon-mail-settings-{}.json", std::process::id()));
        let mut settings = AppSettings::default();
        settings.auto_sync_seconds = 15;
        settings.show_gravatar = true;
        settings.force_dark_email_rendering = true;
        settings.save_to_path(&path).unwrap();
        assert_eq!(AppSettings::load_from_path(&path), settings);

        settings.auto_sync_seconds = 30;
        settings.save_to_path(&path).unwrap();
        assert_eq!(AppSettings::load_from_path(&path), settings);

        fs::write(&path, b"invalid").unwrap();
        assert_eq!(
            settings.save_to_path(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_frequencies_are_normalized_when_loaded() {
        let path = std::env::temp_dir().join(format!(
            "photon-mail-settings-invalid-{}.json",
            std::process::id()
        ));
        fs::write(
            &path,
            br#"{"auto_sync_seconds":999,"mark_read_after_millis":999,"undo_send_seconds":999}"#,
        )
        .unwrap();
        let settings = AppSettings::load_from_path(&path);
        assert_eq!(settings.auto_sync_seconds, 300);
        assert_eq!(settings.mark_read_after_millis, 0);
        assert_eq!(settings.undo_send_seconds, 5);
        fs::remove_file(path).unwrap();
    }
}
