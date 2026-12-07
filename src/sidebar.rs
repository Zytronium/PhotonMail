use freya::prelude::*;

use crate::{
    data::FOLDERS,
    icons::*,
    mail::SPAM as SPAM_FOLDER,
    model::Summary,
    state::{AppState, View},
    theme::{DARK, Rgb},
    widgets::{IconButton, badge, divider, dot, icon},
};

#[derive(PartialEq)]
pub struct Sidebar {
    pub state: AppState,
}

impl Component for Sidebar {
    fn render(&self) -> impl IntoElement {
        let state = self.state;
        let _settings = state.settings.read();
        let acc = *state.account.read();
        let fol = *state.folder.read();
        let view = *state.view.read();
        let starred_only = *state.starred_only.read();
        let in_mail = view == View::Mail;
        let accounts = state.store.read().accounts.clone();
        let account_indices = state.sidebar_account_indices();
        let accounts_expanded = accounts
            .iter()
            .enumerate()
            .any(|(index, _)| state.is_expanded(index));
        let labels_expanded = *state.sidebar_labels_expanded.read();
        let dragged_account = use_state(|| None::<String>);
        let account_confirmation = use_state(|| None::<PendingAccountAction>);

        let mut rows: Vec<Rect> = Vec::new();

        // Unified inbox
        let mut s = state;
        rows.push(rect().child(Item {
            lead: Lead::Icon(INBOX),
            text: "All inboxes".to_string(),
            active: in_mail && !starred_only && acc.is_none() && fol == 0,
            count: state.inbox_unread(None),
            indent: 0.,
            on_press: (move |_| s.go(None, 0)).into(),
        }));

        let mut s_starred = state;
        rows.push(rect().child(Item {
            lead: Lead::Icon(STAR),
            text: "Starred".to_string(),
            active: in_mail && starred_only && acc.is_none(),
            count: state.starred_unread(),
            indent: 0.,
            on_press: (move |_| s_starred.go_global_starred()).into(),
        }));

        let mut s_spam = state;
        rows.push(rect().child(Item {
            lead: Lead::Icon(SPAM),
            text: "Spam".to_string(),
            active: in_mail && !starred_only && acc.is_none() && fol == SPAM_FOLDER,
            count: state.folder_unread(None, SPAM_FOLDER),
            indent: 0.,
            on_press: (move |_| s_spam.go(None, SPAM_FOLDER)).into(),
        }));

        // Accounts section header
        rows.push(rect().child(SectionHeader {
            title: "Accounts",
            show_add: true,
            add_label: false,
            open_labels: false,
            show_toggle: true,
            expanded: accounts_expanded,
            on_toggle: {
                let mut s_accounts = state;
                let account_count = accounts.len();
                (move |_| s_accounts.set_all_expanded(account_count, !accounts_expanded)).into()
            },
            state: state.clone(),
        }));

        for i in account_indices {
            let Some(a) = accounts.get(i) else {
                continue;
            };
            let open = state.is_expanded(i);
            let mut s_toggle = state;
            let s_gear = state;
            let drag_source_id = a.id.clone();
            let mut drag_source = dragged_account.clone();
            let on_drag_start = EventHandler::new(move |_| {
                drag_source.set(Some(drag_source_id.clone()));
            });
            let drag_target_id = a.id.clone();
            let drag_target = dragged_account.clone();
            let mut s_reorder = state;
            let on_drag_over = EventHandler::new(move |_| {
                if let Some(source_id) = drag_target.read().clone() {
                    s_reorder.reorder_sidebar_accounts(&source_id, &drag_target_id);
                }
            });
            let gear_on_press: EventHandler<Event<PressEventData>> =
                (move |e: Event<PressEventData>| {
                    e.stop_propagation();
                    s_gear.set_view(View::Settings(i));
                })
                .into();
            rows.push(rect().child(GroupHeader {
                name: a.name.clone(),
                email: a.addr.clone(),
                color: a.color,
                account_index: i,
                account_id: a.id.clone(),
                open,
                active: view == View::Settings(i),
                count: state.inbox_unread(Some(i)),
                show_gear: true,
                gear_on_press: gear_on_press.clone(),
                state,
                account_confirmation: account_confirmation.clone(),
                is_dragging: dragged_account.read().is_some(),
                on_drag_start,
                on_drag_over,
                on_press: (move |_| s_toggle.toggle_expanded(i)).into(),
            }));
            if open {
                for (f, name) in FOLDERS.iter().enumerate() {
                    if f == 3 {
                        let mut s_starred = state;
                        rows.push(rect().child(Item {
                            lead: Lead::Icon(STAR),
                            text: "Starred".to_string(),
                            active: in_mail && starred_only && acc == Some(i),
                            count: state.account_starred_unread(i),
                            indent: 20.,
                            on_press: (move |_| s_starred.go_starred(i)).into(),
                        }));
                    }

                    let mut s_go = state;
                    rows.push(rect().child(Item {
                        lead: Lead::Icon(FOLDER_ICONS[f]),
                        text: name.to_string(),
                        active: in_mail && !starred_only && acc == Some(i) && fol == f,
                        count: state.account_folder_unread(i, f),
                        indent: 20.,
                        on_press: (move |_| s_go.go(Some(i), f)).into(),
                    }));
                }
            }
        }

        let custom_labels = state.settings.read().custom_labels.clone();
        rows.push(rect().child(SectionHeader {
            title: "Labels",
            show_add: true,
            add_label: true,
            open_labels: true,
            show_toggle: true,
            expanded: labels_expanded,
            on_toggle: {
                let mut s_labels = state;
                (move |_| s_labels.sidebar_labels_expanded.set(!labels_expanded)).into()
            },
            state: state.clone(),
        }));
        if labels_expanded {
            for label in custom_labels {
                let mut s_label = state;
                rows.push(rect().child(Item {
                    lead: Lead::Tinted(TAG, label.color),
                    text: label.name,
                    active: in_mail && *state.selected_custom_label.read() == Some(label.id),
                    count: state.custom_label_unread(label.id),
                    indent: 0.,
                    on_press: (move |_| s_label.go_custom_label(label.id)).into(),
                }));
            }
        }

        let mut compose_hover = use_state(|| false);
        let mut s_compose = state;
        let compose = rect()
            .width(Size::fill())
            .padding(12.)
            .corner_radius(10.)
            .horizontal()
            .center()
            .spacing(8.)
            .cursor(freya::winit::window::CursorIcon::Pointer)
            .background(if compose_hover() {
                Fill::from(DARK.accent_hover)
            } else {
                Fill::from(DARK.accent)
            })
            .on_pointer_enter(move |_| compose_hover.set(true))
            .on_pointer_leave(move |_| compose_hover.set(false))
            .on_press(move |_| {
                s_compose.draft_mail.set(None);
                s_compose.draft_pin.set(None);
                s_compose.set_view(View::Compose);
            })
            .child(icon(PENCIL, 16., DARK.accent_text))
            .child(
                label()
                    .text("New message")
                    .color(DARK.accent_text)
                    .font_weight(FontWeight::BOLD),
            );

        let (status, footer_text) = match state.store.read().summary() {
            Summary::NoAccounts => (DARK.muted, "No accounts yet".to_string()),
            Summary::Error(msg) => (DARK.danger, msg),
            Summary::Notice(msg) => (DARK.success, msg),
            Summary::Syncing => (DARK.accent, "Syncing…".to_string()),
            Summary::Synced => (DARK.success, "All accounts synced".to_string()),
        };
        let footer = rect()
            .horizontal()
            .cross_align(Alignment::Center)
            .spacing(8.)
            .padding((8., 4., 0., 4.))
            .child(dot(8., status))
            .child(label().text(footer_text).color(DARK.muted).font_size(12.));

        let mut settings_state = state;
        let settings_button = rect()
            .width(Size::fill())
            .padding((8., 10., 8., 10.))
            .corner_radius(8.)
            .horizontal()
            .cross_align(Alignment::Center)
            .spacing(8.)
            .cursor(freya::winit::window::CursorIcon::Pointer)
            .on_press(move |_| {
                settings_state.signature_settings_target.set(None);
                settings_state.set_view(View::Preferences);
            })
            .child(icon(SETTINGS, 16., DARK.muted))
            .child(label().text("Settings").color(DARK.text).font_size(13.));

        let fs = *state.focus_state.read();
        let has_focus = fs.keyboard_active && fs.area == crate::keyboard::FocusArea::Sidebar;
        let mut clear_drag = dragged_account.clone();

        let confirmation_dialog = account_confirmation.read().clone().map(|pending| {
            account_confirmation_dialog(state, pending, account_confirmation.clone())
        });

        rect()
            .width(Size::px(*state.sidebar_width.read()))
            .height(Size::fill())
            .background(crate::grain::panel())
            .padding(12.)
            .spacing(8.)
            .content(Content::Flex)
            .border(
                freya::prelude::Border::new()
                    .width(if has_focus { 2. } else { 0. })
                    .fill(DARK.accent),
            )
            .child(compose)
            .child(
                // Negative right margin pulls the ScrollView (and its scrollbar) past the outer padding to the edge
                rect()
                    .margin((0., -12., 0., 0.))
                    .width(Size::fill())
                    .height(Size::flex(1.))
                    .child(
                        ScrollView::new()
                            .height(Size::fill())
                            .children(rows.into_iter().enumerate().map(|(n, r)| r.key(n))),
                    ),
            )
            .child(divider())
            .child(footer)
            .child(settings_button)
            .on_global_pointer_up(move |_| clear_drag.set(None))
            .maybe_child(confirmation_dialog)
    }
}

#[derive(PartialEq, Clone)]
enum Lead {
    Icon(&'static [u8]),
    Tinted(&'static [u8], Rgb),
}

#[derive(PartialEq, Clone)]
struct SectionHeader {
    title: &'static str,
    show_add: bool,
    add_label: bool,
    open_labels: bool,
    show_toggle: bool,
    expanded: bool,
    on_toggle: EventHandler<Event<PressEventData>>,
    state: AppState,
}

impl Component for SectionHeader {
    fn render(&self) -> impl IntoElement {
        let show_add = self.show_add;
        let add_label = self.add_label;
        let open_labels = self.open_labels;
        let show_toggle = self.show_toggle;
        let expanded = self.expanded;
        let on_toggle = self.on_toggle.clone();
        let title = self.title;
        let state = self.state.clone();
        let _settings = state.settings.read();
        let title_element = if open_labels {
            let s_labels = state.clone();
            rect()
                .cursor(freya::winit::window::CursorIcon::Pointer)
                .on_press(move |_| s_labels.set_view(View::Labels))
                .child(
                    label()
                        .text(title.to_string())
                        .color(DARK.muted)
                        .font_size(12.)
                        .font_weight(FontWeight::BOLD),
                )
        } else {
            rect().child(
                label()
                    .text(title.to_string())
                    .color(DARK.muted)
                    .font_size(12.)
                    .font_weight(FontWeight::BOLD),
            )
        };
        let mut r = rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .padding((14., 14., 4., 12.))
            .child(title_element)
            .child(rect().width(Size::flex(1.)));
        if show_toggle {
            r = r.child(IconButton {
                bytes: if expanded {
                    CHEVRON_DOWN
                } else {
                    CHEVRON_RIGHT
                },
                color: DARK.muted,
                on_press: on_toggle,
            });
        }
        if open_labels {
            let s_labels = state;
            r = r.child(IconButton {
                bytes: SETTINGS,
                color: DARK.muted,
                on_press: (move |_| s_labels.set_view(View::Labels)).into(),
            });
        }
        if show_add {
            let mut s_add = state;
            r = r.child(IconButton {
                bytes: PLUS,
                color: DARK.muted,
                on_press: (move |_| {
                    if add_label {
                        s_add.update_settings(crate::settings_view::AppSettings::add_custom_label);
                        s_add.set_view(View::Labels);
                    } else {
                        s_add.set_view(View::AddAccount);
                    }
                })
                .into(),
            });
        }
        r
    }
}

#[derive(Clone)]
struct GroupHeader {
    name: String,
    email: String,
    color: Rgb,
    account_index: usize,
    account_id: String,
    open: bool,
    active: bool,
    count: usize,
    show_gear: bool,
    gear_on_press: EventHandler<Event<PressEventData>>,
    state: AppState,
    account_confirmation: State<Option<PendingAccountAction>>,
    is_dragging: bool,
    on_drag_start: EventHandler<()>,
    on_drag_over: EventHandler<()>,
    on_press: EventHandler<Event<PressEventData>>,
}

impl PartialEq for GroupHeader {
    fn eq(&self, _: &Self) -> bool {
        false
    }
}

impl Component for GroupHeader {
    fn render(&self) -> impl IntoElement {
        let mut hovering = use_state(|| false);
        let row_area = use_state(|| None::<(f64, f64, f64, f64)>);
        let name = self.name.clone();
        let email = self.email.clone();
        let color = self.color;
        let account_index = self.account_index;
        let account_id = self.account_id.clone();
        let account_name = self.name.clone();
        let open = self.open;
        let active = self.active;
        let count = self.count;
        let show_gear = self.show_gear;
        let gear_on_press = self.gear_on_press.clone();
        let state = self.state;
        let account_confirmation = self.account_confirmation.clone();
        let is_dragging = self.is_dragging;
        let on_drag_start = self.on_drag_start.clone();
        let on_drag_over = self.on_drag_over.clone();
        let mut row_area_sized = row_area.clone();
        let row_area_down = row_area.clone();
        let row_area_move = row_area.clone();
        let on_drag_start_global = on_drag_start.clone();
        let on_drag_move = on_drag_over.clone();
        let on_press = self.on_press.clone();
        let mut r = rect()
            .width(Size::fill())
            .padding((4., 10., 4., 8.))
            .corner_radius(8.)
            .cursor(freya::winit::window::CursorIcon::Pointer)
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(6.)
            .on_pointer_enter(move |_| {
                hovering.set(true);
                on_drag_over.call(());
            })
            .on_sized(move |event: Event<SizedEventData>| {
                let area = event.area;
                row_area_sized.set(Some((
                    f64::from(area.origin.x),
                    f64::from(area.origin.y),
                    f64::from(area.size.width),
                    f64::from(area.size.height),
                )));
            })
            .on_global_pointer_down(move |event: Event<PointerEventData>| {
                if !event.is_primary() {
                    return;
                }
                let location = event.global_location();
                if row_area_down().is_some_and(|(x, y, width, height)| {
                    location.x >= x
                        && location.x < x + width
                        && location.y >= y
                        && location.y < y + height
                }) {
                    on_drag_start_global.call(());
                }
            })
            .on_global_pointer_move(move |event: Event<PointerEventData>| {
                let location = event.global_location();
                if row_area_move().is_some_and(|(x, y, width, height)| {
                    location.x >= x
                        && location.x < x + width
                        && location.y >= y
                        && location.y < y + height
                }) {
                    on_drag_move.call(());
                }
            })
            .on_pointer_leave(move |_| hovering.set(false))
            .on_secondary_down(move |_| {
                ContextMenu::open_from_down(account_context_menu(
                    state,
                    account_index,
                    account_name.clone(),
                    account_id.clone(),
                    account_confirmation.clone(),
                ));
            })
            .on_press(on_press)
            .child(icon(
                if open { CHEVRON_DOWN } else { CHEVRON_RIGHT },
                14.,
                DARK.muted,
            ))
            .child(dot(10., color))
            .child(
                label()
                    .text(name)
                    .color(DARK.text)
                    .font_weight(FontWeight::BOLD),
            )
            .child(rect().width(Size::flex(1.)));
        if count > 0 {
            r = r.child(badge(count, active));
        }
        if active {
            r = r.background(crate::grain::selected());
        } else if hovering() {
            r = r.background(crate::grain::hover());
        }
        if show_gear {
            r = r.child(IconButton {
                bytes: SETTINGS,
                color: DARK.muted,
                on_press: gear_on_press,
            });
        }
        if hovering() && !is_dragging {
            r = r.child(
                rect()
                    .layer(Layer::Overlay)
                    .position(Position::new_absolute().top(26.).left(28.))
                    .width(Size::auto())
                    .padding((6., 8., 6., 8.))
                    .corner_radius(6.)
                    .background(DARK.panel)
                    .child(
                        label()
                            .text(email)
                            .max_lines(1)
                            .width(Size::auto())
                            .color(DARK.text)
                            .font_size(11.),
                    ),
            );
        }
        r
    }
}

#[derive(Clone, Copy, PartialEq)]
enum AccountAction {
    MarkRead,
    Remove,
}

#[derive(Clone, PartialEq)]
struct PendingAccountAction {
    account: usize,
    name: String,
    action: AccountAction,
}

fn pointer_menu_button(button: MenuButton) -> impl IntoElement {
    rect()
        .cursor(freya::winit::window::CursorIcon::Pointer)
        .width(Size::fill_minimum())
        .content(Content::fit())
        .child(button)
}

fn account_context_menu(
    state: AppState,
    account: usize,
    name: String,
    account_id: String,
    confirmation: State<Option<PendingAccountAction>>,
) -> Menu {
    let item_theme = MenuItemThemePartial::new()
        .background(DARK.panel)
        .hover_background(DARK.hover)
        .select_background(DARK.selected)
        .border_fill(DARK.panel)
        .focus_border_fill(DARK.accent)
        .corner_radius(6.)
        .color(DARK.text)
        .select_color(DARK.text);
    let mut mark_read_confirmation = confirmation.clone();
    let mark_read_name = name.clone();
    let mut remove_confirmation = confirmation.clone();
    let remove_name = name.clone();
    let mut signature_state = state;
    let edit_signature_id = account_id.clone();
    let edit_account_state = state;

    Menu::new()
        .theme(
            MenuContainerThemePartial::new()
                .background(DARK.panel)
                .padding((4., 4.))
                .shadow(DARK.divider)
                .border_fill(DARK.divider)
                .corner_radius(8.),
        )
        .child(pointer_menu_button(
            MenuButton::new()
                .theme(item_theme.clone())
                .on_press(move |_| {
                    mark_read_confirmation.set(Some(PendingAccountAction {
                        account,
                        name: mark_read_name.clone(),
                        action: AccountAction::MarkRead,
                    }));
                })
                .child("Mark all as read"),
        ))
        .child(pointer_menu_button(
            MenuButton::new()
                .theme(item_theme.clone())
                .on_press(move |_| {
                    signature_state
                        .signature_settings_target
                        .set(Some(edit_signature_id.clone()));
                    signature_state.set_view(View::Preferences);
                })
                .child("Edit signature"),
        ))
        .child(pointer_menu_button(
            MenuButton::new()
                .theme(item_theme.clone())
                .on_press(move |_| edit_account_state.set_view(View::EditAccount(account)))
                .child("Edit account"),
        ))
        .child(pointer_menu_button(
            MenuButton::new()
                .theme(item_theme)
                .on_press(move |_| {
                    remove_confirmation.set(Some(PendingAccountAction {
                        account,
                        name: remove_name.clone(),
                        action: AccountAction::Remove,
                    }));
                })
                .child("Remove account"),
        ))
}

fn account_confirmation_dialog(
    state: AppState,
    pending: PendingAccountAction,
    confirmation: State<Option<PendingAccountAction>>,
) -> impl IntoElement {
    let message = match pending.action {
        AccountAction::MarkRead => {
            "Are you sure you want to mark all emails under this account as read? This cannot be undone."
                .to_string()
        }
        AccountAction::Remove => format!("Are you sure you want to remove {}?", pending.name),
    };
    let confirm_label = match pending.action {
        AccountAction::MarkRead => "Mark all as read",
        AccountAction::Remove => "Remove account",
    };
    let account = pending.account;
    let action = pending.action;
    let mut state = state;
    let mut dismiss_from_background = confirmation.clone();
    let mut dismiss = confirmation.clone();
    let mut perform_action = confirmation.clone();
    let confirm_button_color = if action == AccountAction::Remove {
        DARK.danger
    } else {
        DARK.accent
    };

    rect()
        .layer(Layer::Overlay)
        .position(Position::new_global().top(0.).left(0.))
        .width(Size::window_percent(100.))
        .height(Size::window_percent(100.))
        .background(Color::from_argb(180, 0, 0, 0))
        .on_press(move |_| dismiss_from_background.set(None))
        .child(
            rect()
                .position(Position::new_global().top(0.).left(0.))
                .width(Size::window_percent(100.))
                .height(Size::window_percent(100.))
                .center()
                .on_press({
                    EventHandler::new(move |event: Event<PressEventData>| {
                        event.stop_propagation();
                    })
                })
                .child(
                    rect()
                        .width(Size::px(440.))
                        .padding(22.)
                        .spacing(18.)
                        .corner_radius(12.)
                        .background(DARK.panel)
                        .border(Border::new().width(1.).fill(DARK.divider))
                        .child(label().text(message).font_size(14.).color(DARK.text))
                        .child(
                            rect()
                                .horizontal()
                                .main_align(Alignment::End)
                                .spacing(10.)
                                .child(
                                    rect()
                                        .padding((8., 14., 8., 14.))
                                        .corner_radius(6.)
                                        .background(DARK.hover)
                                        .cursor(freya::winit::window::CursorIcon::Pointer)
                                        .on_press(move |_| dismiss.set(None))
                                        .child(label().text("Cancel").color(DARK.text)),
                                )
                                .child(
                                    rect()
                                        .padding((8., 14., 8., 14.))
                                        .corner_radius(6.)
                                        .background(confirm_button_color)
                                        .cursor(freya::winit::window::CursorIcon::Pointer)
                                        .on_press(move |_| {
                                            perform_action.set(None);
                                            match action {
                                                AccountAction::MarkRead => {
                                                    state.mark_account_read(account)
                                                }
                                                AccountAction::Remove => {
                                                    state.remove_account(account)
                                                }
                                            }
                                        })
                                        .child(label().text(confirm_label).color(DARK.text)),
                                ),
                        ),
                ),
        )
}

#[derive(Clone)]
struct Item {
    lead: Lead,
    text: String,
    active: bool,
    count: usize,
    indent: f32,
    on_press: EventHandler<Event<PressEventData>>,
}

impl PartialEq for Item {
    fn eq(&self, _: &Self) -> bool {
        false
    }
}

impl Component for Item {
    fn render(&self) -> impl IntoElement {
        let mut hovering = use_state(|| false);
        let lead = self.lead.clone();
        let text = self.text.clone();
        let active = self.active;
        let count = self.count;
        let indent = self.indent;
        let on_press = self.on_press.clone();
        let bg = if active {
            Some(crate::grain::selected())
        } else if hovering() {
            Some(crate::grain::hover())
        } else {
            None
        };

        let mut row = rect()
            .width(Size::fill())
            .padding((7., 10., 7., 10. + indent))
            .corner_radius(8.)
            .cursor(freya::winit::window::CursorIcon::Pointer)
            .horizontal()
            .cross_align(Alignment::Center)
            .content(Content::Flex)
            .spacing(8.)
            .on_pointer_enter(move |_| hovering.set(true))
            .on_pointer_leave(move |_| hovering.set(false))
            .on_press(on_press);
        if let Some(c) = bg {
            row = row.background(c);
        }

        let mut row = match lead {
            Lead::Icon(bytes) => row.child(icon(
                bytes,
                16.,
                if active { DARK.text } else { DARK.muted },
            )),
            Lead::Tinted(bytes, color) => row.child(icon(bytes, 16., color)),
        }
        .child(
            label()
                .text(text)
                .color(if active || count > 0 {
                    DARK.text
                } else {
                    DARK.muted
                })
                .font_weight(if active || count > 0 {
                    FontWeight::BOLD
                } else {
                    FontWeight::NORMAL
                }),
        )
        .child(rect().width(Size::flex(1.)));

        if count > 0 {
            row = row.child(badge(count, active));
        }
        row
    }
}
