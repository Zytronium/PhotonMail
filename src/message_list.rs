use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use freya::prelude::*;
use freya_components::{
    input::InputColorsThemePartial,
    menu::{MenuContainerThemePartial, MenuItemThemePartial},
};

use crate::{
    data::FOLDERS,
    icons::*,
    mail::{
        ARCHIVE as ARCHIVE_FOLDER, DRAFTS, INBOX as INBOX_FOLDER, SENT, SPAM as SPAM_FOLDER,
        TRASH as TRASH_FOLDER,
    },
    model::Store,
    state::{AppState, bulk_toggle_target, contains_ignore_case},
    theme::DARK,
    widgets::{Chip, ProfileAvatar, divider, dot, icon},
};

/// Emails per page. Only this many rows are ever built.
const EMAILS_PER_PAGE: usize = 25;
const MESSAGE_ROW_HEIGHT: f32 = 90.;

/// How the search is paced. The scanning itself runs on a worker thread, so the UI task
/// only (a) copies a small chunk of mail headers to the worker, (b) collects hits, and
/// (c) sleeps. Chunks in flight are capped, so memory stays flat however many emails
/// there are: a chunk's copies are dropped as soon as the worker has checked it.
const CHUNK_SIZE: usize = 128;
const MAX_IN_FLIGHT: usize = 3;
const FIRST_PAGE_POLL: Duration = Duration::from_millis(10);
const BACKGROUND_POLL: Duration = Duration::from_millis(25);
/// Once the first page is full the worker rests this long after every chunk.
const BACKGROUND_WORKER_REST: Duration = Duration::from_millis(2);
/// Once the first page is full, new matches only reach the UI this often. Every publish
/// re-renders the list, and the page count doesn't need to move faster than this.
const PUBLISH_EVERY: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct SearchScope {
    account: Option<usize>,
    folder: usize,
    unread_only: bool,
    starred_only: bool,
}

#[derive(Clone, Default)]
struct SearchProgress {
    query: String,
    scope: SearchScope,
    generation: u64,
    results: Vec<usize>,
    done: bool,
}

impl SearchProgress {
    fn append_matches(&mut self, matches: impl IntoIterator<Item = usize>) {
        self.results.extend(matches);
    }
}

#[derive(Clone, Copy)]
struct SearchCandidate {
    index: usize,
    account: usize,
    folder: usize,
    uid: u32,
}

fn search_candidates(state: AppState, indices: &[usize]) -> Vec<SearchCandidate> {
    let store = state.store.read();
    indices
        .iter()
        .filter_map(|&index| {
            store.mails.get(index).map(|mail| SearchCandidate {
                index,
                account: mail.account,
                folder: mail.folder,
                uid: mail.uid,
            })
        })
        .collect()
}

/// The searchable parts of one mail. Bodies are shared (`Arc`), the rest is copied; a
/// document lives only until the worker has checked it.
struct SearchDoc {
    index: usize,
    fields: [String; 6],
    body: Option<Arc<str>>,
}

fn doc_matches(doc: &SearchDoc, query: &str) -> bool {
    doc.fields
        .iter()
        .any(|field| contains_ignore_case(field, query))
        || doc
        .body
        .as_ref()
        .is_some_and(|body| contains_ignore_case(body, query))
}

fn build_chunk(store: &Store, candidates: &[SearchCandidate]) -> Vec<SearchDoc> {
    candidates
        .iter()
        .filter_map(|candidate| {
            // Indices shift when mail is removed, so confirm the candidate is still where
            // it was and otherwise find it through the store's O(1) index.
            let index = if candidate.uid == 0
                || store.mails.get(candidate.index).is_some_and(|mail| {
                mail.account == candidate.account
                    && mail.folder == candidate.folder
                    && mail.uid == candidate.uid
            }) {
                candidate.index
            } else {
                store.index_of(candidate.account, candidate.folder, candidate.uid)?
            };
            let mail = store.mails.get(index)?;
            if mail.removed {
                return None;
            }
            Some(SearchDoc {
                index,
                fields: [
                    mail.subject.clone(),
                    mail.from.clone(),
                    mail.from_email.clone(),
                    mail.to.clone(),
                    mail.to_email.clone(),
                    mail.preview.clone(),
                ],
                body: match &mail.body {
                    crate::model::BodyState::Loaded { text, .. } => Some(text.clone()),
                    _ => None,
                },
            })
        })
        .collect()
}

/// Searches every candidate without blocking the UI: the matching runs on a worker thread
/// that is fed small chunks and stops as soon as this task ends (a new search or a changed
/// view drops the channels). Non-matches are discarded the moment they are checked; only
/// the indices of matches are kept.
fn start_progressive_search(
    state: AppState,
    mut progress: State<SearchProgress>,
    query: String,
    generation: u64,
    candidates: Vec<SearchCandidate>,
) {
    let (doc_tx, doc_rx) = mpsc::sync_channel::<Vec<SearchDoc>>(MAX_IN_FLIGHT + 1);
    let (hit_tx, hit_rx) = mpsc::channel::<Vec<usize>>();
    let relaxed = Arc::new(AtomicBool::new(false));
    {
        let query = query.clone();
        let relaxed = relaxed.clone();
        thread::spawn(move || {
            while let Ok(docs) = doc_rx.recv() {
                let hits = docs
                    .iter()
                    .filter(|doc| doc_matches(doc, &query))
                    .map(|doc| doc.index)
                    .collect::<Vec<_>>();
                drop(docs);
                // Always reply, even with no hits: it marks the chunk as done.
                if hit_tx.send(hits).is_err() {
                    break;
                }
                if relaxed.load(Ordering::Relaxed) {
                    thread::sleep(BACKGROUND_WORKER_REST);
                }
            }
        });
    }

    spawn(async move {
        let mut cursor = 0usize;
        let mut in_flight = 0usize;
        let mut pending: Vec<usize> = Vec::new();
        let mut last_publish = Instant::now();
        loop {
            if progress.peek().generation != generation
                || state.search_query.peek().trim().to_lowercase() != query
            {
                return;
            }

            while let Ok(hits) = hit_rx.try_recv() {
                in_flight = in_flight.saturating_sub(1);
                pending.extend(hits);
            }

            while in_flight < MAX_IN_FLIGHT && cursor < candidates.len() {
                let end = (cursor + CHUNK_SIZE).min(candidates.len());
                let _span = crate::profile::span("search build_chunk");
                let docs = build_chunk(&state.store.read(), &candidates[cursor..end]);
                cursor = end;
                if docs.is_empty() {
                    continue;
                }
                if doc_tx.send(docs).is_err() {
                    return;
                }
                in_flight += 1;
            }

            let finished = cursor >= candidates.len() && in_flight == 0;
            let first_page_full = progress.peek().results.len() >= EMAILS_PER_PAGE;
            relaxed.store(first_page_full, Ordering::Relaxed);

            // Until the first page is full every match is shown at once; after that matches
            // are handed over in batches so the list isn't re-rendered for every chunk.
            if finished
                || (!pending.is_empty()
                && (!first_page_full || last_publish.elapsed() >= PUBLISH_EVERY))
            {
                let mut progress = progress.write();
                if progress.generation != generation {
                    return;
                }
                progress.append_matches(std::mem::take(&mut pending));
                last_publish = Instant::now();
                if finished {
                    progress.done = true;
                    return;
                }
            }

            futures_timer::Delay::new(if first_page_full {
                BACKGROUND_POLL
            } else {
                FIRST_PAGE_POLL
            })
                .await;
        }
    });
}

pub struct MessageList {
    pub state: AppState,
}

fn first_email_address(email_list: &str) -> &str {
    email_list.split(',').next().unwrap_or_default().trim()
}

fn page_count(total: usize) -> usize {
    total.div_ceil(EMAILS_PER_PAGE).max(1)
}

fn clamped_page(total: usize, page: usize) -> usize {
    page.min(page_count(total) - 1)
}

fn page_rows(indices: &[usize], page: usize) -> &[usize] {
    let start = (page * EMAILS_PER_PAGE).min(indices.len());
    let end = start.saturating_add(EMAILS_PER_PAGE).min(indices.len());
    &indices[start..end]
}

/// "Page 2 of 7", or "Page 2 of 7+" while a search may still find more results.
fn page_label(page: usize, total: usize, searching: bool) -> String {
    format!(
        "Page {} of {}{}",
        page + 1,
        page_count(total),
        if searching { "+" } else { "" }
    )
}

/// Three dots that light up in turn. Built from plain rects so it needs nothing beyond
/// core Freya. Its timer stops when the component is dropped.
struct Spinner;

impl PartialEq for Spinner {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Component for Spinner {
    fn render(&self) -> impl IntoElement {
        let mut tick = use_state(|| 0usize);
        let _alive = use_hook(move || {
            let token = Rc::new(());
            let weak = Rc::downgrade(&token);
            spawn(async move {
                loop {
                    futures_timer::Delay::new(Duration::from_millis(180)).await;
                    if weak.upgrade().is_none() {
                        break;
                    }
                    let next = tick.peek().wrapping_add(1);
                    tick.set(next);
                }
            });
            token
        });
        let active = *tick.read() % 3;
        let mut row = rect().horizontal().cross_align(Alignment::Center).spacing(4.);
        for i in 0..3 {
            row = row.child(dot(6., if i == active { DARK.accent } else { DARK.muted }));
        }
        row
    }
}

impl PartialEq for MessageList {
    fn eq(&self, _: &Self) -> bool {
        false
    }
}

impl Component for MessageList {
    fn render(&self) -> impl IntoElement {
        let _span = crate::profile::span("MessageList render");
        let mut state = self.state;
        let unread_only = *state.unread_only.read();
        let starred_only = *state.starred_only.read();
        let acc = *state.account.read();
        let fol = *state.folder.read();
        let scope = SearchScope {
            account: acc,
            folder: fol,
            unread_only,
            starred_only,
        };
        let mut s_filter = state;
        let mut s_all = state;
        let search_query = state.search_query.clone();

        // Track whether the search input has focus so the keyboard handler can skip navigation
        let search_a11y_id = use_a11y();
        let search_focus = use_focus(search_a11y_id);
        {
            // Only write on change: this state is read below, so an unconditional write
            // would re-render this list again and again.
            let focused = search_focus.read().is_focused();
            if state.focus_state.peek().search_input_focused != focused {
                let mut focus_state = state.focus_state;
                focus_state.write().search_input_focused = focused;
            }
        }

        // Search the full current view, a slice at a time, independently of the page shown.
        let query_text = search_query.peek().clone();
        let query = query_text.trim().to_lowercase();
        let mut search_progress = use_state(SearchProgress::default);
        let mut page = use_state(|| 0usize);
        // Read only what is needed: cloning the results here on every render got slow with
        // tens of thousands of matches.
        let (previous_query, previous_scope, previous_generation) = {
            let previous = search_progress.read();
            (previous.query.clone(), previous.scope, previous.generation)
        };
        let view_changed = previous_query != query || previous_scope != scope;
        if view_changed {
            state.clear_bulk_selection();
            let generation = previous_generation.wrapping_add(1);
            search_progress.set(SearchProgress {
                query: query.clone(),
                scope,
                generation,
                results: Vec::new(),
                done: query.is_empty(),
            });
            page.set(0);
            if !query.is_empty() {
                // The only full pass over the view: it fixes the order the search walks.
                let all_visible = state.visible();
                start_progressive_search(
                    state,
                    search_progress.clone(),
                    query.clone(),
                    generation,
                    search_candidates(state, &all_visible),
                );
            }
        }
        let stored_page = if view_changed { 0 } else { *page.read() };
        // Without a search, only the rows of the shown page are ever gathered (O(n), no full
        // sort). With a search, the rows come from the matches found so far.
        let (searching, total, rows_on_page, current_page) = if query.is_empty() {
            let (total, rows) = state.visible_page_of(stored_page, EMAILS_PER_PAGE);
            let current_page = clamped_page(total, stored_page);
            if current_page != stored_page {
                let (_, rows) = state.visible_page_of(current_page, EMAILS_PER_PAGE);
                (false, total, rows, current_page)
            } else {
                (false, total, rows, current_page)
            }
        } else {
            let progress = search_progress.read();
            let total = progress.results.len();
            let current_page = clamped_page(total, stored_page);
            (
                !progress.done,
                total,
                page_rows(&progress.results, current_page).to_vec(),
                current_page,
            )
        };
        if current_page != stored_page {
            // The list got shorter (e.g. a message was archived).
            page.set(current_page);
        }
        {
            // Keyboard navigation works on the page that is showing.
            let mut visible_page = state.visible_page;
            if *visible_page.peek() != rows_on_page {
                visible_page.set(rows_on_page.clone());
            }
        }

        // Search bar
        let search_bar = rect()
            .width(Size::fill())
            .padding((6., 12., 6., 12.))
            .corner_radius(10.)
            .border(freya::prelude::Border::new().width(1.).fill(DARK.divider))
            .background(Color::from_rgb(DARK.bg.0, DARK.bg.1, DARK.bg.2).with_a(128))
            .horizontal()
            .cross_align(Alignment::Center)
            .spacing(6.)
            .child(icon(SEARCH, 14., DARK.muted))
            .child(
                Input::new(search_query.clone())
                    .a11y_id(search_a11y_id)
                    .placeholder("Search messages…")
                    .flat()
                    .compact()
                    .width(Size::fill())
                    .theme_colors(
                        InputColorsThemePartial::new()
                            .focus_background(Color::TRANSPARENT)
                            .focus_border_fill(Color::TRANSPARENT)
                            .border_fill(Color::TRANSPARENT)
                            .color(DARK.text)
                            .placeholder_color(DARK.muted),
                    ),
            );

        let chip_on_press: EventHandler<Event<PressEventData>> = (move |_| {
            let v = !*s_filter.unread_only.read();
            s_filter.set_unread_only(v);
        })
            .into();

        let all_on_press: EventHandler<Event<PressEventData>> = (move |_| {
            s_all.set_unread_only(false);
        })
            .into();

        let selected_label = *state.selected_custom_label.read();
        let title = if let Some(label_id) = selected_label {
            state
                .settings
                .read()
                .custom_labels
                .iter()
                .find(|label| label.id == label_id)
                .map_or_else(|| "Custom label".to_string(), |label| label.name.clone())
        } else if starred_only {
            "Starred".to_string()
        } else if acc.is_none() && fol == INBOX_FOLDER {
            "All inboxes".to_string()
        } else {
            FOLDERS.get(fol).copied().unwrap_or("Inbox").to_string()
        };
        let shown = total;
        // Selection is per page: "Select all" covers only the rows on this page.
        let selected_indices = {
            let selected = state.bulk_selected.read();
            rows_on_page
                .iter()
                .copied()
                .filter(|index| selected.contains(index))
                .collect::<Vec<_>>()
        };
        let all_selected = !rows_on_page.is_empty() && selected_indices.len() == rows_on_page.len();

        let mut s_bulk_select = state;
        let page_for_selection = rows_on_page.clone();
        let select_all_on_press: EventHandler<Event<PressEventData>> = (move |_| {
            s_bulk_select.set_bulk_selection(&page_for_selection, true);
        })
            .into();
        let mut s_bulk_deselect = state;
        let page_for_deselection = rows_on_page.clone();
        let deselect_all_on_press: EventHandler<Event<PressEventData>> = (move |_| {
            s_bulk_deselect.set_bulk_selection(&page_for_deselection, false);
        })
            .into();
        let selection_toolbar = rect()
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(8.)
            .child(Chip {
                text: "Select all".to_string(),
                active: all_selected,
                on_press: select_all_on_press,
            })
            .child(Chip {
                text: "Deselect all".to_string(),
                active: !selected_indices.is_empty(),
                on_press: deselect_all_on_press,
            })
            .child(
                label()
                    .text(format!("{} selected", selected_indices.len()))
                    .color(DARK.muted)
                    .font_size(12.),
            );

        let bulk_actions = if selected_indices.is_empty() {
            None
        } else {
            let selected_in_archive = {
                let store = state.store.read();
                selected_indices.iter().all(|index| {
                    store
                        .mails
                        .get(*index)
                        .is_some_and(|mail| mail.folder == ARCHIVE_FOLDER)
                })
            };
            let selected_in_spam = {
                let store = state.store.read();
                selected_indices.iter().all(|index| {
                    store
                        .mails
                        .get(*index)
                        .is_some_and(|mail| mail.folder == SPAM_FOLDER)
                })
            };
            let (read_action_label, target_unread) =
                bulk_read_action(selected_indices.iter().map(|&index| state.is_unread(index)));

            let mut s_bulk_archive = state;
            let archive_indices = selected_indices.clone();
            let archive_on_press: EventHandler<Event<PressEventData>> = (move |_| {
                s_bulk_archive.bulk_archive(&archive_indices);
            })
                .into();

            let mut s_bulk_spam = state;
            let spam_indices = selected_indices.clone();
            let spam_on_press: EventHandler<Event<PressEventData>> = (move |_| {
                s_bulk_spam.bulk_spam(&spam_indices);
            })
                .into();

            let mut s_bulk_trash = state;
            let trash_indices = selected_indices.clone();
            let trash_on_press: EventHandler<Event<PressEventData>> = (move |_| {
                s_bulk_trash.bulk_trash(&trash_indices);
            })
                .into();

            let mut s_bulk_read = state;
            let read_indices = selected_indices.clone();
            let read_on_press: EventHandler<Event<PressEventData>> = (move |_| {
                s_bulk_read.bulk_set_unread(&read_indices, target_unread);
            })
                .into();

            Some(
                rect()
                    .horizontal()
                    .content(Content::Flex)
                    .cross_align(Alignment::Center)
                    .spacing(6.)
                    .child(Chip {
                        text: if selected_in_archive {
                            "Unarchive".to_string()
                        } else {
                            "Archive".to_string()
                        },
                        active: false,
                        on_press: archive_on_press,
                    })
                    .child(Chip {
                        text: if selected_in_spam {
                            "Not spam".to_string()
                        } else {
                            "Spam".to_string()
                        },
                        active: false,
                        on_press: spam_on_press,
                    })
                    .child(Chip {
                        text: "Trash".to_string(),
                        active: false,
                        on_press: trash_on_press,
                    })
                    .child(Chip {
                        text: read_action_label.to_string(),
                        active: false,
                        on_press: read_on_press,
                    }),
            )
        };

        let heading = rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(8.)
            .padding((6., 4., 2., 4.))
            .child(
                label()
                    .text(title)
                    .color(DARK.text)
                    .font_size(18.)
                    .font_weight(FontWeight::BOLD),
            )
            .child(rect().width(Size::flex(1.)))
            .maybe_child(searching.then(|| Spinner))
            .child(
                label()
                    .text(if !query.is_empty() {
                        if searching {
                            format!("{shown} found · searching…")
                        } else {
                            format!("{shown} found")
                        }
                    } else {
                        format!("{shown} messages")
                    })
                    .color(DARK.muted)
                    .font_size(12.),
            );

        let toolbar = rect()
            .width(Size::fill())
            .vertical()
            .spacing(8.)
            .padding((6., 12., 10., 12.))
            .child(heading)
            .child(search_bar)
            .child(
                rect()
                    .horizontal()
                    .content(Content::Flex)
                    .cross_align(Alignment::Center)
                    .spacing(8.)
                    .child(Chip {
                        text: "All".to_string(),
                        active: !unread_only,
                        on_press: all_on_press,
                    })
                    .child(Chip {
                        text: "Unread".to_string(),
                        active: unread_only,
                        on_press: chip_on_press,
                    }),
            )
            .child(selection_toolbar)
            .maybe_child(bulk_actions);

        let body = if total == 0 {
            if query_text.trim().is_empty() {
                rect()
                    .padding(24.)
                    .child(label().text("No messages").color(DARK.muted))
            } else if searching {
                rect()
                    .padding(24.)
                    .horizontal()
                    .cross_align(Alignment::Center)
                    .spacing(10.)
                    .child(Spinner)
                    .child(label().text("Searching…").color(DARK.muted))
            } else {
                rect()
                    .padding(24.)
                    .child(label().text("No matching messages").color(DARK.muted))
            }
        } else {
            let mut list = rect().width(Size::fill()).vertical();
            for &index in &rows_on_page {
                list = list.child(
                    rect()
                        .key(index)
                        .width(Size::fill())
                        .height(Size::px(MESSAGE_ROW_HEIGHT))
                        .padding((1., 0., 1., 0.))
                        .child(MessageRow { state, i: index }),
                );
            }

            // Pagination controls. Changing page drops the selection so bulk actions can
            // never touch rows that are no longer on screen.
            let total_pages = page_count(total);
            let has_prev = current_page > 0;
            let has_next = current_page + 1 < total_pages;
            let prev_on_press: EventHandler<Event<PressEventData>> = (move |_| {
                let mut s = state;
                let mut p = page;
                s.clear_bulk_selection();
                p.set(current_page.saturating_sub(1));
            })
                .into();
            let next_on_press: EventHandler<Event<PressEventData>> = (move |_| {
                let mut s = state;
                let mut p = page;
                s.clear_bulk_selection();
                p.set(current_page + 1);
            })
                .into();
            let pager = rect()
                .width(Size::fill())
                .horizontal()
                .content(Content::Flex)
                .main_align(Alignment::Center)
                .cross_align(Alignment::Center)
                .spacing(10.)
                .padding((8., 4., 6., 4.))
                .child(if has_prev {
                    rect().child(Chip {
                        text: "‹ Prev".to_string(),
                        active: false,
                        on_press: prev_on_press,
                    })
                } else {
                    rect().child(label().text("‹ Prev").color(DARK.muted))
                })
                .child(
                    label()
                        .text(page_label(current_page, total, searching))
                        .color(DARK.text)
                        .font_size(12.),
                )
                .child(if has_next {
                    rect().child(Chip {
                        text: "Next ›".to_string(),
                        active: false,
                        on_press: next_on_press,
                    })
                } else {
                    rect().child(label().text("Next ›").color(DARK.muted))
                });

            rect()
                .width(Size::fill())
                .height(Size::flex(1.))
                .vertical()
                .content(Content::Flex)
                .child(
                    // Keyed by page so each page opens scrolled to the top.
                    ScrollView::new()
                        .key(current_page)
                        .width(Size::fill())
                        .height(Size::flex(1.))
                        .child(list),
                )
                .child(divider())
                .child(pager)
        };

        let fs = *state.focus_state.read();
        let has_focus = fs.keyboard_active && fs.area == crate::keyboard::FocusArea::MessageList;

        rect()
            .width(Size::px(*state.message_list_width.read()))
            .height(Size::fill())
            .background(crate::grain::surface())
            .padding(2.)
            .vertical()
            .content(Content::Flex)
            .border(
                freya::prelude::Border::new()
                    .width(if has_focus { 2. } else { 0. })
                    .fill(DARK.accent),
            )
            .child(toolbar)
            .child(divider())
            .child(body)
    }
}

struct MessageRow {
    state: AppState,
    i: usize,
}

impl PartialEq for MessageRow {
    // The row reads the store and selection state itself and re-renders when they change,
    // so a parent re-render only needs to rebuild it when it shows a different mail.
    fn eq(&self, other: &Self) -> bool {
        self.i == other.i && self.state == other.state
    }
}

impl Component for MessageRow {
    fn render(&self) -> impl IntoElement {
        let _span = crate::profile::span("MessageRow render");
        let mut hovering = use_state(|| false);
        let mut avatar_hovering = use_state(|| false);
        let state = self.state;
        let i = self.i;
        let (m, account, labels) = {
            let store = state.store.read();
            let Some(m) = store.mails.get(i).cloned() else {
                return rect();
            };
            let account = store.accounts[m.account].clone();
            let labels = store.labels_for_mail(i);
            (m, account, labels)
        };
        let open_selected = *state.selected.read() == Some(i);
        let bulk_selected = state.bulk_selected.read().contains(&i);
        let avatar_hovered = avatar_hovering();
        let unread = state.is_unread(i);
        let unified = state.account.read().is_none();
        let weight = if unread {
            FontWeight::BOLD
        } else {
            FontWeight::NORMAL
        };
        let bg = if open_selected || bulk_selected {
            Some(crate::grain::selected())
        } else if hovering() {
            Some(crate::grain::hover())
        } else {
            None
        };

        let mut s_select = state;
        let mut s_archive = state;
        let mut s_unarchive = state;
        let mut s_spam = state;
        let mut s_not_spam = state;
        let mut s_trash = state;
        let mut s_read = state;
        let mut s_star = state;
        let mut s_restore = state;
        let mut s_bulk_select = state;

        // Date, or quick actions while hovering. Same fixed height in both states.
        // Use inline buttons without pointer handlers to avoid flicker — IconButton's
        // on_pointer_enter/leave conflicts with the row's hover detection.
        let date = rect().height(Size::px(22.)).center().child(
            label()
                .text(m.date.clone())
                .color(if unread { DARK.text } else { DARK.muted })
                .font_size(12.),
        );
        let filing_action = if m.folder == ARCHIVE_FOLDER {
            rect()
                .width(Size::px(22.))
                .height(Size::px(22.))
                .corner_radius(6.)
                .center()
                .cursor(freya::winit::window::CursorIcon::Pointer)
                .on_press(move |e: Event<PressEventData>| {
                    e.stop_propagation();
                    s_unarchive.unarchive(i);
                })
                .child(icon(INBOX, 16., DARK.muted))
        } else {
            rect()
                .width(Size::px(22.))
                .height(Size::px(22.))
                .corner_radius(6.)
                .center()
                .cursor(freya::winit::window::CursorIcon::Pointer)
                .on_press(move |e: Event<PressEventData>| {
                    e.stop_propagation();
                    s_archive.archive(i);
                })
                .child(icon(ARCHIVE, 16., DARK.muted))
        };
        let trailing = if hovering() {
            rect()
                .horizontal()
                .content(Content::Flex)
                .spacing(4.)
                .child(
                    rect()
                        .width(Size::px(22.))
                        .height(Size::px(22.))
                        .corner_radius(6.)
                        .center()
                        .cursor(freya::winit::window::CursorIcon::Pointer)
                        .on_press(move |e: Event<PressEventData>| {
                            e.stop_propagation();
                            s_star.toggle_star(i);
                        })
                        .child(icon(
                            STAR,
                            16.,
                            if m.starred { DARK.accent } else { DARK.muted },
                        )),
                )
                .child(filing_action)
                .child(if m.folder != TRASH_FOLDER {
                    let is_spam = m.folder == SPAM_FOLDER;
                    rect()
                        .width(Size::px(22.))
                        .height(Size::px(22.))
                        .corner_radius(6.)
                        .center()
                        .cursor(freya::winit::window::CursorIcon::Pointer)
                        .on_press(move |e: Event<PressEventData>| {
                            e.stop_propagation();
                            if is_spam {
                                s_not_spam.mark_as_not_spam(i);
                            } else {
                                s_spam.mark_as_spam(i);
                            }
                        })
                        .child(icon(SPAM, 16., DARK.muted))
                } else {
                    rect().width(Size::px(22.))
                })
                .child(
                    rect()
                        .width(Size::px(22.))
                        .height(Size::px(22.))
                        .corner_radius(6.)
                        .center()
                        .cursor(freya::winit::window::CursorIcon::Pointer)
                        .on_press(move |e: Event<PressEventData>| {
                            e.stop_propagation();
                            if m.folder == TRASH_FOLDER {
                                s_restore.unarchive(i);
                            } else {
                                s_trash.trash(i);
                            }
                        })
                        .child(icon(
                            if m.folder == TRASH_FOLDER {
                                INBOX
                            } else {
                                TRASH
                            },
                            16.,
                            DARK.muted,
                        )),
                )
                .child(
                    rect()
                        .width(Size::px(22.))
                        .height(Size::px(22.))
                        .corner_radius(6.)
                        .center()
                        .cursor(freya::winit::window::CursorIcon::Pointer)
                        .on_press(move |e: Event<PressEventData>| {
                            e.stop_propagation();
                            s_read.toggle_read(i);
                        })
                        .child(icon(MAIL, 16., DARK.muted)),
                )
        } else {
            if m.starred {
                rect()
                    .horizontal()
                    .cross_align(Alignment::Center)
                    .spacing(4.)
                    .child(icon(STAR, 14., DARK.accent))
                    .child(date)
            } else {
                date
            }
        };

        // For Sent (folder 2) and Drafts (folder 1), show the recipient instead of the sender
        let (display_name, display_email) = if m.folder == DRAFTS || m.folder == SENT {
            (m.to.clone(), m.to_email.clone())
        } else {
            (m.from.clone(), m.from_email.clone())
        };
        let name_row = rect()
            .width(Size::fill())
            .height(Size::px(22.))
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(6.)
            .child(
                rect().width(Size::flex(1.)).child(
                    label()
                        .text(display_name.clone())
                        .color(DARK.text)
                        .font_size(15.)
                        .font_weight(weight)
                        .max_lines(1)
                        .text_overflow(freya::prelude::TextOverflow::Ellipsis),
                ),
            );
        let name_row = name_row.child(trailing);

        // The account tag lives on this line, pinned to the right edge. The top line's
        // trailing content changes width (date, star + date, hover actions), so a tag
        // placed there drifted from row to row and on hover.
        let mut email_row = rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(6.)
            .child(
                rect().width(Size::flex(1.)).child(
                    label()
                        .text(display_email.clone())
                        .color(DARK.muted)
                        .font_size(12.)
                        .max_lines(1)
                        .text_overflow(freya::prelude::TextOverflow::Ellipsis),
                ),
            );
        if unified {
            email_row = email_row.child(
                label()
                    .text(account.name.clone())
                    .color(account.color)
                    .font_size(11.)
                    .max_lines(1),
            );
        }

        let top = rect()
            .width(Size::fill())
            .spacing(0.)
            .child(name_row)
            .child(email_row);

        let mut label_badges = rect().horizontal().content(Content::fit()).spacing(4.);
        for custom_label in &labels {
            label_badges = label_badges.child(
                rect()
                    .padding((2., 6., 2., 6.))
                    .corner_radius(6.)
                    .background(Color::from_rgb(
                        custom_label.color.0,
                        custom_label.color.1,
                        custom_label.color.2,
                    ))
                    .child(
                        label()
                            .text(custom_label.name.clone())
                            .color(DARK.text)
                            .font_size(10.)
                            .max_lines(1),
                    ),
            );
        }
        let subject_row = rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(4.)
            .child(
                rect().width(Size::flex(1.)).child(
                    label()
                        .text(m.subject.clone())
                        .color(DARK.text)
                        .font_weight(weight)
                        .max_lines(1)
                        .text_overflow(freya::prelude::TextOverflow::Ellipsis),
                ),
            )
            .maybe_child((!labels.is_empty()).then_some(label_badges));

        let row = rect()
            .width(Size::fill())
            .height(Size::fill())
            .padding((6., 10., 6., 8.))
            .corner_radius(10.)
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(10.);
        let row = match bg {
            Some(c) => row.background(c),
            None => row,
        };
        row.on_pointer_enter(move |_| hovering.set(true))
            .on_pointer_leave(move |_| hovering.set(false))
            .on_secondary_down(move |_| {
                let selected_indices = {
                    let mut bulk_selected_state = state.bulk_selected.clone();
                    let mut bulk_selected = bulk_selected_state.write();
                    if !bulk_selected.contains(&i) {
                        bulk_selected.clear();
                        bulk_selected.insert(i);
                    }
                    let mut indices = bulk_selected.iter().copied().collect::<Vec<_>>();
                    indices.sort_unstable();
                    indices
                };
                ContextMenu::open_from_down(mail_context_menu(state, selected_indices));
            })
            .on_press(move |_e: Event<PressEventData>| {
                if m.folder == DRAFTS {
                    let mut s_compose = state.clone();
                    s_compose.draft_mail.set(Some((m.account, m.folder, m.uid)));
                    s_compose.draft_pin.set(None);
                    s_compose.set_view(crate::state::View::Compose);
                } else {
                    s_select.select(i);
                }
            })
            .child(
                // Fixed-width gutter so rows line up whether read or not.
                rect()
                    .width(Size::px(8.))
                    .child(if unread {
                        dot(8., DARK.accent)
                    } else {
                        rect().width(Size::px(8.)).height(Size::px(8.))
                    }),
            )
            .child(
                rect()
                    .width(Size::px(36.))
                    .height(Size::px(36.))
                    .corner_radius(18.)
                    .background(if bulk_selected {
                        DARK.accent
                    } else if avatar_hovered {
                        DARK.hover
                    } else {
                        account.color
                    })
                    .center()
                    .cursor(freya::winit::window::CursorIcon::Pointer)
                    .on_pointer_enter(move |_| avatar_hovering.set(true))
                    .on_pointer_leave(move |_| avatar_hovering.set(false))
                    .on_press(move |e: Event<PressEventData>| {
                        e.stop_propagation();
                        s_bulk_select.toggle_bulk_selection(i);
                    })
                    .maybe_child((bulk_selected || avatar_hovered).then(|| {
                        icon(
                            CHECK,
                            20.,
                            if bulk_selected {
                                DARK.accent_text
                            } else {
                                DARK.accent
                            },
                        )
                    }))
                    .maybe_child((!bulk_selected && !avatar_hovered).then(|| ProfileAvatar {
                        name: display_name,
                        email: first_email_address(&display_email).to_string(),
                        color: account.color,
                        size: 36.,
                        state,
                    })),
            )
            .child(
                rect()
                    .width(Size::flex(1.))
                    .spacing(1.)
                    .main_align(Alignment::Center)
                    .child(top)
                    .child(subject_row)
                    .child(
                        label()
                            .text(m.preview.clone())
                            .color(DARK.muted)
                            .font_size(12.)
                            .max_lines(1)
                            .text_overflow(freya::prelude::TextOverflow::Ellipsis),
                    ),
            )
    }
}

fn pointer_menu_button(button: MenuButton) -> impl IntoElement {
    rect()
        .cursor(freya::winit::window::CursorIcon::Pointer)
        .width(Size::fill_minimum())
        .content(Content::fit())
        .child(button)
}

fn mail_context_menu(state: AppState, indices: Vec<usize>) -> Menu {
    let (target_starred, target_archived, target_trashed, target_spam, target_read) = {
        let store = state.store.read();
        let mails = indices
            .iter()
            .filter_map(|index| store.mails.get(*index))
            .collect::<Vec<_>>();
        (
            bulk_toggle_target(mails.iter().map(|mail| mail.starred)),
            bulk_toggle_target(mails.iter().map(|mail| mail.folder == ARCHIVE_FOLDER)),
            bulk_toggle_target(mails.iter().map(|mail| mail.folder == TRASH_FOLDER)),
            bulk_toggle_target(mails.iter().map(|mail| mail.folder == SPAM_FOLDER)),
            bulk_toggle_target(mails.iter().map(|mail| !mail.unread)),
        )
    };

    let mut s_star = state;
    let star_indices = indices.clone();
    let mut s_archive = state;
    let archive_indices = indices.clone();
    let mut s_trash = state;
    let trash_indices = indices.clone();
    let mut s_spam = state;
    let spam_indices = indices.clone();
    let mut s_read = state;

    let item_theme = MenuItemThemePartial::new()
        .background(DARK.panel)
        .hover_background(DARK.hover)
        .select_background(DARK.selected)
        .border_fill(DARK.panel)
        .focus_border_fill(DARK.accent)
        .corner_radius(6.)
        .color(DARK.text)
        .select_color(DARK.text);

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
                .on_press(move |_| s_star.bulk_toggle_star(&star_indices))
                .child(if target_starred { "Star" } else { "Unstar" }),
        ))
        .child(pointer_menu_button(
            MenuButton::new()
                .theme(item_theme.clone())
                .on_press(move |_| s_archive.bulk_archive(&archive_indices))
                .child(if target_archived {
                    "Archive"
                } else {
                    "Unarchive"
                }),
        ))
        .child(pointer_menu_button(
            MenuButton::new()
                .theme(item_theme.clone())
                .on_press(move |_| s_trash.bulk_toggle_trash(&trash_indices))
                .child(if target_trashed {
                    "Delete"
                } else {
                    "Move to inbox"
                }),
        ))
        .child(pointer_menu_button(
            MenuButton::new()
                .theme(item_theme.clone())
                .on_press(move |_| s_spam.bulk_spam(&spam_indices))
                .child(if target_spam {
                    "Move to spam"
                } else {
                    "Not spam"
                }),
        ))
        .child(pointer_menu_button(
            MenuButton::new()
                .theme(item_theme)
                .on_press(move |_| s_read.bulk_set_unread(&indices, !target_read))
                .child(if target_read {
                    "Mark as read"
                } else {
                    "Mark as unread"
                }),
        ))
}

fn bulk_read_action(unread_states: impl IntoIterator<Item = bool>) -> (&'static str, bool) {
    let mark_as_unread = !unread_states.into_iter().any(|unread| unread);
    (
        if mark_as_unread {
            "Mark unread"
        } else {
            "Mark read"
        },
        mark_as_unread,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        EMAILS_PER_PAGE, SearchProgress, bulk_read_action, clamped_page, first_email_address,
        page_count, page_label, page_rows,
    };

    #[test]
    fn a_page_holds_twenty_five_messages() {
        assert_eq!(EMAILS_PER_PAGE, 25);
        let messages = (0..60).collect::<Vec<_>>();
        assert_eq!(page_rows(&messages, 0), (0..25).collect::<Vec<_>>());
        assert_eq!(page_rows(&messages, 1), (25..50).collect::<Vec<_>>());
        assert_eq!(page_rows(&messages, 2), (50..60).collect::<Vec<_>>());
        assert!(page_rows(&messages, 3).is_empty());
    }

    #[test]
    fn page_counts_round_up_and_never_drop_below_one() {
        assert_eq!(page_count(0), 1);
        assert_eq!(page_count(25), 1);
        assert_eq!(page_count(26), 2);
        assert_eq!(page_count(50_000), 2000);
    }

    #[test]
    fn the_page_is_clamped_when_the_list_shrinks() {
        assert_eq!(clamped_page(60, 2), 2);
        assert_eq!(clamped_page(50, 2), 1);
        assert_eq!(clamped_page(0, 5), 0);
    }

    #[test]
    fn page_label_marks_unfinished_searches() {
        assert_eq!(page_label(0, 60, false), "Page 1 of 3");
        assert_eq!(page_label(1, 60, true), "Page 2 of 3+");
    }

    #[test]
    fn search_batches_append_results_for_the_same_query() {
        let mut progress = SearchProgress {
            query: "invoice".to_string(),
            ..SearchProgress::default()
        };

        progress.append_matches([2, 4]);
        progress.append_matches([7]);

        assert_eq!(progress.query, "invoice");
        assert_eq!(progress.results, vec![2, 4, 7]);
    }

    #[test]
    fn avatar_uses_only_the_first_recipient_email() {
        assert_eq!(
            first_email_address("alice@example.test, bob@example.test"),
            "alice@example.test"
        );
        assert_eq!(
            first_email_address(" alice@example.test "),
            "alice@example.test"
        );
        assert_eq!(first_email_address(""), "");
    }

    #[test]
    fn bulk_read_action_targets_the_opposite_read_state() {
        assert_eq!(bulk_read_action([false, false]), ("Mark unread", true));
        assert_eq!(bulk_read_action([true, false]), ("Mark read", false));
    }
}
