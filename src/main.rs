#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod account_view;
mod cache;
mod compose;
mod data;
mod grain;
mod html_viewer;
mod icons;
mod keyboard;
mod labels;
mod labels_view;
mod link_prefs;
mod link_safety;
mod mail;
mod message_list;
mod model;
mod pane_divider;
mod pgp;
mod profile;
mod reader;
mod settings_view;
mod sidebar;
mod startup;
mod state;
mod taskbar_badge;
mod theme;
mod titlebar;
mod updater;
mod widgets;

use freya::tray::{
    TrayEvent, TrayIconBuilder,
    menu::{Menu, MenuItem},
};
use freya::{borderless::BorderlessPlugin, prelude::*};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    html_viewer::LinkConfirmDialog,
    keyboard::handle_key,
    message_list::MessageList,
    pane_divider::{DividerTarget, PaneDivider},
    reader::{AttachmentPreview, Reader},
    sidebar::Sidebar,
    state::{NotificationChannels, use_app_state},
    theme::DARK,
    titlebar::Titlebar,
};

pub const APP_NAME: &str = "Photon Mail";

/// `photon-mail --demo` shows the built-in placeholder accounts and emails instead of
/// connecting to real mail servers.
pub fn is_demo() -> bool {
    static DEMO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DEMO.get_or_init(|| std::env::args().skip(1).any(|a| a == "--demo"))
}

const APP_ICON: &[u8] = include_bytes!("../assets/icon-bg.png");
const TRAY_ICON: &[u8] = include_bytes!("../assets/icon-256.png");
static IS_WAYLAND_BACKEND: AtomicBool = AtomicBool::new(false);

fn main() {
    #[cfg(target_os = "linux")]
    if std::env::args().any(|arg| arg == "--install-desktop-entry") {
        match startup::install_linux_desktop_entry() {
            Ok(true) => println!("Installed Photon Mail's launcher entry for this build."),
            Ok(false) => {
                println!("A Photon Mail desktop entry already exists; leaving it unchanged.")
            }
            Err(error) => {
                eprintln!("Could not install Photon Mail's desktop entry: {error}");
                std::process::exit(1);
            }
        }
        return;
    }

    let (notification_open_tx, notification_open_rx) = async_channel::unbounded::<Option<String>>();
    let (notification_target_tx, notification_target_rx) = async_channel::unbounded();
    let notification_channels = NotificationChannels {
        open_rx: notification_open_rx,
        open_tx: notification_open_tx,
        target_rx: notification_target_rx,
        target_tx: notification_target_tx,
    };
    launch(
        LaunchConfig::new()
            .with_plugin(BorderlessPlugin::new().with_corner_radius(12.))
            .with_global_context(notification_channels.clone())
            .with_task({
                let notification_open_rx = notification_channels.open_rx.clone();
                move |proxy| async move {
                    while let Ok(activation_token) = notification_open_rx.recv().await {
                        let _ = proxy
                            .post_callback(move |renderer| {
                                activate_app_windows_with_token(renderer, activation_token)
                            })
                            .await;
                    }
                }
            })
            .with_window(window_config())
            .with_exit_on_close(false)
            .with_tray(
                || {
                    let open = MenuItem::with_id("open", "Open Photon Mail", true, None);
                    let quit = MenuItem::with_id("quit", "Quit", true, None);
                    let menu =
                        Menu::with_items(&[&open, &quit]).expect("Failed to create tray menu");

                    TrayIconBuilder::new()
                        .with_icon(LaunchConfig::tray_icon(TRAY_ICON))
                        .with_tooltip(APP_NAME)
                        .with_menu(Box::new(menu))
                        .build()
                        .expect("Failed to create system tray icon")
                },
                |event, mut renderer| {
                    if let TrayEvent::Menu(event) = event {
                        match event.id.as_ref() {
                            "open" => {
                                activate_app_windows(&mut renderer);
                            }
                            "quit" => renderer.exit(),
                            _ => {}
                        }
                    }
                },
            ),
    );
    taskbar_badge::clear();
}

fn window_config() -> WindowConfig {
    WindowConfig::new(app)
        .with_title(APP_NAME)
        .with_icon(LaunchConfig::window_icon(APP_ICON))
        .with_size(1200., 750.)
        .with_decorations(false)
        .with_transparency(true)
        .with_background(Color::TRANSPARENT)
        .with_window_attributes(|attributes, _| {
            #[cfg(target_os = "linux")]
            {
                let attributes =
                    freya::winit::platform::wayland::WindowAttributesExtWayland::with_name(
                        attributes,
                        "photon-mail",
                        "photon-mail",
                    );
                freya::winit::platform::x11::WindowAttributesExtX11::with_name(
                    attributes,
                    "photon-mail",
                    "photon-mail",
                )
            }
            #[cfg(not(target_os = "linux"))]
            {
                attributes
            }
        })
        .with_window_handle(|window| {
            IS_WAYLAND_BACKEND.store(is_wayland_window(window), Ordering::Relaxed);
        })
        .with_on_close(|mut renderer, window_id| {
            if settings_view::AppSettings::load_from_disk().minimize_to_tray_on_close {
                if let Some(window) = renderer.windows.get_mut(&window_id) {
                    if is_wayland_window(window.window()) {
                        return CloseDecision::Close;
                    }
                    window.window_mut().set_visible(false);
                }
            } else {
                renderer.exit();
            }
            CloseDecision::KeepOpen
        })
}

#[cfg(target_os = "linux")]
fn is_wayland_window(window: &freya::winit::window::Window) -> bool {
    use freya::winit::platform::wayland::WindowExtWayland;

    window.xdg_toplevel().is_some()
}

#[cfg(not(target_os = "linux"))]
fn is_wayland_window(_: &freya::winit::window::Window) -> bool {
    false
}

pub(crate) fn is_wayland_backend() -> bool {
    IS_WAYLAND_BACKEND.load(Ordering::Relaxed)
}

fn activate_app_windows(renderer: &mut RendererContext<'_>) {
    activate_app_windows_with_token(renderer, None);
}

fn activate_app_windows_with_token(
    renderer: &mut RendererContext<'_>,
    _activation_token: Option<String>,
) {
    if renderer.windows.is_empty() {
        renderer.launch_window(window_config());
    }

    for window in renderer.windows.values_mut() {
        let window = window.window_mut();
        window.set_minimized(false);
        window.set_visible(true);
        window.request_redraw();
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(token) = _activation_token.as_ref() {
            use freya::winit::platform::startup_notify::WindowExtStartupNotify;
            let token = freya::winit::window::ActivationToken::from_raw(token.clone());
            let _ = window.activate_with_token(token);
        } else {
            window.focus_window();
        }

        #[cfg(not(all(unix, not(target_os = "macos"))))]
        window.focus_window();
    }
}

fn app() -> impl IntoElement {
    let mut state = use_app_state();
    use_hook(|| {
        let state = state.clone();
        let window_id = Platform::window_id();
        Effect::create_sync(move || {
            crate::taskbar_badge::set_unread_count(window_id, state.inbox_unread(None));
        });
    });
    let (grain_texture_strength, theme_mode, accent_color, background_hue, background_intensity) = {
        let settings = state.settings.read();
        (
            settings.grain_texture_strength,
            settings.theme,
            settings.accent_color,
            settings.background_hue,
            settings.background_intensity,
        )
    };
    grain::set_strength(grain_texture_strength);
    crate::theme::set_current(
        theme_mode,
        accent_color,
        background_hue,
        background_intensity,
    );

    // Subscribe to search_query so the app re-renders when it changes, allowing MessageList
    // to re-filter messages. Without this, the parent never re-renders on search query changes
    // because AppState contains State<T> fields which compare equal by Arc pointer identity.
    let _ = state.search_query.read();

    // Link confirmation dialog — uses Freya's Popup component for proper z-order and centering.
    let show_link_dialog = *state.link_dialog_open.read();
    let close_link_dialog = {
        let mut dialog_open = state.link_dialog_open.clone();
        let mut dialog_url = state.link_dialog_url.clone();
        let mut dialog_sender = state.link_dialog_sender.clone();
        EventHandler::new(move |_| {
            dialog_open.set(false);
            dialog_url.set(String::new());
            dialog_sender.set(String::new());
        })
    };

    let send_error = state.store.read().send_error.clone();
    let pending_sends = state.pending_sends.read().clone();
    let update_available = state.update_available.read().clone();
    let update_status = state.update_status.read().clone();
    let update_installing = *state.update_installing.read();
    let dismiss_update = {
        let mut available = state.update_available.clone();
        let mut status = state.update_status.clone();
        EventHandler::new(move |_| {
            available.set(None);
            status.set(None);
        })
    };
    let install_update = update_available.clone().map(|update| {
        let mut installing = state.update_installing.clone();
        let mut status = state.update_status.clone();
        EventHandler::new(move |_| {
            installing.set(true);
            status.set(Some("Downloading update…".to_string()));
            let mut installing = installing;
            let mut status = status;
            let update = update.clone();
            let receiver = updater::download_and_install_in_background(update);
            spawn(async move {
                match receiver.recv().await {
                    Ok(Ok(())) => {
                        installing.set(false);
                        status.set(Some(
                            "Installer started; follow the system prompts.".to_string(),
                        ));
                    }
                    Ok(Err(error)) => {
                        installing.set(false);
                        status.set(Some(format!("Update failed: {error}")));
                    }
                    Err(_) => {
                        installing.set(false);
                        status.set(Some(
                            "The update installer stopped unexpectedly.".to_string(),
                        ));
                    }
                }
            });
        })
    });
    let dismiss_send_error = {
        let mut store = state.store.clone();
        EventHandler::new(move |_| {
            store.write().send_error = None;
        })
    };

    let view = *state.view.read();
    let show_full_page = view.is_full_page();
    let mut panes = rect()
        .horizontal()
        .content(Content::Flex)
        .width(Size::fill())
        .height(Size::fill())
        .child(Sidebar { state })
        .child(PaneDivider {
            state,
            target: DividerTarget::Sidebar,
        });
    if show_full_page {
        panes = panes.child(Reader { state });
    } else {
        panes = panes
            .child(MessageList { state })
            .child(PaneDivider {
                state,
                target: DividerTarget::MessageList,
            })
            .child(Reader { state });
    }

    rect()
        .expanded()
        .background(DARK.bg)
        .vertical()
        .on_global_key_down(move |e: Event<KeyboardEventData>| {
            // Read fresh each time so we never act on a stale copy.
            let mut fs = *state.focus_state.read();
            if handle_key(&e, &mut state, &mut fs) {
                e.stop_propagation();
                state.focus_state.set(fs);
            }
        })
        .on_global_pointer_down(move |_| {
            let mut fs = *state.focus_state.read();
            fs.keyboard_active = false;
            state.focus_state.set(fs);
        })
        .child(ContextMenuViewer::new())
        .child(Titlebar { state })
        .maybe_child(send_error.map(|msg| {
            rect()
                .horizontal()
                .width(Size::fill())
                .padding(8.)
                .spacing(12.)
                .background(DARK.danger)
                .child(label().text(msg).color((255, 255, 255)).font_size(13.))
                .child(
                    rect()
                        .padding((2., 10., 2., 10.))
                        .corner_radius(4.)
                        .on_press(dismiss_send_error)
                        .child(
                            label()
                                .text("Dismiss")
                                .color((255, 255, 255))
                                .font_size(13.),
                        ),
                )
        }))
        .maybe_child((!pending_sends.is_empty()).then(|| {
            rect()
                .vertical()
                .spacing(4.)
                .children(pending_sends.iter().map(|pending| {
                    let id = pending.id;
                    let remaining_seconds = pending.remaining_seconds;
                    let mut state = state;
                    rect()
                        .horizontal()
                        .width(Size::fill())
                        .padding(8.)
                        .spacing(12.)
                        .background(DARK.accent)
                        .child(
                            label()
                                .text(format!("Message queued — {}s to undo", remaining_seconds))
                                .color((255, 255, 255))
                                .font_size(13.),
                        )
                        .child(
                            rect()
                                .padding((2., 10., 2., 10.))
                                .corner_radius(4.)
                                .cursor(freya::winit::window::CursorIcon::Pointer)
                                .on_press(move |_| state.undo_pending_send(id))
                                .child(
                                    label()
                                        .text("Undo send")
                                        .color((255, 255, 255))
                                        .font_size(13.),
                                ),
                        )
                }))
        }))
        .child(panes)
        .maybe_child(show_link_dialog.then(|| {
            // Manual overlay using the same approach as freya-components' PopupBackground
            // but with our own dark theme styling.
            rect()
                .layer(Layer::Overlay)
                .position(Position::new_global().top(0.).left(0.))
                .width(Size::window_percent(100.))
                .height(Size::window_percent(100.))
                .background(Color::from_argb(180, 0, 0, 0))
                .on_press(close_link_dialog)
                .child(
                    rect()
                        .position(Position::new_global().top(0.).left(0.))
                        .width(Size::window_percent(100.))
                        .height(Size::window_percent(100.))
                        .center()
                        .on_press({
                            EventHandler::new(move |e: Event<freya::prelude::PressEventData>| {
                                e.stop_propagation();
                            })
                        })
                        .child(LinkConfirmDialog { state }),
                )
        }))
        .maybe_child(
            (update_available.is_some() || update_status.is_some()).then(|| {
                rect()
                    .layer(Layer::Overlay)
                    .position(Position::new_global().top(0.).left(0.))
                    .width(Size::window_percent(100.))
                    .height(Size::window_percent(100.))
                    .background(Color::from_argb(180, 0, 0, 0))
                    .center()
                    .child(
                        rect()
                            .vertical()
                            .width(Size::px(420.))
                            .padding(24.)
                            .spacing(16.)
                            .corner_radius(12.)
                            .background(DARK.panel)
                            .child(
                                label()
                                    .text("Photon Mail update available")
                                    .color(DARK.text)
                                    .font_size(20.),
                            )
                            .maybe_child(update_available.as_ref().map(|update| {
                                rect()
                                    .vertical()
                                    .spacing(8.)
                                    .child(
                                        label()
                                            .text(format!(
                                                "Version {} is ready to install.",
                                                update.version
                                            ))
                                            .color(DARK.text)
                                            .font_size(14.),
                                    )
                                    .child(
                                        rect()
                                            .padding((4., 0.))
                                            .cursor(freya::winit::window::CursorIcon::Pointer)
                                            .on_press({
                                                let url = update.release_url.clone();
                                                EventHandler::new(move |_| {
                                                    if let Err(error) = open::that(&url) {
                                                        eprintln!(
                                                            "Could not open release notes: {error}"
                                                        );
                                                    }
                                                })
                                            })
                                            .child(
                                                label()
                                                    .text("View release notes")
                                                    .color(DARK.accent)
                                                    .font_size(13.),
                                            ),
                                    )
                            }))
                            .maybe_child(
                                update_status.clone().map(|status| {
                                    label().text(status).color(DARK.text).font_size(13.)
                                }),
                            )
                            .child(
                                rect()
                                    .horizontal()
                                    .spacing(12.)
                                    .child(
                                        rect()
                                            .padding((8., 14.))
                                            .corner_radius(6.)
                                            .background(DARK.accent)
                                            .maybe_child(update_installing.then(|| {
                                                label()
                                                    .text("Preparing update…")
                                                    .color((255, 255, 255))
                                                    .font_size(13.)
                                            }))
                                            .maybe_child((!update_installing).then(|| {
                                                rect()
                                                    .cursor(
                                                        freya::winit::window::CursorIcon::Pointer,
                                                    )
                                                    .on_press(
                                                        install_update.expect("update action"),
                                                    )
                                                    .child(
                                                        label()
                                                            .text(if update_status.is_some() {
                                                                "Retry update"
                                                            } else {
                                                                "Update now"
                                                            })
                                                            .color((255, 255, 255))
                                                            .font_size(13.),
                                                    )
                                            })),
                                    )
                                    .child(
                                        rect()
                                            .padding((8., 14.))
                                            .corner_radius(6.)
                                            .cursor(freya::winit::window::CursorIcon::Pointer)
                                            .on_press(dismiss_update)
                                            .child(
                                                label()
                                                    .text("Later")
                                                    .color(DARK.text)
                                                    .font_size(13.),
                                            ),
                                    ),
                            ),
                    )
            }),
        )
        .maybe_child({
            // Attachment preview overlay
            let show_preview = *state.attachment_preview_open.read();
            show_preview.then(|| {
                let close_preview = {
                    let mut preview_open = state.attachment_preview_open.clone();
                    let mut preview_fs = state.attachment_preview_fullscreen.clone();
                    EventHandler::new(move |_| {
                        preview_open.set(false);
                        preview_fs.set(false);
                    })
                };
                rect()
                    .layer(Layer::Overlay)
                    .position(Position::new_global().top(0.).left(0.))
                    .width(Size::window_percent(100.))
                    .height(Size::window_percent(100.))
                    .background(Color::from_argb(180, 0, 0, 0))
                    .on_press(close_preview.clone())
                    .child(
                        rect()
                            .position(Position::new_global().top(0.).left(0.))
                            .width(Size::window_percent(100.))
                            .height(Size::window_percent(100.))
                            .center()
                            .on_press({
                                EventHandler::new(
                                    move |e: Event<freya::prelude::PressEventData>| {
                                        e.stop_propagation();
                                    },
                                )
                            })
                            .child(AttachmentPreview { state }),
                    )
            })
        })
}
