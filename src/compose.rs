use std::path::{Path, PathBuf};

use freya::prelude::*;
use freya::text_edit::{
    EditableConfig, EditableEvent, EditorLine, TextEditor, UseEditable, use_editable,
};
use freya_components::input::InputColorsThemePartial;

use crate::{
    html_viewer::SecureHtmlViewer,
    icons::{
        BOLD, CHECK, CHEVRON_DOWN, CHEVRON_LEFT, CLOSE, CODE, DISK, HEADING_1, HEADING_2,
        HEADING_3, HEADING_4, HEADING_5, HEADING_6, IMAGE, ITALIC, LINK, LIST, LIST_ORDERED,
        PAPERCLIP, QUOTE, SEND, STRIKETHROUGH, UNDERLINE,
    },
    mail::formatting::{
        append_header, clean_header_value, encode_mime_parameter, encode_unstructured_header,
        format_address_list, format_mailbox_header, generate_mime_boundary, image_content_type,
        image_extension_for_content_type, quoted_printable_encode,
    },
    model::NoticeSeverity,
    state::{AppState, ComposePre},
    theme::DARK,
    widgets::{IconButton, divider, icon},
};

/// Threading headers extracted from ComposePre before it's consumed.
#[derive(Clone, Default)]
struct ComposePreThreading {
    original_message_id: String,
    original_in_reply_to: String,
    original_references: String,
}

/// A globally unique Message-ID (without angle brackets) in the sender's domain
/// (RFC 5322 §3.6.4). Generated here, not at the SMTP layer, so the copy saved to Sent
/// carries the same id as the message that was actually delivered.
fn generate_message_id(from_addr: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let domain = from_addr
        .rsplit('@')
        .next()
        .map(str::trim)
        .filter(|d| !d.is_empty() && !d.contains(char::is_whitespace) && from_addr.contains('@'))
        .unwrap_or("localhost.localdomain");
    format!(
        "{:x}.{:x}.{:x}@{}",
        nanos,
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        domain
    )
}

/// The References header value for a reply (RFC 5322 §3.6.4): the parent's ancestors followed
/// by the parent itself. Very long chains keep the first id and the most recent ones, so the
/// header stays far below the 998-character line limit.
fn build_references(ancestors: &str, parent_id: &str) -> String {
    let mut ids: Vec<String> = Vec::new();
    for id in ancestors
        .split_whitespace()
        .chain(std::iter::once(parent_id))
    {
        let id = id.trim_matches(|c| c == '<' || c == '>');
        if id.is_empty() || ids.iter().any(|x| x == id) {
            continue;
        }
        ids.push(id.to_string());
    }
    const MAX_IDS: usize = 20;
    if ids.len() > MAX_IDS {
        let tail = ids.split_off(ids.len() - (MAX_IDS - 1));
        ids.truncate(1);
        ids.extend(tail);
    }
    ids.iter()
        .map(|i| format!("<{i}>"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first embedded image whose file can no longer be read (moved, deleted, temp file
/// cleaned up). Sending or saving without it would silently drop it from the message.
fn missing_image(images: &[(char, String)]) -> Option<String> {
    images
        .iter()
        .find(|(_, path)| std::fs::File::open(path).is_err())
        .map(|(_, path)| {
            std::path::Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(path.as_str())
                .to_string()
        })
}

#[derive(Clone, PartialEq)]
struct ComposeAttachment {
    name: String,
    content_type: String,
    data: Vec<u8>,
}

fn compose_attachment_from_path(path: &Path) -> Result<ComposeAttachment, std::io::Error> {
    let data = std::fs::read(path)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "attachment".to_string());
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let content_type = match extension.as_str() {
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => image_content_type(&extension),
    };
    Ok(ComposeAttachment {
        name,
        content_type: content_type.to_string(),
        data,
    })
}

fn build_raw_message(
    from_header: &str,
    from_email: &str,
    to: &str,
    cc: &str,
    bcc: &str,
    subject: &str,
    body: &str,
    formats: &[FormatFlags],
    links: &[String],
    images: &[(char, String)],
    attachments: &[ComposeAttachment],
    forwarded_html: Option<&str>,
    forwarded_plain: Option<&str>,
    threading: Option<&ComposePreThreading>,
    include_message_id: bool,
) -> String {
    let mut html_body = build_html_body_with_images(body, formats, links, images);
    let mut plain_body = body
        .chars()
        .filter(|character| !is_placeholder(*character))
        .collect::<String>();

    if let Some(forwarded_html) = forwarded_html {
        if !html_body.is_empty() {
            html_body.push_str(forwarded_html);
        } else {
            html_body = forwarded_html.to_string();
        }
    }
    if let Some(forwarded_plain) = forwarded_plain {
        if !plain_body.is_empty() {
            plain_body.push('\n');
        }
        plain_body.push_str(forwarded_plain);
    }

    let boundary = generate_mime_boundary("alt");
    let boundary_related = generate_mime_boundary("related");
    let boundary_mixed = generate_mime_boundary("mixed");
    let mut raw = String::new();
    if !from_header.is_empty() {
        append_header(&mut raw, "From", from_header);
    }
    let to_header = format_address_list(to).unwrap_or_else(|_| clean_header_value(to));
    append_header(&mut raw, "To", &to_header);
    if !cc.is_empty() {
        let cc_header = format_address_list(cc).unwrap_or_else(|_| clean_header_value(cc));
        append_header(&mut raw, "Cc", &cc_header);
    }
    if !bcc.is_empty() {
        let bcc_header = format_address_list(bcc).unwrap_or_else(|_| clean_header_value(bcc));
        append_header(&mut raw, "Bcc", &bcc_header);
    }
    append_header(&mut raw, "Subject", &encode_unstructured_header(subject));
    append_header(
        &mut raw,
        "Date",
        &chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S +0000")
            .to_string(),
    );
    if include_message_id {
        append_header(
            &mut raw,
            "Message-ID",
            &format!("<{}>", generate_message_id(from_email)),
        );
    }
    if let Some(threading) = threading {
        if !threading.original_message_id.is_empty() {
            append_header(
                &mut raw,
                "In-Reply-To",
                &format!("<{}>", threading.original_message_id),
            );
            let ancestors = if threading.original_references.is_empty() {
                threading.original_in_reply_to.as_str()
            } else {
                threading.original_references.as_str()
            };
            append_header(
                &mut raw,
                "References",
                &build_references(ancestors, &threading.original_message_id),
            );
        }
    }
    append_header(&mut raw, "MIME-Version", "1.0");

    let has_images = !images.is_empty();
    let has_attachments = !attachments.is_empty();
    let root_content_type = if has_attachments {
        format!("multipart/mixed; boundary=\"{boundary_mixed}\"")
    } else {
        format!("multipart/alternative; boundary=\"{boundary}\"")
    };
    append_header(&mut raw, "Content-Type", &root_content_type);
    raw.push_str("\r\n");

    if has_attachments {
        raw.push_str(&format!("--{boundary_mixed}\r\n"));
        append_header(
            &mut raw,
            "Content-Type",
            &format!("multipart/alternative; boundary=\"{boundary}\""),
        );
        raw.push_str("\r\n");
    }

    raw.push_str(&format!("--{boundary}\r\n"));
    append_header(&mut raw, "Content-Type", "text/plain; charset=UTF-8");
    append_header(&mut raw, "Content-Transfer-Encoding", "quoted-printable");
    raw.push_str("\r\n");
    raw.push_str(&quoted_printable_encode(&plain_body));
    raw.push_str("\r\n");

    if has_images {
        raw.push_str(&format!("--{boundary}\r\n"));
        append_header(
            &mut raw,
            "Content-Type",
            &format!("multipart/related; type=\"text/html\"; boundary=\"{boundary_related}\""),
        );
        raw.push_str("\r\n");
        raw.push_str(&format!("--{boundary_related}\r\n"));
        append_header(&mut raw, "Content-Type", "text/html; charset=UTF-8");
        append_header(&mut raw, "Content-Transfer-Encoding", "quoted-printable");
        raw.push_str("\r\n");
        raw.push_str(&quoted_printable_encode(&html_body));
        raw.push_str("\r\n");

        for (character, path) in images {
            let Ok(data) = std::fs::read(path) else {
                continue;
            };
            let path = Path::new(path);
            let extension = path
                .extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or("");
            let content_type = image_content_type(extension);
            let image_id = format!("img_{}@photonmail", u32::from(*character));
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("image");
            let filename = encode_mime_parameter(&clean_header_value(filename));
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
            raw.push_str(&format!("--{boundary_related}\r\n"));
            append_header(
                &mut raw,
                "Content-Type",
                &format!("{content_type}; name*=UTF-8''{filename}"),
            );
            append_header(&mut raw, "Content-Transfer-Encoding", "base64");
            append_header(&mut raw, "Content-ID", &format!("<{image_id}>"));
            append_header(
                &mut raw,
                "Content-Disposition",
                &format!("inline; filename*=UTF-8''{filename}"),
            );
            raw.push_str("\r\n");
            for chunk in encoded.as_bytes().chunks(76) {
                raw.push_str(std::str::from_utf8(chunk).unwrap_or(""));
                raw.push_str("\r\n");
            }
        }
        raw.push_str(&format!("--{boundary_related}--\r\n"));
    } else {
        raw.push_str(&format!("--{boundary}\r\n"));
        append_header(&mut raw, "Content-Type", "text/html; charset=UTF-8");
        append_header(&mut raw, "Content-Transfer-Encoding", "quoted-printable");
        raw.push_str("\r\n");
        raw.push_str(&quoted_printable_encode(&html_body));
        raw.push_str("\r\n");
    }

    raw.push_str(&format!("--{boundary}--\r\n"));
    for attachment in attachments {
        let filename = encode_mime_parameter(&clean_header_value(&attachment.name));
        let content_type = clean_header_value(&attachment.content_type);
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&attachment.data);
        if has_attachments {
            raw.push_str(&format!("--{boundary_mixed}\r\n"));
        }
        append_header(
            &mut raw,
            "Content-Type",
            &format!("{content_type}; name*=UTF-8''{filename}"),
        );
        append_header(&mut raw, "Content-Transfer-Encoding", "base64");
        append_header(
            &mut raw,
            "Content-Disposition",
            &format!("attachment; filename*=UTF-8''{filename}"),
        );
        raw.push_str("\r\n");
        for chunk in encoded.as_bytes().chunks(76) {
            raw.push_str(std::str::from_utf8(chunk).unwrap_or(""));
            raw.push_str("\r\n");
        }
        if attachment.data.is_empty() {
            raw.push_str("\r\n");
        }
    }
    if has_attachments {
        raw.push_str(&format!("--{boundary_mixed}--\r\n"));
    }
    raw
}

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp"];

/// Format flags for a single character.
/// `link` is an index into the links table (keeps this type `Copy`).
#[derive(Clone, Copy, PartialEq, Default)]
struct FormatFlags {
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    code: bool,
    link: Option<usize>,
}

#[derive(Clone, Copy)]
enum Style {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Code,
}

#[derive(Clone, Copy, PartialEq)]
enum ListKind {
    Unordered,
    Ordered,
}

#[derive(Clone, Copy, PartialEq)]
enum BlockKind {
    List(ListKind),
    Quote,
    Heading(u8),
}

impl Style {
    fn get(self, f: &FormatFlags) -> bool {
        match self {
            Style::Bold => f.bold,
            Style::Italic => f.italic,
            Style::Underline => f.underline,
            Style::Strikethrough => f.strikethrough,
            Style::Code => f.code,
        }
    }
    fn set(self, f: &mut FormatFlags, v: bool) {
        match self {
            Style::Bold => f.bold = v,
            Style::Italic => f.italic = v,
            Style::Underline => f.underline = v,
            Style::Strikethrough => f.strikethrough = v,
            Style::Code => f.code = v,
        }
    }
}

/// Images are stored in the text as one private-use character each.
fn is_placeholder(c: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&c)
}

/// A draft body converted for the editor: text plus per-character formatting.
#[derive(Clone, Default)]
struct DraftBody {
    text: String,
    formats: Vec<FormatFlags>,
    links: Vec<String>,
    /// Images: placeholder character -> file path (or cid: reference for drafts from server)
    images: Vec<(char, String)>,
}

type LineMouse = (usize, ParagraphHolder, Event<MouseEventData>);

#[derive(PartialEq)]
pub struct ComposePane {
    pub state: AppState,
    /// The key the parent mounted this pane with (used to pin it across draft saves).
    pub compose_key: String,
}

impl Component for ComposePane {
    fn render(&self) -> impl IntoElement {
        let mut state = self.state.clone();

        // Check for pre-filled compose data (Reply/Reply All/Forward).
        // If present, consume it immediately so it doesn't persist across compose sessions.
        let compose_pre: Option<ComposePre> = {
            let mut pre = state.compose_pre.write();
            pre.take()
        };

        // Extract threading headers early so the send closure can use them.
        // These are needed for In-Reply-To and References headers when replying.
        let threading = compose_pre.as_ref().map(|p| ComposePreThreading {
            original_message_id: p.original_message_id.clone(),
            original_in_reply_to: p.original_in_reply_to.clone(),
            original_references: p.original_references.clone(),
        });

        // Supplemental HTML content persists after compose_pre is consumed and is appended on send.
        let mut forwarded_html_body: State<Option<String>> =
            use_state(|| compose_pre.as_ref().and_then(|p| p.html_body.clone()));
        // Plain-text version of supplemental content for the text/plain MIME part.
        let mut forwarded_plain_body: State<Option<String>> =
            use_state(|| compose_pre.as_ref().and_then(|p| p.forwarded_plain.clone()));
        let mut quote_toggle_idx: State<Option<usize>> =
            use_state(|| compose_pre.as_ref().and_then(|p| p.quote_toggle_idx));

        // Pre-fill from draft if editing an existing draft.
        // We read the draft info from the store using (account, folder, uid).
        // Since the UID may change after saving (old draft deleted, new one appended),
        // we also check the tombstoned entries in case the UID hasn't been updated yet.
        let draft_info = *state.draft_mail.read();
        let (
            draft_to,
            draft_cc,
            draft_bcc,
            draft_subject,
            draft_body,
            _draft_uid,
            needs_fetch,
            draft_fwd_html,
            draft_fwd_plain,
            draft_quote_toggle_idx,
        ) = {
            // Reply/Forward pre-fill takes priority over draft editing.
            if let Some(pre) = &compose_pre {
                // Supplemental HTML content renders in a preview below the editable body.
                let body_text = if pre.html_body.is_some() {
                    String::new()
                } else {
                    pre.body.clone()
                };
                let body = DraftBody {
                    formats: body_text.chars().map(|_| FormatFlags::default()).collect(),
                    text: body_text,
                    links: Vec::new(),
                    images: Vec::new(),
                };
                (
                    pre.to.clone(),
                    pre.cc.clone(),
                    String::new(),
                    pre.subject.clone(),
                    body,
                    0u32,
                    None,
                    None,
                    None,
                    None,
                )
            } else if let Some((account, folder, uid)) = draft_info {
                let store = state.store.read();
                let mail_opt = store.mails.iter().enumerate().find(|(_, m)| {
                    m.account == account && m.folder == folder && m.uid == uid && !m.removed
                });
                if let Some((_, m)) = mail_opt {
                    let (body_text, draft_forwarded_html, draft_quote_idx) = match &m.body {
                        crate::model::BodyState::Loaded {
                            text, content_type, ..
                        } => {
                            if *content_type == crate::data::MailContentType::Html {
                                // Split reply and forward supplements from the editable content.
                                if let Some((user_html, fwd_html, quote_idx)) =
                                    split_draft_forwarded_html(text)
                                {
                                    let user_body = html_to_editor(&user_html, &m.attachments);
                                    (user_body, Some(fwd_html), quote_idx)
                                } else {
                                    (html_to_editor(text, &m.attachments), None, None)
                                }
                            } else {
                                let t = text.to_string();
                                (
                                    DraftBody {
                                        formats: t
                                            .chars()
                                            .map(|_| FormatFlags::default())
                                            .collect(),
                                        text: t,
                                        links: Vec::new(),
                                        images: Vec::new(),
                                    },
                                    None,
                                    None,
                                )
                            }
                        }
                        _ => (DraftBody::default(), None, None),
                    };
                    let body_loaded = matches!(m.body, crate::model::BodyState::Loaded { .. });
                    let needs_fetch = !body_loaded && uid != 0;
                    let fetch_info = if needs_fetch {
                        Some((account, folder, uid))
                    } else {
                        None
                    };
                    // Collect draft forwarded HTML info to apply after use_state initialization.
                    let draft_fwd_plain =
                        if let crate::model::BodyState::Loaded {
                            text, content_type, ..
                        } = &m.body
                        {
                            if *content_type == crate::data::MailContentType::PlainText {
                                Some(text.to_string())
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                    (
                        m.to_email.clone(),
                        m.cc_email.clone(),
                        m.bcc_email.clone(),
                        m.subject.clone(),
                        body_text,
                        uid,
                        fetch_info,
                        draft_forwarded_html,
                        draft_fwd_plain,
                        draft_quote_idx,
                    )
                } else {
                    // Mail not found in store (e.g. UID changed after save, or not synced yet).
                    // Try to find a tombstoned entry with the same UID to get the header info.
                    let tombstoned_opt = store.mails.iter().enumerate().find(|(_, m)| {
                        m.account == account && m.folder == folder && m.uid == uid && m.removed
                    });
                    if let Some((_, m)) = tombstoned_opt {
                        (
                            m.to_email.clone(),
                            String::new(),
                            String::new(),
                            m.subject.clone(),
                            DraftBody::default(),
                            uid,
                            None,
                            None,
                            None,
                            None,
                        )
                    } else {
                        (
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                            DraftBody::default(),
                            uid,
                            if uid != 0 {
                                Some((account, folder, uid))
                            } else {
                                None
                            },
                            None,
                            None,
                            None,
                        )
                    }
                }
            } else {
                (
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    DraftBody::default(),
                    0u32,
                    None,
                    None,
                    None,
                    None,
                )
            }
        };

        // If we used compose_pre, clear draft_mail so this is a new message, not a draft edit.
        if compose_pre.is_some() {
            state.draft_mail.set(None);
        }

        // Apply draft supplemental HTML to State if compose_pre didn't already set it.
        if draft_fwd_html.is_some() {
            let mut fwd = forwarded_html_body.write();
            if fwd.is_none() {
                *fwd = draft_fwd_html;
            }
        }
        if draft_fwd_plain.is_some() {
            let mut fwd = forwarded_plain_body.write();
            if fwd.is_none() {
                *fwd = draft_fwd_plain;
            }
        }
        if draft_quote_toggle_idx.is_some() {
            quote_toggle_idx.set(draft_quote_toggle_idx);
        }
        if draft_quote_toggle_idx.is_some() && forwarded_plain_body.read().is_none() {
            if let Some(html) = forwarded_html_body.read().as_deref() {
                forwarded_plain_body.set(Some(reply_quote_html_to_plain(html)));
            }
        }

        // Trigger body fetch only once, using a use_state guard to avoid re-sending.
        let mut fetch_guard = use_state(|| None::<(usize, usize, u32)>);
        if let Some((account, folder, uid)) = needs_fetch {
            let already_fetched = fetch_guard
                .read()
                .is_some_and(|(a, f, u)| a == account && f == folder && u == uid);
            if !already_fetched {
                fetch_guard.set(Some((account, folder, uid)));
                state.send(account, crate::mail::WorkerCmd::FetchBody { folder, uid });
            }
        } else {
            fetch_guard.set(None);
        }

        let show_cc = use_state(|| !draft_cc.is_empty());
        let show_bcc = use_state(|| !draft_bcc.is_empty());

        // Account selector: which account to send from.
        // Priority: reply/forward from_account > draft's account > currently selected account > first account.
        let selected_account: State<usize> = use_state(|| {
            // Reply/Forward pre-fill takes priority for the from account.
            if let Some(pre) = &compose_pre {
                let store = state.store.read();
                if store.accounts.is_empty() {
                    0
                } else {
                    pre.from_account.min(store.accounts.len() - 1)
                }
            } else if let Some((account, _, _)) = draft_info {
                account
            } else {
                let store = state.store.read();
                if store.accounts.is_empty() {
                    0
                } else {
                    // Use the currently selected account, or fall back to the first
                    (*state.account.read())
                        .unwrap_or(0)
                        .min(store.accounts.len() - 1)
                }
            }
        });
        let show_account_menu = use_state(|| false);

        let is_new_message = draft_info.is_none() && compose_pre.is_none();
        let initial_signature = if is_new_message {
            let account_id = state
                .store
                .read()
                .accounts
                .get(*selected_account.read())
                .map(|account| account.id.clone());
            let signature = account_id.map_or_else(String::new, |account_id| {
                state
                    .settings
                    .read()
                    .email_signature(&account_id)
                    .to_string()
            });
            signature
        } else {
            String::new()
        };
        let initial_body = if is_new_message {
            append_email_signature(draft_body.clone(), &initial_signature)
        } else {
            draft_body.clone()
        };
        let active_signature = use_state(|| initial_signature.clone());

        // One editor for the whole message. Images are placeholder characters in its text.
        let mut editable = use_editable(|| initial_body.text.clone(), EditableConfig::new);
        let a11y_id = use_a11y();
        let editor_focus = use_focus(a11y_id);
        let editor_is_focused = editor_focus.read().is_focused();
        let (cursor_blink_timeout, cursor_color) =
            use_cursor_blink(editor_is_focused, DARK.accent.into());
        // One entry per character of the text.
        let formats: State<Vec<FormatFlags>> = use_state(|| {
            let mut f = initial_body.formats.clone();
            f.resize(initial_body.text.chars().count(), FormatFlags::default());
            f
        });

        let to = use_state(|| draft_to.clone());
        let cc = use_state(|| draft_cc.clone());
        let bcc = use_state(|| draft_bcc.clone());
        let subject = use_state(|| draft_subject.clone());

        // Format applied to newly typed text.
        let cursor_format = use_state(|| FormatFlags::default());

        // Links: URLs referenced by FormatFlags::link.
        let links = use_state(|| initial_body.links.clone());
        let show_link_bar = use_state(|| false);
        let link_url = use_state(|| String::new());

        // Images: placeholder character -> file path (or cid: reference for drafts from server).
        let images = use_state(|| initial_body.images.clone());
        let next_img = use_state(|| {
            // Start after the highest placeholder char used in draft images
            let max_char = draft_body
                .images
                .iter()
                .map(|(c, _)| *c as u32)
                .max()
                .unwrap_or(0);
            if max_char > 0 {
                (max_char - 0xE000) + 1
            } else {
                0
            }
        });
        let mut attachments: State<Vec<ComposeAttachment>> = use_state(Vec::new);
        let mut attachments_initialized =
            use_state(|| draft_info.is_none() || compose_pre.is_some());
        if let Some((account, folder, uid)) = draft_info
            && !*attachments_initialized.read()
        {
            let draft_attachments = {
                let store = state.store.read();
                store
                    .mails
                    .iter()
                    .find(|mail| {
                        mail.account == account
                            && mail.folder == folder
                            && mail.uid == uid
                            && !mail.removed
                    })
                    .and_then(|mail| {
                        matches!(mail.body, crate::model::BodyState::Loaded { .. }).then(|| {
                            mail.attachments
                                .iter()
                                .filter(|attachment| attachment.content_id.is_none())
                                .filter_map(|attachment| {
                                    Some(ComposeAttachment {
                                        name: attachment.name.clone(),
                                        content_type: attachment.content_type.clone(),
                                        data: attachment.data.clone()?,
                                    })
                                })
                                .collect::<Vec<_>>()
                        })
                    })
            };
            if let Some(draft_attachments) = draft_attachments {
                attachments.set(draft_attachments);
                attachments_initialized.set(true);
            }
        }

        let close_on_press: EventHandler<Event<PressEventData>> = {
            let mut s = state.clone();
            EventHandler::new(move |_| {
                s.draft_mail.set(None);
                s.draft_pin.set(None);
                s.compose_pre.set(None);
                s.set_view(crate::state::View::Mail);
            })
        };

        let send_on_press: EventHandler<Event<PressEventData>> = {
            let s = state.clone();
            let to = to.clone();
            let cc = cc.clone();
            let bcc = bcc.clone();
            let subject = subject.clone();
            let editable = editable.clone();
            let formats = formats.clone();
            let links = links.clone();
            let images = images.clone();
            let attachments = attachments.clone();
            let selected_account = selected_account.clone();
            let threading = threading.clone();
            let forwarded_html = forwarded_html_body.clone();
            let forwarded_plain = forwarded_plain_body.clone();
            EventHandler::new(move |_| {
                let mut s = s.clone();
                let to_val = to.read().trim().to_string();
                if to_val.is_empty() {
                    // No recipient — don't send
                    return;
                }
                let cc_val = cc.read().trim().to_string();
                let bcc_val = bcc.read().trim().to_string();
                let subject_val = subject.read().clone();
                let body_val = editable.editor().read().to_string();
                let all_formats = formats.read().clone();
                let all_links = links.read().clone();
                let all_images = images.read().clone();
                let all_attachments = attachments.read().clone();
                if let Some(name) = missing_image(&all_images) {
                    s.store.write().set_notice(
                        format!("Couldn't read the image \"{name}\" (moved or deleted?). Remove it from the message and try again."),
                        NoticeSeverity::Error,
                    );
                    return;
                }
                let account = *selected_account.read();
                let forwarded_html_val = forwarded_html.read().clone();
                let forwarded_plain_val = forwarded_plain.read().clone();

                // Look up the sender's address and name from the selected account
                let (from_addr, from_email) = {
                    let store = s.store.read();
                    store
                        .accounts
                        .get(account)
                        .map(|a| {
                            (
                                format_mailbox_header(
                                    (!a.sender_name.is_empty()).then_some(a.sender_name.as_str()),
                                    &a.addr,
                                ),
                                a.addr.clone(),
                            )
                        })
                        .unwrap_or_default()
                };

                // The outgoing message gets a Message-ID that is shared with its Sent copy.
                let raw = build_raw_message(
                    &from_addr,
                    &from_email,
                    &to_val,
                    &cc_val,
                    &bcc_val,
                    &subject_val,
                    &body_val,
                    &all_formats,
                    &all_links,
                    &all_images,
                    &all_attachments,
                    forwarded_html_val.as_deref(),
                    forwarded_plain_val.as_deref(),
                    threading.as_ref(),
                    true,
                );

                // Keep the source draft until the undo window expires. Undo updates that draft
                // with the current message contents instead of losing the edit.
                let (same_account_draft, other_account_draft) = match *s.draft_mail.peek() {
                    Some((da, _, uid)) if uid != 0 && da == account => (Some(uid), None),
                    Some((da, _, uid)) if uid != 0 => (None, Some((da, uid))),
                    _ => (None, None),
                };
                s.queue_send_email(account, raw, same_account_draft, other_account_draft);

                // Close the compose window
                s.draft_mail.set(None);
                s.draft_pin.set(None);
                s.compose_pre.set(None);
                s.set_view(crate::state::View::Mail);
            })
        };

        let save_draft_on_press: EventHandler<Event<PressEventData>> = {
            let s = state.clone();
            let to = to.clone();
            let cc = cc.clone();
            let bcc = bcc.clone();
            let subject = subject.clone();
            let editable = editable.clone();
            let formats = formats.clone();
            let links = links.clone();
            let images = images.clone();
            let attachments = attachments.clone();
            let compose_key = self.compose_key.clone();
            let selected_account = selected_account.clone();
            let threading = threading.clone();
            let forwarded_html = forwarded_html_body.clone();
            let forwarded_plain = forwarded_plain_body.clone();
            EventHandler::new(move |_| {
                let mut s = s.clone();
                // Keep this pane mounted when the server hands back the saved draft's new UID.
                s.draft_pin.set(Some((compose_key.clone(), None)));
                let to_val = to.read().clone();
                let cc_val = cc.read().clone();
                let bcc_val = bcc.read().clone();
                let subject_val = subject.read().clone();
                let body_val = editable.editor().read().to_string();
                let all_formats = formats.read().clone();
                let all_links = links.read().clone();
                let all_images = images.read().clone();
                let all_attachments = attachments.read().clone();
                if let Some(name) = missing_image(&all_images) {
                    s.store.write().set_notice(
                        format!("Couldn't read the image \"{name}\" (moved or deleted?). Remove it from the message and try again."),
                        NoticeSeverity::Error,
                    );
                    return;
                }
                let account = *selected_account.read();
                let forwarded_html_val = forwarded_html.read().clone();
                let forwarded_plain_val = forwarded_plain.read().clone();

                // Look up the sender's address and name from the selected account
                let (from_addr, from_email) = {
                    let store = s.store.read();
                    store
                        .accounts
                        .get(account)
                        .map(|a| {
                            (
                                format_mailbox_header(
                                    (!a.sender_name.is_empty()).then_some(a.sender_name.as_str()),
                                    &a.addr,
                                ),
                                a.addr.clone(),
                            )
                        })
                        .unwrap_or_default()
                };

                let raw = build_raw_message(
                    &from_addr,
                    &from_email,
                    &to_val,
                    &cc_val,
                    &bcc_val,
                    &subject_val,
                    &body_val,
                    &all_formats,
                    &all_links,
                    &all_images,
                    &all_attachments,
                    forwarded_html_val.as_deref(),
                    forwarded_plain_val.as_deref(),
                    threading.as_ref(),
                    false,
                );

                // Check if we're updating an existing draft or creating a new one. Read the
                // current value: the UID changes every time the draft is saved.
                let draft_now = *s.draft_mail.peek();
                if let Some((old_account, _folder, uid)) = draft_now {
                    if uid != 0 {
                        // If account changed, move the draft to the new account
                        if old_account != account {
                            s.move_draft_to_account(old_account, uid, account, raw);
                        } else {
                            // Update existing draft in same account
                            s.update_draft(account, uid, raw);
                        }
                    } else {
                        // Demo mail, no server — just append
                        s.save_new_draft(account, raw);
                    }
                } else {
                    // New draft — save to selected account
                    s.save_new_draft(account, raw);
                }
            })
        };

        let toggle_cc: EventHandler<Event<PressEventData>> = {
            let mut show = show_cc.clone();
            EventHandler::new(move |_| {
                show.set(!show());
            })
        };

        let toggle_bcc: EventHandler<Event<PressEventData>> = {
            let mut show = show_bcc.clone();
            EventHandler::new(move |_| {
                show.set(!show());
            })
        };

        // --- Account selector handlers ---
        let toggle_account_menu: EventHandler<Event<PressEventData>> = {
            let mut show = show_account_menu.clone();
            EventHandler::new(move |_| show.set(!show()))
        };

        let select_account: EventHandler<(usize, Event<PressEventData>)> = {
            let mut s = state.clone();
            let mut sel = selected_account.clone();
            let mut show_menu = show_account_menu.clone();
            let mut active_signature = active_signature.clone();
            let mut editable = editable.clone();
            let mut formats = formats.clone();
            let mut links = links.clone();
            let is_new_message = is_new_message;
            let compose_key = self.compose_key.clone();
            EventHandler::new(move |(account_idx, _)| {
                let old_account = *sel.read();
                if old_account == account_idx {
                    show_menu.set(false);
                    return;
                }
                // If editing an existing draft and switching accounts, move the draft.
                let draft_now = *s.draft_mail.peek();
                if let Some((old_acct, _folder, uid)) = draft_now {
                    if uid != 0 && old_acct == old_account {
                        // Delete the old copy from the account being left
                        s.update_draft_move(old_acct, uid, account_idx);
                        // The draft doesn't exist in the new account yet. Forget the old UID
                        // (0 = not on the server) so a later save creates it instead of
                        // touching an unrelated message that has this UID in the new account,
                        // and keep this pane mounted.
                        s.draft_pin.set(Some((compose_key.clone(), Some(0))));
                        s.draft_mail
                            .set(Some((account_idx, crate::mail::DRAFTS, 0)));
                    }
                }
                if is_new_message {
                    let account_id = s
                        .store
                        .read()
                        .accounts
                        .get(account_idx)
                        .map(|account| account.id.clone());
                    let next_signature = account_id.map_or_else(String::new, |account_id| {
                        s.settings.read().email_signature(&account_id).to_string()
                    });
                    let previous_signature = active_signature.read().clone();
                    if previous_signature != next_signature {
                        let text = editable.editor().read().to_string();
                        let body = DraftBody {
                            formats: formats.read().clone(),
                            links: links.read().clone(),
                            text,
                            ..DraftBody::default()
                        };
                        let body =
                            replace_email_signature(body, &previous_signature, &next_signature);
                        let mut editor = editable.editor_mut().write();
                        editor.set(&body.text);
                        let editor_len = editor.len_utf16_cu();
                        if editor.cursor_pos() > editor_len {
                            editor.selection_mut().move_to(editor_len);
                            editor.selection_mut().set_as_cursor();
                        }
                        formats.set(body.formats);
                        links.set(body.links);
                        active_signature.set(next_signature);
                    }
                }
                sel.set(account_idx);
                show_menu.set(false);
            })
        };

        let toggle_bold: EventHandler<Event<PressEventData>> = EventHandler::new(move |_| {
            toggle_format(editable, formats, cursor_format, Style::Bold)
        });
        let toggle_italic: EventHandler<Event<PressEventData>> = EventHandler::new(move |_| {
            toggle_format(editable, formats, cursor_format, Style::Italic)
        });
        let toggle_underline: EventHandler<Event<PressEventData>> = EventHandler::new(move |_| {
            toggle_format(editable, formats, cursor_format, Style::Underline)
        });
        let toggle_strikethrough: EventHandler<Event<PressEventData>> =
            EventHandler::new(move |_| {
                toggle_format(editable, formats, cursor_format, Style::Strikethrough)
            });
        let toggle_code: EventHandler<Event<PressEventData>> = EventHandler::new(move |_| {
            toggle_format(editable, formats, cursor_format, Style::Code)
        });
        let toggle_bullets: EventHandler<Event<PressEventData>> = EventHandler::new(move |_| {
            toggle_block_format(editable, formats, BlockKind::List(ListKind::Unordered))
        });
        let toggle_numbering: EventHandler<Event<PressEventData>> = EventHandler::new(move |_| {
            toggle_block_format(editable, formats, BlockKind::List(ListKind::Ordered))
        });
        let toggle_quote: EventHandler<Event<PressEventData>> =
            EventHandler::new(move |_| toggle_block_format(editable, formats, BlockKind::Quote));

        // --- Link handlers ---
        let toggle_link_bar: EventHandler<Event<PressEventData>> = {
            let mut show = show_link_bar;
            EventHandler::new(move |_| show.set(!show()))
        };
        let apply_link_press: EventHandler<Event<PressEventData>> = {
            let mut show = show_link_bar;
            let mut url_state = link_url;
            EventHandler::new(move |_| {
                let url = url_state.read().trim().to_string();
                if !url.is_empty() {
                    apply_link(editable, formats, links, Some(url));
                }
                url_state.set(String::new());
                show.set(false);
                a11y_id.request_focus();
            })
        };
        let remove_link_press: EventHandler<Event<PressEventData>> = {
            let mut show = show_link_bar;
            EventHandler::new(move |_| {
                apply_link(editable, formats, links, None);
                show.set(false);
                a11y_id.request_focus();
            })
        };

        // --- Image picker (native file dialog, multi-select) ---
        // Note: the dialog is blocking, so the window may pause while it is open.
        let pick_images_press: EventHandler<Event<PressEventData>> = EventHandler::new(move |_| {
            if let Some(files) = rfd::FileDialog::new()
                .set_title("Embed images")
                .add_filter("Images", IMAGE_EXTENSIONS)
                .pick_files()
            {
                for f in files {
                    insert_image_at_cursor(editable, formats, images, next_img, &f);
                }
            }
            a11y_id.request_focus();
        });

        let pick_attachments_press: EventHandler<Event<PressEventData>> = {
            let mut s = state.clone();
            let mut selected_attachments = attachments.clone();
            EventHandler::new(move |_| {
                if let Some(files) = rfd::FileDialog::new()
                    .set_title("Attach files")
                    .pick_files()
                {
                    for path in files {
                        match compose_attachment_from_path(&path) {
                            Ok(attachment) => selected_attachments.write().push(attachment),
                            Err(error) => {
                                let name = path
                                    .file_name()
                                    .map(|name| name.to_string_lossy())
                                    .unwrap_or_else(|| path.as_os_str().to_string_lossy());
                                s.store.write().set_notice(
                                    format!("Couldn't read attachment \"{name}\": {error}"),
                                    NoticeSeverity::Error,
                                );
                            }
                        }
                    }
                }
                a11y_id.request_focus();
            })
        };

        // --- Mouse handlers shared by all line paragraphs ---
        let mut line_down_blink_timeout = cursor_blink_timeout;
        let on_line_down: EventHandler<LineMouse> =
            EventHandler::new(move |(row, holder, e): LineMouse| {
                line_down_blink_timeout.reset();
                a11y_id.request_focus();
                editable.process_event(EditableEvent::Down {
                    location: e.element_location,
                    editor_line: EditorLine::Paragraph(row),
                    holder: &holder,
                });
                if editable
                    .editor()
                    .read()
                    .line(row)
                    .is_some_and(|line| line.utf16_len() == 0)
                {
                    let position = {
                        let editor = editable.editor().read();
                        editor.char_to_utf16_cu(editor.line_to_char(row))
                    };
                    move_cursor_to(editable, position);
                }
            });
        let mut line_move_blink_timeout = cursor_blink_timeout;
        let on_line_move: EventHandler<LineMouse> =
            EventHandler::new(move |(row, holder, e): LineMouse| {
                line_move_blink_timeout.reset();
                editable.process_event(EditableEvent::Move {
                    location: e.element_location,
                    editor_line: EditorLine::Paragraph(row),
                    holder: &holder,
                });
            });

        let dark_input = InputColorsThemePartial::new()
            .focus_background(Color::TRANSPARENT)
            .focus_border_fill(Color::TRANSPARENT)
            .border_fill(Color::TRANSPARENT)
            .color(DARK.text)
            .placeholder_color(DARK.muted);

        // --- Header bar ---
        let is_editing_draft = draft_info.is_some();
        let header_title = if is_editing_draft {
            "Edit draft"
        } else {
            "New message"
        };
        let header = rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(8.)
            .child(
                label()
                    .text(header_title)
                    .font_size(14.)
                    .font_weight(FontWeight::BOLD)
                    .color(DARK.text),
            )
            .child(rect().width(Size::flex(1.)))
            .child(IconButton {
                bytes: CHEVRON_LEFT,
                color: DARK.muted,
                on_press: close_on_press,
            })
            .child(IconButton {
                bytes: DISK,
                color: DARK.muted,
                on_press: save_draft_on_press,
            })
            .child(
                rect()
                    .padding((6., 14., 6., 14.))
                    .corner_radius(6.)
                    .background(Fill::from(DARK.success))
                    .horizontal()
                    .cross_align(Alignment::Center)
                    .spacing(6.)
                    .cursor(freya::winit::window::CursorIcon::Pointer)
                    .on_press(send_on_press)
                    .child(icon(SEND, 14., DARK.text))
                    .child(
                        label()
                            .text("Send")
                            .color(DARK.text)
                            .font_size(13.)
                            .font_weight(FontWeight::BOLD),
                    ),
            );

        // --- From (account selector) ---
        let store_accounts = state.store.read().accounts.clone();
        let (from_label, from_menu): (Rect, Option<Rect>) = if store_accounts.len() > 1 {
            // Show dropdown when multiple accounts exist
            let selected_idx = *selected_account.read();
            let account_name = store_accounts
                .get(selected_idx)
                .map(|a| a.addr.clone())
                .unwrap_or_default();

            // The From row (label + selectable input). The dropdown is returned separately and
            // added as the LAST child of the fields container so it paints over To / CC / Subject.
            let from_row = rect()
                .width(Size::fill())
                .horizontal()
                .content(Content::Flex)
                .cross_align(Alignment::Center)
                .spacing(8.)
                .child(
                    label()
                        .text("From")
                        .color(DARK.muted)
                        .font_size(12.)
                        .width(Size::px(60.)),
                )
                .child(
                    rect()
                        .width(Size::flex(1.))
                        .padding((6., 10., 6., 10.))
                        .corner_radius(6.)
                        .background(Fill::from(DARK.panel))
                        .border(Border::new().fill(DARK.divider).width(1.))
                        .horizontal()
                        .content(Content::Flex)
                        .cross_align(Alignment::Center)
                        .spacing(6.)
                        .cursor(freya::winit::window::CursorIcon::Pointer)
                        .on_press(toggle_account_menu.clone())
                        .child(
                            label()
                                .text(account_name)
                                .color(DARK.text)
                                .font_size(13.)
                                .max_lines(1),
                        )
                        .child(icon(CHEVRON_DOWN, 12., DARK.muted)),
                );

            let from_menu = (*show_account_menu.read()).then(|| {
                // Dropdown menu — positioned below the From row, on top of other content
                let mut menu_col = rect().vertical();
                for (idx, acc) in store_accounts.iter().enumerate() {
                    let is_selected = idx == selected_idx;
                    let bg = if is_selected {
                        Fill::from(DARK.selected)
                    } else {
                        Fill::from(DARK.panel)
                    };
                    let text_color = if is_selected { DARK.accent } else { DARK.text };
                    let account_idx = idx;
                    let addr = acc.addr.clone();
                    let color = acc.color;
                    menu_col = menu_col.child(
                        rect()
                            .width(Size::fill())
                            .height(Size::px(34.))
                            .padding((0., 12., 0., 12.))
                            .background(bg)
                            .horizontal()
                            .cross_align(Alignment::Center)
                            .spacing(8.)
                            .cursor(freya::winit::window::CursorIcon::Pointer)
                            .on_press({
                                let handler = select_account.clone();
                                EventHandler::new(move |e| {
                                    handler.call((account_idx, e));
                                })
                            })
                            .child(
                                rect()
                                    .width(Size::px(12.))
                                    .height(Size::px(12.))
                                    .corner_radius(6.)
                                    .background(Fill::from(color)),
                            )
                            .child(
                                label()
                                    .text(addr)
                                    .color(text_color)
                                    .font_size(13.)
                                    .max_lines(1),
                            ),
                    );
                }
                // Floating overlay (Layer::Overlay paints above the inputs and gets pointer
                // events first). A 68px spacer (60px label + 8px spacing) lines the menu up
                // with the From box; the menu flexes to the rest of the width. Beyond
                // MAX_MENU_H the list scrolls.
                const ROW_H: f32 = 34.;
                const MAX_MENU_H: f32 = 204.; // ~6 rows
                let list_h = (store_accounts.len() as f32 * ROW_H).min(MAX_MENU_H);
                rect()
                    .layer(Layer::Overlay)
                    .position(Position::new_absolute().top(36.).left(0.))
                    .width(Size::fill())
                    .horizontal()
                    .content(Content::Flex)
                    .child(rect().width(Size::px(68.)))
                    .child(
                        rect()
                            .width(Size::flex(1.))
                            .corner_radius(8.)
                            .background(Fill::from(DARK.panel))
                            .border(Border::new().fill(DARK.divider).width(1.))
                            .child(
                                ScrollView::new()
                                    .width(Size::fill())
                                    .height(Size::px(list_h))
                                    .child(menu_col.width(Size::fill())),
                            ),
                    )
            });
            (from_row, from_menu)
        } else {
            // Single account — just show "From" like a regular field
            let account_name = store_accounts
                .first()
                .map(|a| a.addr.clone())
                .unwrap_or_default();
            let row = rect()
                .width(Size::fill())
                .horizontal()
                .content(Content::Flex)
                .cross_align(Alignment::Center)
                .spacing(8.)
                .child(
                    label()
                        .text("From")
                        .color(DARK.muted)
                        .font_size(12.)
                        .width(Size::px(60.)),
                )
                .child(
                    rect()
                        .width(Size::flex(1.))
                        .padding((6., 10., 6., 10.))
                        .corner_radius(6.)
                        .background(Fill::from(DARK.panel))
                        .border(Border::new().fill(DARK.divider).width(1.))
                        .child(label().text(account_name).color(DARK.muted).font_size(13.)),
                );
            (row, None)
        };

        // --- To / CC / BCC / Subject ---
        let fields = rect()
            .width(Size::fill())
            .vertical()
            .spacing(8.)
            .child(from_label)
            .child(input_field(
                "To".to_string(),
                to.clone(),
                dark_input.clone(),
            ))
            .child({
                rect()
                    .horizontal()
                    .spacing(8.)
                    .child(
                        label()
                            .text("CC / BCC")
                            .color(DARK.muted)
                            .font_size(12.)
                            .padding((0., 0., 0., 4.)),
                    )
                    .child(IconButton {
                        bytes: crate::icons::PLUS,
                        color: DARK.muted,
                        on_press: toggle_cc,
                    })
                    .child(IconButton {
                        bytes: crate::icons::PLUS,
                        color: DARK.muted,
                        on_press: toggle_bcc,
                    })
            })
            .child({
                if *show_cc.read() {
                    rect().child(input_field(
                        "CC".to_string(),
                        cc.clone(),
                        dark_input.clone(),
                    ))
                } else {
                    rect()
                }
            })
            .child({
                if *show_bcc.read() {
                    rect().child(input_field(
                        "BCC".to_string(),
                        bcc.clone(),
                        dark_input.clone(),
                    ))
                } else {
                    rect()
                }
            })
            .child(input_field(
                "Subject".to_string(),
                subject.clone(),
                dark_input.clone(),
            ))
            // Overlay layer: floats above the inputs below the From row instead of pushing them.
            .maybe_child(from_menu);

        // --- Snapshot of the editor for this render ---
        let text = editable.editor().read().to_string();
        let cursor = editable.editor().read().cursor_pos();
        let selection = editable
            .editor()
            .read()
            .get_selection()
            .map(|(s, e)| (s.min(e), s.max(e)))
            .filter(|(s, e)| s != e);
        let all_formats = formats.read().clone();
        let image_map = images.read().clone();

        // --- Formatting toolbar ---
        let (toolbar_fmt, link_active) = match selection {
            Some((s, e)) => {
                let slice: Vec<FormatFlags> = (s..e)
                    .map(|i| all_formats.get(i).copied().unwrap_or_default())
                    .collect();
                (
                    FormatFlags {
                        bold: slice.iter().all(|x| x.bold),
                        italic: slice.iter().all(|x| x.italic),
                        underline: slice.iter().all(|x| x.underline),
                        strikethrough: slice.iter().all(|x| x.strikethrough),
                        code: slice.iter().all(|x| x.code),
                        ..Default::default()
                    },
                    slice.iter().all(|x| x.link.is_some()),
                )
            }
            None => (*cursor_format.read(), false),
        };

        let toolbar = rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::wrap_spacing(4.))
            .cross_align(Alignment::Center)
            .spacing(4.)
            .child(format_button(BOLD, toolbar_fmt.bold, toggle_bold))
            .child(format_button(ITALIC, toolbar_fmt.italic, toggle_italic))
            .child(format_button(
                UNDERLINE,
                toolbar_fmt.underline,
                toggle_underline,
            ))
            .child(format_button(
                STRIKETHROUGH,
                toolbar_fmt.strikethrough,
                toggle_strikethrough,
            ))
            .child(format_button(CODE, toolbar_fmt.code, toggle_code))
            .child(format_button(
                HEADING_1,
                false,
                EventHandler::new(move |_| {
                    toggle_block_format(editable, formats, BlockKind::Heading(1))
                }),
            ))
            .child(format_button(
                HEADING_2,
                false,
                EventHandler::new(move |_| {
                    toggle_block_format(editable, formats, BlockKind::Heading(2))
                }),
            ))
            .child(format_button(
                HEADING_3,
                false,
                EventHandler::new(move |_| {
                    toggle_block_format(editable, formats, BlockKind::Heading(3))
                }),
            ))
            .child(format_button(
                HEADING_4,
                false,
                EventHandler::new(move |_| {
                    toggle_block_format(editable, formats, BlockKind::Heading(4))
                }),
            ))
            .child(format_button(
                HEADING_5,
                false,
                EventHandler::new(move |_| {
                    toggle_block_format(editable, formats, BlockKind::Heading(5))
                }),
            ))
            .child(format_button(
                HEADING_6,
                false,
                EventHandler::new(move |_| {
                    toggle_block_format(editable, formats, BlockKind::Heading(6))
                }),
            ))
            .child(format_button(LIST, false, toggle_bullets))
            .child(format_button(LIST_ORDERED, false, toggle_numbering))
            .child(format_button(QUOTE, false, toggle_quote))
            .child(format_button(LINK, link_active, toggle_link_bar))
            .child(format_button(IMAGE, false, pick_images_press))
            .child(format_button(PAPERCLIP, false, pick_attachments_press));

        let mut attachment_bar = rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::wrap_spacing(6.))
            .cross_align(Alignment::Center)
            .spacing(6.);
        for (index, attachment) in attachments.read().iter().enumerate() {
            let remove_attachment: EventHandler<Event<PressEventData>> = {
                let mut attachments = attachments.clone();
                EventHandler::new(move |_| {
                    let mut current = attachments.write();
                    if index < current.len() {
                        current.remove(index);
                    }
                })
            };
            attachment_bar = attachment_bar.child(
                rect()
                    .width(Size::px(230.))
                    .padding((4., 8., 4., 8.))
                    .corner_radius(6.)
                    .background(Fill::from(DARK.panel))
                    .border(Border::new().fill(DARK.divider).width(1.))
                    .horizontal()
                    .cross_align(Alignment::Center)
                    .spacing(6.)
                    .child(
                        label()
                            .text(attachment.name.clone())
                            .font_size(12.)
                            .color(DARK.text)
                            .max_lines(1),
                    )
                    .child(
                        rect()
                            .width(Size::px(18.))
                            .height(Size::px(18.))
                            .center()
                            .cursor(freya::winit::window::CursorIcon::Pointer)
                            .on_press(remove_attachment)
                            .child(icon(CLOSE, 10., DARK.muted)),
                    ),
            );
        }
        let attachment_bar = if attachments.read().is_empty() {
            None
        } else {
            Some(attachment_bar)
        };

        // --- Link URL bar (shown when the Link button / Ctrl+K is used) ---
        let link_bar = if *show_link_bar.read() {
            rect()
                .width(Size::fill())
                .horizontal()
                .content(Content::Flex)
                .cross_align(Alignment::Center)
                .spacing(8.)
                .child(label().text("URL").color(DARK.muted).font_size(12.))
                .child(field_box(
                    Input::new(link_url)
                        .flat()
                        .compact()
                        .width(Size::fill())
                        .theme_colors(dark_input.clone()),
                ))
                .child(format_button(CHECK, false, apply_link_press))
                .child(format_button(CLOSE, false, remove_link_press))
        } else {
            rect()
        };

        // --- Placeholder text (only while the message is empty) ---
        let placeholder = if text.is_empty() && !editor_is_focused {
            rect()
                .position(Position::new_absolute().top(0.).left(0.))
                .child(
                    label()
                        .text("Write your message…")
                        .font_size(14.)
                        .color(DARK.muted)
                        .padding((1., 0., 0., 8.)),
                )
        } else {
            rect()
        };

        // --- The editor: one paragraph per line, images under the line that holds them ---
        let measured_lines_height = use_state(|| 0.);
        let editor_height = 180f32.max(*measured_lines_height.read() + 12.);
        let mut set_measured_lines_height = measured_lines_height;
        let mut key_blink_timeout = cursor_blink_timeout;
        let mut lines_column = rect()
            .width(Size::fill())
            .vertical()
            .spacing(2.)
            .on_sized(move |e: Event<SizedEventData>| {
                set_measured_lines_height.set(e.area.size.height);
            })
            .a11y_id(a11y_id)
            .a11y_focusable(true)
            .a11y_auto_focus(true)
            .on_global_pointer_up(move |_: Event<PointerEventData>| {
                editable.process_event(EditableEvent::Release);
            })
            .on_key_down(move |e: Event<KeyboardEventData>| {
                key_blink_timeout.reset();
                let ctrl_or_meta = e.modifiers.ctrl() || e.modifiers.meta();

                if ctrl_or_meta {
                    if let Key::Character(ch) = &e.key {
                        let lower = ch.to_lowercase();

                        // Ctrl/Cmd+K opens the link bar.
                        if lower.as_str() == "k" {
                            let mut show = show_link_bar;
                            show.set(true);
                            e.prevent_default();
                            e.stop_propagation();
                            return;
                        }

                        // Our formatting shortcuts
                        let style = match lower.as_str() {
                            "b" => Some(Style::Bold),
                            "i" => Some(Style::Italic),
                            "u" => Some(Style::Underline),
                            "x" if e.modifiers.shift() => Some(Style::Strikethrough),
                            "`" if e.modifiers.shift() => Some(Style::Code),
                            _ => None,
                        };
                        if let Some(style) = style {
                            toggle_format(editable, formats, cursor_format, style);
                            e.prevent_default();
                            e.stop_propagation();
                            return;
                        }

                        // Shortcuts the editor handles itself. Anything else
                        // with Ctrl/Cmd does nothing. Alt is excluded because
                        // AltGr is reported as Ctrl+Alt on some layouts.
                        let editor_shortcut =
                            matches!(lower.as_str(), "a" | "c" | "x" | "v" | "z" | "y");
                        if !editor_shortcut && !e.modifiers.alt() {
                            e.prevent_default();
                            e.stop_propagation();
                            return;
                        }
                    }
                }

                // No holder: movement works on newline-separated lines of the whole text.
                let before = editable.editor().read().to_string();
                let editor_key = normalize_shortcut_key(&e.key, ctrl_or_meta && !e.modifiers.alt());
                editable.process_event(EditableEvent::KeyDown {
                    key: &editor_key,
                    modifiers: e.modifiers,
                    editor_line: Some(EditorLine::SingleParagraph),
                    holder: None,
                });
                let after = editable.editor().read().to_string();
                if before != after {
                    let insert_fmt = *cursor_format.read();
                    let mut f = formats;
                    reconcile_formats(&mut f.write(), &before, &after, insert_fmt);
                }

                // The editor owns navigation keys; don't let the ScrollView scroll too.
                if matches!(
                    e.key,
                    Key::Named(NamedKey::ArrowUp)
                        | Key::Named(NamedKey::ArrowDown)
                        | Key::Named(NamedKey::ArrowLeft)
                        | Key::Named(NamedKey::ArrowRight)
                        | Key::Named(NamedKey::PageUp)
                        | Key::Named(NamedKey::PageDown)
                        | Key::Named(NamedKey::Home)
                        | Key::Named(NamedKey::End)
                ) {
                    e.stop_propagation();
                }
            })
            .on_key_up(move |e: Event<KeyboardEventData>| {
                editable.process_event(EditableEvent::KeyUp { key: &e.key });
            })
            .child(placeholder);

        let mut offset = 0usize; // char index where the current line starts
        for (row, line) in text.split('\n').enumerate() {
            let chars: Vec<char> = line.chars().collect();
            let line_start = offset;
            let line_end = offset + chars.len();
            offset = line_end + 1; // +1 for the '\n'

            let cursor_col = if cursor >= line_start && cursor <= line_end {
                editor_is_focused.then_some(cursor - line_start)
            } else {
                None
            };
            let highlight = selection.and_then(|(s, e)| {
                let a = s.max(line_start);
                let b = e.min(line_end);
                if a < b {
                    Some((a - line_start, b - line_start))
                } else {
                    None
                }
            });
            let flags: Vec<FormatFlags> = (line_start..line_end)
                .map(|i| all_formats.get(i).copied().unwrap_or_default())
                .collect();
            // Show placeholders as a blank space of the same width (keeps indices aligned).
            let display: String = if chars.is_empty() {
                " ".to_string()
            } else {
                chars
                    .iter()
                    .map(|c| if is_placeholder(*c) { '\u{00A0}' } else { *c })
                    .collect()
            };

            let mut row_rect =
                rect()
                    .width(Size::fill())
                    .vertical()
                    .spacing(4.)
                    .child(EditorLineView {
                        row,
                        text: display,
                        flags,
                        cursor_col,
                        cursor_color,
                        highlight,
                        on_down: on_line_down.clone(),
                        on_move: on_line_move.clone(),
                    });

            // Images whose placeholder sits on this line are shown right under it.
            for (col, c) in chars.iter().enumerate() {
                if !is_placeholder(*c) {
                    continue;
                }
                if let Some((_, path)) = image_map.iter().find(|(pc, _)| pc == c) {
                    let abs = line_start + col;
                    let remove: EventHandler<Event<PressEventData>> =
                        EventHandler::new(move |_| {
                            remove_image_at(editable, formats, abs);
                            a11y_id.request_focus();
                        });
                    // If the path is a cid: reference (from a server draft), show a placeholder
                    if path.starts_with("cid:") {
                        row_rect = row_rect.child(
                            rect()
                                .width(Size::px(360.))
                                .height(Size::px(120.))
                                .corner_radius(6.)
                                .background(Fill::from(DARK.panel))
                                .border(Border::new().fill(DARK.divider).width(1.))
                                .center()
                                .child(
                                    label()
                                        .text("Embedded image (cid reference)")
                                        .color(DARK.muted)
                                        .font_size(12.),
                                ),
                        );
                    } else {
                        let mut image_blink_timeout = cursor_blink_timeout;
                        row_rect = row_rect.child(
                            image_thumb(path.clone(), remove, 360., 240.).on_mouse_down(
                                move |e: Event<MouseEventData>| {
                                    image_blink_timeout.reset();
                                    a11y_id.request_focus();
                                    e.stop_propagation();
                                },
                            ),
                        );
                    }
                }
            }

            lines_column = lines_column.child(row_rect);
        }

        let mut container_blink_timeout = cursor_blink_timeout;
        let editor_container = rect()
            .width(Size::fill())
            .height(Size::px(editor_height))
            .padding(6.)
            .corner_radius(8.)
            .background(crate::grain::surface())
            // Clicking empty space (e.g. below the last line) focuses the editor and
            // moves the cursor to the end. Line paragraphs stop their clicks first.
            .on_mouse_down(move |_: Event<MouseEventData>| {
                container_blink_timeout.reset();
                a11y_id.request_focus();
                let len = editable.editor().read().to_string().chars().count();
                move_cursor_to(editable, len);
            })
            .child(lines_column);

        // --- Quoted or forwarded message (shown inline under the editor) ---
        let forwarded_html_val = forwarded_html_body.read().clone();
        let reply_quote_idx = *quote_toggle_idx.read();
        let forwarded_preview = if let Some(ref fwd_html) = forwarded_html_val {
            // Preview-only cleanup; the sent message still uses the untouched HTML.
            let html = {
                let body = if let Some(mail_idx) = reply_quote_idx {
                    let expanded = state.quoted_expanded.read().contains(&mail_idx);
                    crate::mail::quoting::prepare_html_quotes(fwd_html, expanded)
                        .unwrap_or_else(|| fwd_html.clone())
                } else {
                    let trimmed = fwd_html.trim_start();
                    let marker = "<p>--- Forwarded message ---</p>";
                    trimmed.strip_prefix(marker).unwrap_or(trimmed).to_string()
                };
                format!("<style>html,body{{margin:0;padding:0}}</style>{}", body)
            };
            let line = || {
                rect()
                    .width(Size::flex(1.))
                    .height(Size::px(1.))
                    .background(Fill::from(DARK.divider))
            };
            let section_label = if reply_quote_idx.is_some() {
                "Quoted message"
            } else {
                "Forwarded message"
            };
            let divider_row = rect()
                .width(Size::fill())
                .padding((10., 0., 8., 0.))
                .horizontal()
                .content(Content::Flex) // needed so the flex(1.) lines share the width
                .cross_align(Alignment::Center)
                .spacing(10.)
                .child(line())
                .child(label().text(section_label).color(DARK.muted).font_size(12.))
                .child(line());
            // HtmlViewer paints a viewport-sized window and scrolls the document itself
            // (mouse wheel), so it must not sit inside a ScrollView.
            Some(
                rect()
                    .width(Size::fill())
                    .height(Size::flex(1.))
                    .vertical()
                    .child(divider_row)
                    .child(
                        rect()
                            .width(Size::fill())
                            .height(Size::fill())
                            .background(Fill::from(DARK.bg))
                            .key(&html)
                            .child(SecureHtmlViewer {
                                html,
                                sender_email: String::new(),
                                state: state.clone(),
                                quote_toggle_idx: reply_quote_idx,
                                inline_attachments: Vec::new(),
                                mail_idx: None,
                            }),
                    ),
            )
        } else {
            None
        };

        let body_area = if forwarded_html_val.is_some() {
            // Supplemental content uses no outer ScrollView. The editor keeps its fixed height
            // and the preview fills the rest, scrolling internally.
            rect()
                .width(Size::fill())
                .height(Size::flex(1.))
                .vertical()
                .content(Content::Flex)
                .child(toolbar)
                .maybe_child(attachment_bar)
                .child(link_bar)
                .child(editor_container)
                .maybe_child(forwarded_preview)
        } else {
            rect().width(Size::fill()).height(Size::flex(1.)).child(
                ScrollView::new().height(Size::fill()).child(
                    rect()
                        .width(Size::fill())
                        .min_height(Size::fill())
                        .vertical()
                        .child(toolbar)
                        .maybe_child(attachment_bar)
                        .child(link_bar)
                        .child(editor_container)
                        .maybe_child(forwarded_preview),
                ),
            )
        };

        // Dropped images are embedded; other files are added as regular attachments.
        let mut s = state.clone();
        let mut dropped_attachments = attachments.clone();
        rect()
            .width(Size::fill())
            .height(Size::fill())
            .vertical()
            .content(Content::Flex) // needed so body_area's flex(1.) resolves
            .spacing(16.)
            .padding(10.)
            .on_file_drop(move |e: Event<FileEventData>| {
                for path in e.file_paths.iter() {
                    if is_image_file(path) {
                        insert_image_at_cursor(editable, formats, images, next_img, path);
                    } else {
                        match compose_attachment_from_path(path) {
                            Ok(attachment) => dropped_attachments.write().push(attachment),
                            Err(error) => {
                                let name = path
                                    .file_name()
                                    .map(|name| name.to_string_lossy())
                                    .unwrap_or_else(|| path.as_os_str().to_string_lossy());
                                s.store.write().set_notice(
                                    format!("Couldn't read attachment \"{name}\": {error}"),
                                    NoticeSeverity::Error,
                                );
                            }
                        }
                    }
                }
            })
            .child(header)
            .child(divider())
            .child(fields)
            .child(divider())
            .child(body_area)
    }
}

#[derive(PartialEq)]
pub(crate) struct EmailSignatureEditor {
    pub(crate) state: AppState,
    pub(crate) account_id: String,
    pub(crate) value: String,
}

impl Component for EmailSignatureEditor {
    fn render(&self) -> impl IntoElement {
        let initial_body = email_signature_body(&self.value);
        let mut editable = use_editable(|| initial_body.text.clone(), EditableConfig::new);
        let formats: State<Vec<FormatFlags>> = use_state(|| {
            let mut formats = initial_body.formats.clone();
            formats.resize(initial_body.text.chars().count(), FormatFlags::default());
            formats
        });
        let links = use_state(|| initial_body.links.clone());
        let cursor_format = use_state(|| FormatFlags::default());
        let show_link_bar = use_state(|| false);
        let link_url = use_state(|| String::new());
        let a11y_id = use_a11y();
        let editor_focus = use_focus(a11y_id);
        let editor_is_focused = editor_focus.read().is_focused();
        let (cursor_blink_timeout, cursor_color) =
            use_cursor_blink(editor_is_focused, DARK.accent.into());
        let account_id = self.account_id.clone();
        let state = self.state.clone();

        let save_state = state.clone();
        let save_account_id = account_id.clone();
        let save = move || {
            save_email_signature(
                save_state.clone(),
                &save_account_id,
                editable,
                formats,
                links,
            );
        };

        let toggle_style = |style| {
            let save = save.clone();
            EventHandler::new(move |_| {
                toggle_format(editable, formats, cursor_format, style);
                save();
            })
        };
        let toggle_bold = toggle_style(Style::Bold);
        let toggle_italic = toggle_style(Style::Italic);
        let toggle_underline = toggle_style(Style::Underline);
        let toggle_strikethrough = toggle_style(Style::Strikethrough);
        let toggle_code = toggle_style(Style::Code);
        let toggle_block = |kind| {
            let save = save.clone();
            EventHandler::new(move |_| {
                toggle_block_format(editable, formats, kind);
                save();
            })
        };
        let toggle_link_bar: EventHandler<Event<PressEventData>> = {
            let mut show = show_link_bar;
            EventHandler::new(move |_| show.set(!show()))
        };
        let apply_link_press: EventHandler<Event<PressEventData>> = {
            let mut show = show_link_bar;
            let mut url_state = link_url;
            let save = save.clone();
            EventHandler::new(move |_| {
                let url = url_state.read().trim().to_string();
                if !url.is_empty() {
                    apply_link(editable, formats, links, Some(url));
                    save();
                }
                url_state.set(String::new());
                show.set(false);
                a11y_id.request_focus();
            })
        };
        let remove_link_press: EventHandler<Event<PressEventData>> = {
            let mut show = show_link_bar;
            let save = save.clone();
            EventHandler::new(move |_| {
                apply_link(editable, formats, links, None);
                save();
                show.set(false);
                a11y_id.request_focus();
            })
        };

        let mut line_down_blink_timeout = cursor_blink_timeout;
        let on_line_down: EventHandler<LineMouse> =
            EventHandler::new(move |(row, holder, e): LineMouse| {
                line_down_blink_timeout.reset();
                a11y_id.request_focus();
                editable.process_event(EditableEvent::Down {
                    location: e.element_location,
                    editor_line: EditorLine::Paragraph(row),
                    holder: &holder,
                });
                if editable
                    .editor()
                    .read()
                    .line(row)
                    .is_some_and(|line| line.utf16_len() == 0)
                {
                    let position = {
                        let editor = editable.editor().read();
                        editor.char_to_utf16_cu(editor.line_to_char(row))
                    };
                    move_cursor_to(editable, position);
                }
            });
        let mut line_move_blink_timeout = cursor_blink_timeout;
        let on_line_move: EventHandler<LineMouse> =
            EventHandler::new(move |(row, holder, e): LineMouse| {
                line_move_blink_timeout.reset();
                editable.process_event(EditableEvent::Move {
                    location: e.element_location,
                    editor_line: EditorLine::Paragraph(row),
                    holder: &holder,
                });
            });

        let text = editable.editor().read().to_string();
        let cursor = editable.editor().read().cursor_pos();
        let selection = editable
            .editor()
            .read()
            .get_selection()
            .map(|(start, end)| (start.min(end), start.max(end)))
            .filter(|(start, end)| start != end);
        let all_formats = formats.read().clone();
        let (toolbar_fmt, link_active) = match selection {
            Some((start, end)) => {
                let slice: Vec<FormatFlags> = (start..end)
                    .map(|index| all_formats.get(index).copied().unwrap_or_default())
                    .collect();
                (
                    FormatFlags {
                        bold: slice.iter().all(|format| format.bold),
                        italic: slice.iter().all(|format| format.italic),
                        underline: slice.iter().all(|format| format.underline),
                        strikethrough: slice.iter().all(|format| format.strikethrough),
                        code: slice.iter().all(|format| format.code),
                        ..Default::default()
                    },
                    slice.iter().all(|format| format.link.is_some()),
                )
            }
            None => (*cursor_format.read(), false),
        };
        let toolbar = rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::wrap_spacing(4.))
            .cross_align(Alignment::Center)
            .spacing(4.)
            .child(format_button(BOLD, toolbar_fmt.bold, toggle_bold))
            .child(format_button(ITALIC, toolbar_fmt.italic, toggle_italic))
            .child(format_button(
                UNDERLINE,
                toolbar_fmt.underline,
                toggle_underline,
            ))
            .child(format_button(
                STRIKETHROUGH,
                toolbar_fmt.strikethrough,
                toggle_strikethrough,
            ))
            .child(format_button(CODE, toolbar_fmt.code, toggle_code))
            .child(format_button(
                HEADING_1,
                false,
                toggle_block(BlockKind::Heading(1)),
            ))
            .child(format_button(
                HEADING_2,
                false,
                toggle_block(BlockKind::Heading(2)),
            ))
            .child(format_button(
                HEADING_3,
                false,
                toggle_block(BlockKind::Heading(3)),
            ))
            .child(format_button(
                HEADING_4,
                false,
                toggle_block(BlockKind::Heading(4)),
            ))
            .child(format_button(
                HEADING_5,
                false,
                toggle_block(BlockKind::Heading(5)),
            ))
            .child(format_button(
                HEADING_6,
                false,
                toggle_block(BlockKind::Heading(6)),
            ))
            .child(format_button(
                LIST,
                false,
                toggle_block(BlockKind::List(ListKind::Unordered)),
            ))
            .child(format_button(
                LIST_ORDERED,
                false,
                toggle_block(BlockKind::List(ListKind::Ordered)),
            ))
            .child(format_button(QUOTE, false, toggle_block(BlockKind::Quote)))
            .child(format_button(LINK, link_active, toggle_link_bar));

        let dark_input = InputColorsThemePartial::new()
            .focus_background(Color::TRANSPARENT)
            .focus_border_fill(Color::TRANSPARENT)
            .border_fill(Color::TRANSPARENT)
            .color(DARK.text)
            .placeholder_color(DARK.muted);
        let link_bar = if *show_link_bar.read() {
            rect()
                .width(Size::fill())
                .horizontal()
                .content(Content::Flex)
                .cross_align(Alignment::Center)
                .spacing(8.)
                .child(label().text("URL").color(DARK.muted).font_size(12.))
                .child(field_box(
                    Input::new(link_url)
                        .flat()
                        .compact()
                        .width(Size::fill())
                        .theme_colors(dark_input),
                ))
                .child(format_button(CHECK, false, apply_link_press))
                .child(format_button(CLOSE, false, remove_link_press))
        } else {
            rect()
        };

        let mut key_blink_timeout = cursor_blink_timeout;
        let mut lines_column = rect()
            .width(Size::fill())
            .vertical()
            .spacing(2.)
            .a11y_id(a11y_id)
            .a11y_focusable(true)
            .on_global_pointer_up(move |_: Event<PointerEventData>| {
                editable.process_event(EditableEvent::Release);
            })
            .on_key_down(move |e: Event<KeyboardEventData>| {
                key_blink_timeout.reset();
                let ctrl_or_meta = e.modifiers.ctrl() || e.modifiers.meta();
                if ctrl_or_meta {
                    if let Key::Character(ch) = &e.key {
                        let lower = ch.to_lowercase();
                        if lower.as_str() == "k" {
                            let mut show = show_link_bar;
                            show.set(true);
                            e.prevent_default();
                            e.stop_propagation();
                            return;
                        }
                        let style = match lower.as_str() {
                            "b" => Some(Style::Bold),
                            "i" => Some(Style::Italic),
                            "u" => Some(Style::Underline),
                            "x" if e.modifiers.shift() => Some(Style::Strikethrough),
                            "`" if e.modifiers.shift() => Some(Style::Code),
                            _ => None,
                        };
                        if let Some(style) = style {
                            toggle_format(editable, formats, cursor_format, style);
                            save_email_signature(
                                state.clone(),
                                &account_id,
                                editable,
                                formats,
                                links,
                            );
                            e.prevent_default();
                            e.stop_propagation();
                            return;
                        }
                        let editor_shortcut =
                            matches!(lower.as_str(), "a" | "c" | "x" | "v" | "z" | "y");
                        if !editor_shortcut && !e.modifiers.alt() {
                            e.prevent_default();
                            e.stop_propagation();
                            return;
                        }
                    }
                }

                let before = editable.editor().read().to_string();
                let editor_key = normalize_shortcut_key(&e.key, ctrl_or_meta && !e.modifiers.alt());
                editable.process_event(EditableEvent::KeyDown {
                    key: &editor_key,
                    modifiers: e.modifiers,
                    editor_line: Some(EditorLine::SingleParagraph),
                    holder: None,
                });
                let after = editable.editor().read().to_string();
                if before != after {
                    let mut all_formats = formats;
                    reconcile_formats(
                        &mut all_formats.write(),
                        &before,
                        &after,
                        *cursor_format.read(),
                    );
                    save_email_signature(state.clone(), &account_id, editable, formats, links);
                }
                if matches!(
                    e.key,
                    Key::Named(NamedKey::ArrowUp)
                        | Key::Named(NamedKey::ArrowDown)
                        | Key::Named(NamedKey::ArrowLeft)
                        | Key::Named(NamedKey::ArrowRight)
                        | Key::Named(NamedKey::PageUp)
                        | Key::Named(NamedKey::PageDown)
                        | Key::Named(NamedKey::Home)
                        | Key::Named(NamedKey::End)
                ) {
                    e.stop_propagation();
                }
            })
            .on_key_up(move |e: Event<KeyboardEventData>| {
                editable.process_event(EditableEvent::KeyUp { key: &e.key });
            });

        let mut offset = 0usize;
        for (row, line) in text.split('\n').enumerate() {
            let chars: Vec<char> = line.chars().collect();
            let line_start = offset;
            let line_end = offset + chars.len();
            offset = line_end + 1;
            let cursor_col = if cursor >= line_start && cursor <= line_end {
                editor_is_focused.then_some(cursor - line_start)
            } else {
                None
            };
            let highlight = selection.and_then(|(start, end)| {
                let start = start.max(line_start);
                let end = end.min(line_end);
                (start < end).then_some((start - line_start, end - line_start))
            });
            let flags: Vec<FormatFlags> = (line_start..line_end)
                .map(|index| all_formats.get(index).copied().unwrap_or_default())
                .collect();
            let display = if chars.is_empty() {
                " ".to_string()
            } else {
                chars.iter().collect()
            };
            lines_column = lines_column.child(EditorLineView {
                row,
                text: display,
                flags,
                cursor_col,
                cursor_color,
                highlight,
                on_down: on_line_down.clone(),
                on_move: on_line_move.clone(),
            });
        }

        let mut container_blink_timeout = cursor_blink_timeout;
        let editor_height = (text.lines().count() as f32 * 22. + 20.).clamp(84., 180.);
        let editor = rect()
            .width(Size::fill())
            .height(Size::px(editor_height))
            .padding(6.)
            .corner_radius(8.)
            .background(Fill::from(DARK.panel))
            .border(Border::new().fill(DARK.divider).width(1.))
            .on_mouse_down(move |_: Event<MouseEventData>| {
                container_blink_timeout.reset();
                a11y_id.request_focus();
                let len = editable.editor().read().to_string().chars().count();
                move_cursor_to(editable, len);
            })
            .child(lines_column);

        rect()
            .width(Size::fill())
            .vertical()
            .spacing(6.)
            .on_key_down(|e: Event<KeyboardEventData>| {
                e.stop_propagation();
            })
            .child(toolbar)
            .child(link_bar)
            .child(editor)
    }
}

/// One line of the message as its own paragraph (so images can sit between lines).
#[derive(PartialEq, Clone)]
struct EditorLineView {
    row: usize,
    /// Display text: placeholders already replaced by a blank space.
    text: String,
    flags: Vec<FormatFlags>,
    cursor_col: Option<usize>,
    cursor_color: Color,
    highlight: Option<(usize, usize)>,
    on_down: EventHandler<LineMouse>,
    on_move: EventHandler<LineMouse>,
}

impl Component for EditorLineView {
    fn render(&self) -> impl IntoElement {
        let holder = use_state(ParagraphHolder::default);
        let row = self.row;
        let on_down = self.on_down.clone();
        let on_move = self.on_move.clone();

        paragraph()
            .padding((1., 4., 1., 4.))
            .width(Size::fill())
            .cursor_color(self.cursor_color)
            .highlight_color(Color::from_rgb(99, 79, 189).with_a(80))
            .cursor_index(self.cursor_col)
            .highlights(self.highlight.map(|h| vec![h]).unwrap_or_default())
            .on_mouse_down(move |e: Event<MouseEventData>| {
                // Stop here so the container's "click below the text" handler doesn't also run.
                e.stop_propagation();
                on_down.call((row, holder.read().clone(), e));
            })
            .on_mouse_move(move |e: Event<MouseEventData>| {
                on_move.call((row, holder.read().clone(), e));
            })
            .spans_iter(build_spans(self.text.clone(), self.flags.clone()))
            .holder(holder.read().clone())
    }
}

/// Move the cursor to a character index by sending arrow keys.
fn move_cursor_to(mut editable: UseEditable, target: usize) {
    let len = editable.editor().read().to_string().chars().count();
    let target = target.min(len);
    for _ in 0..(len + 2) {
        let cur = editable.editor().read().cursor_pos();
        if cur == target {
            break;
        }
        let key = Key::Named(if cur < target {
            NamedKey::ArrowRight
        } else {
            NamedKey::ArrowLeft
        });
        editable.process_event(EditableEvent::KeyDown {
            key: &key,
            modifiers: Modifiers::empty(),
            editor_line: Some(EditorLine::SingleParagraph),
            holder: None,
        });
        if editable.editor().read().cursor_pos() == cur {
            break; // no progress
        }
    }
}

/// Send one key to the editor and keep the format vector in sync with the edit.
fn send_key(
    mut editable: UseEditable,
    mut formats: State<Vec<FormatFlags>>,
    insert_fmt: FormatFlags,
    key: Key,
) {
    let before = editable.editor().read().to_string();
    editable.process_event(EditableEvent::KeyDown {
        key: &key,
        modifiers: Modifiers::empty(),
        editor_line: Some(EditorLine::SingleParagraph),
        holder: None,
    });
    let after = editable.editor().read().to_string();
    if before != after {
        reconcile_formats(&mut formats.write(), &before, &after, insert_fmt);
    }
}

fn alloc_placeholder(mut next_img: State<u32>) -> char {
    let n = *next_img.read();
    next_img.set(n + 1);
    char::from_u32(0xE000 + (n % 6400)).unwrap_or('\u{E000}')
}

fn is_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
        && path.is_file()
}

/// Insert an image at the cursor: type its placeholder character, then press Enter so
/// typing continues below the image.
fn insert_image_at_cursor(
    editable: UseEditable,
    formats: State<Vec<FormatFlags>>,
    mut images: State<Vec<(char, String)>>,
    next_img: State<u32>,
    path: &Path,
) {
    if !is_image_file(path) {
        return;
    }
    let ch = alloc_placeholder(next_img);
    images
        .write()
        .push((ch, path.to_string_lossy().to_string()));
    send_key(
        editable,
        formats,
        FormatFlags::default(),
        Key::Character(ch.to_string().into()),
    );
    send_key(
        editable,
        formats,
        FormatFlags::default(),
        Key::Named(NamedKey::Enter),
    );
}

/// Delete the image whose placeholder character is at `index` (cursor after it, Backspace).
fn remove_image_at(editable: UseEditable, formats: State<Vec<FormatFlags>>, index: usize) {
    let is_placeholder_there = editable
        .editor()
        .read()
        .to_string()
        .chars()
        .nth(index)
        .map_or(false, is_placeholder);
    if !is_placeholder_there {
        return;
    }
    move_cursor_to(editable, index + 1);
    send_key(
        editable,
        formats,
        FormatFlags::default(),
        Key::Named(NamedKey::Backspace),
    );
}

/// Toggle a style on the selection, or on the "next typed text" format if no selection.
fn toggle_format(
    editable: UseEditable,
    mut formats: State<Vec<FormatFlags>>,
    mut cursor_format: State<FormatFlags>,
    style: Style,
) {
    let sel = editable.editor().read().get_selection();
    match sel {
        Some((s, e)) if s != e => {
            let (s, e) = (s.min(e), s.max(e));
            let chars: Vec<char> = editable.editor().read().to_string().chars().collect();
            let prefix_ranges = block_prefix_ranges(&chars);
            let mut f = formats.write();
            if f.len() < e {
                f.resize(e, FormatFlags::default());
            }
            let selected: Vec<usize> = (s..e)
                .filter(|index| !is_block_prefix_index(&prefix_ranges, *index))
                .collect();
            if selected.is_empty() {
                return;
            }
            let all_on = selected.iter().all(|index| style.get(&f[*index]));
            for index in selected {
                style.set(&mut f[index], !all_on);
            }
        }
        _ => {
            let mut cf = *cursor_format.read();
            let cur = style.get(&cf);
            style.set(&mut cf, !cur);
            cursor_format.set(cf);
        }
    }
}

fn toggle_block_format(editable: UseEditable, formats: State<Vec<FormatFlags>>, kind: BlockKind) {
    let text = editable.editor().read().to_string();
    let chars: Vec<char> = text.chars().collect();
    let cursor = editable.editor().read().cursor_pos().min(chars.len());
    let selection = editable.editor().read().get_selection();
    let (start, end) = selection
        .filter(|(start, end)| start != end)
        .map(|(start, end)| (start.min(end), start.max(end)))
        .unwrap_or((cursor, cursor));

    let mut line_starts = vec![0];
    for (index, ch) in chars.iter().enumerate() {
        if *ch == '\n' {
            line_starts.push(index + 1);
        }
    }
    let line_at = |index: usize| {
        line_starts
            .iter()
            .rposition(|line_start| *line_start <= index)
            .unwrap_or(0)
    };
    let first_line = line_at(start);
    let last_index = if end > start { end - 1 } else { cursor };
    let last_line = line_at(last_index.min(chars.len()));
    let selected_lines = &line_starts[first_line..=last_line];
    let remove_existing = selected_lines.iter().all(|line_start| {
        let line_end = chars[*line_start..]
            .iter()
            .position(|ch| *ch == '\n')
            .map_or(chars.len(), |offset| *line_start + offset);
        block_prefix(&chars[*line_start..line_end]).is_some_and(|(existing, _)| existing == kind)
    });

    for (line_number, line_start) in selected_lines.iter().enumerate().rev() {
        let line_end = chars[*line_start..]
            .iter()
            .position(|ch| *ch == '\n')
            .map_or(chars.len(), |offset| *line_start + offset);
        let existing_prefix = block_prefix(&chars[*line_start..line_end]);
        move_cursor_to(editable, *line_start);
        if let Some((_, prefix_len)) = existing_prefix {
            for _ in 0..prefix_len {
                send_key(
                    editable,
                    formats,
                    FormatFlags::default(),
                    Key::Named(NamedKey::Delete),
                );
            }
        }
        if !remove_existing {
            let prefix = match kind {
                BlockKind::Quote => "> ".to_string(),
                BlockKind::List(ListKind::Unordered) => "• ".to_string(),
                BlockKind::List(ListKind::Ordered) => format!("{}. ", line_number + 1),
                BlockKind::Heading(level) => format!("{} ", "#".repeat(level.into())),
            };
            for ch in prefix.chars() {
                send_key(
                    editable,
                    formats,
                    FormatFlags::default(),
                    Key::Character(ch.to_string().into()),
                );
            }
        }
    }
}

fn block_prefix(line: &[char]) -> Option<(BlockKind, usize)> {
    let heading_level = line.iter().take_while(|ch| **ch == '#').count();
    if (1..=6).contains(&heading_level) && line.get(heading_level) == Some(&' ') {
        return Some((BlockKind::Heading(heading_level as u8), heading_level + 1));
    }
    if line.starts_with(&['>', ' ']) {
        return Some((BlockKind::Quote, 2));
    }
    if line.starts_with(&['•', ' ']) {
        return Some((BlockKind::List(ListKind::Unordered), 2));
    }
    let dot = line.iter().position(|ch| *ch == '.')?;
    if dot > 0 && line.get(dot + 1) == Some(&' ') && line[..dot].iter().all(char::is_ascii_digit) {
        return Some((BlockKind::List(ListKind::Ordered), dot + 2));
    }
    None
}

fn block_prefix_ranges(chars: &[char]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut line_start = 0;
    for line_end in
        (0..=chars.len()).filter(|index| *index == chars.len() || chars.get(*index) == Some(&'\n'))
    {
        if let Some((_, prefix_len)) = block_prefix(&chars[line_start..line_end]) {
            ranges.push((line_start, line_start + prefix_len));
        }
        line_start = line_end + 1;
    }
    ranges
}

fn is_block_prefix_index(ranges: &[(usize, usize)], index: usize) -> bool {
    ranges
        .iter()
        .any(|(start, end)| index >= *start && index < *end)
}

/// Set (Some(url)) or clear (None) the link on the current selection.
/// Does nothing if there is no selection.
fn apply_link(
    editable: UseEditable,
    mut formats: State<Vec<FormatFlags>>,
    mut links: State<Vec<String>>,
    url: Option<String>,
) {
    let sel = editable.editor().read().get_selection();
    if let Some((s, e)) = sel {
        if s == e {
            return;
        }
        let (s, e) = (s.min(e), s.max(e));
        let link_id = url.map(|u| {
            let mut l = links.write();
            l.push(u);
            l.len() - 1
        });
        let mut f = formats.write();
        if f.len() < e {
            f.resize(e, FormatFlags::default());
        }
        let text: Vec<char> = editable.editor().read().to_string().chars().collect();
        let prefix_ranges = block_prefix_ranges(&text);
        for index in s..e {
            if !is_block_prefix_index(&prefix_ranges, index) {
                f[index].link = link_id;
            }
        }
    }
}

/// Keep the per-character format vector in sync with a text edit.
/// Finds the changed region via common prefix/suffix; inserted chars get `insert_fmt`.
fn reconcile_formats(
    formats: &mut Vec<FormatFlags>,
    before: &str,
    after: &str,
    insert_fmt: FormatFlags,
) {
    let b: Vec<char> = before.chars().collect();
    let a: Vec<char> = after.chars().collect();
    formats.resize(b.len(), FormatFlags::default());

    let mut prefix = 0;
    while prefix < b.len() && prefix < a.len() && b[prefix] == a[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < b.len() - prefix
        && suffix < a.len() - prefix
        && b[b.len() - 1 - suffix] == a[a.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let removed = b.len() - prefix - suffix;
    let inserted = a.len() - prefix - suffix;
    formats.splice(
        prefix..prefix + removed,
        std::iter::repeat(insert_fmt).take(inserted),
    );
}

/// Build styled spans from plain text and per-character formats.
fn build_spans(text: String, formats: Vec<FormatFlags>) -> impl Iterator<Item = Span<'static>> {
    if text.is_empty() {
        // Keep one empty span so the paragraph layout stays in sync with the editor rope.
        return vec![Span::new("").font_size(14.).color(DARK.text)].into_iter();
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current = String::new();
    let mut current_flags = FormatFlags::default();

    for (i, ch) in text.chars().enumerate() {
        let flags = formats.get(i).copied().unwrap_or_default();
        if current.is_empty() {
            current_flags = flags;
            current.push(ch);
        } else if flags == current_flags {
            current.push(ch);
        } else {
            spans.push(make_span(std::mem::take(&mut current), current_flags));
            current.push(ch);
            current_flags = flags;
        }
    }
    if !current.is_empty() {
        spans.push(make_span(current, current_flags));
    }
    spans.into_iter()
}

fn make_span(text: String, flags: FormatFlags) -> Span<'static> {
    let mut span = Span::new(text).font_size(14.).color(if flags.code {
        Color::from_rgb(240, 161, 122)
    } else {
        DARK.text.into()
    });
    if flags.bold {
        span = span.font_weight(FontWeight::BOLD);
    }
    if flags.italic {
        span = span.font_slant(FontSlant::Italic);
    }
    if flags.strikethrough {
        span = span.text_decoration(TextDecoration::LineThrough);
    } else if flags.underline {
        span = span.text_decoration(TextDecoration::Underline);
    }
    if flags.link.is_some() {
        span = span.color(Color::from_rgb(88, 166, 255));
        if !flags.strikethrough {
            span = span.text_decoration(TextDecoration::Underline);
        }
    }
    span
}

/// An inline image with a small "×" button to remove it.
fn image_thumb(
    path: String,
    on_remove: EventHandler<Event<PressEventData>>,
    width: f32,
    height: f32,
) -> Rect {
    rect()
        .width(Size::px(width))
        .height(Size::px(height))
        .corner_radius(6.)
        .background(Fill::from(DARK.panel))
        .child(
            ImageViewer::new(PathBuf::from(path))
                .width(Size::px(width))
                .height(Size::px(height)),
        )
        .child(
            rect()
                .position(Position::new_absolute().top(4.).right(4.))
                .padding((0., 6., 0., 6.))
                .corner_radius(10.)
                .background(Fill::from(DARK.danger))
                .cursor(freya::winit::window::CursorIcon::Pointer)
                .on_press(on_remove)
                .child(label().text("×").color(DARK.text).font_size(14.)),
        )
}

/// A formatting toolbar button.
#[derive(PartialEq, Clone)]
struct FormatButton {
    icon_bytes: &'static [u8],
    active: bool,
    on_press: EventHandler<Event<PressEventData>>,
}

impl Component for FormatButton {
    fn render(&self) -> impl IntoElement {
        let mut hovering = use_state(|| false);
        let icon_bytes = self.icon_bytes;
        let active = self.active;
        let on_press = self.on_press.clone();

        let bg = if active {
            Fill::from(DARK.accent)
        } else if hovering() {
            Fill::from(DARK.hover_strong)
        } else {
            Fill::from(DARK.panel)
        };

        rect()
            .padding(7.)
            .corner_radius(4.)
            .background(bg)
            .center()
            .cursor(freya::winit::window::CursorIcon::Pointer)
            .on_pointer_enter(move |_| hovering.set(true))
            .on_pointer_leave(move |_| hovering.set(false))
            .on_press(on_press)
            .child(icon(
                icon_bytes,
                18.,
                if active { DARK.accent_text } else { DARK.text },
            ))
    }
}

fn format_button(
    icon_bytes: &'static [u8],
    active: bool,
    on_press: EventHandler<Event<PressEventData>>,
) -> Rect {
    rect().child(FormatButton {
        icon_bytes,
        active,
        on_press,
    })
}

/// A darker box with a thin outline around an input, so it stands out from the background.
fn field_box(input: Input) -> Rect {
    rect()
        .width(Size::flex(1.))
        .padding((2., 8., 2., 8.))
        .corner_radius(6.)
        .background(Fill::from(DARK.panel))
        .border(Border::new().fill(DARK.divider).width(1.))
        .child(input)
}

fn input_field(label_text: String, value: State<String>, theme: InputColorsThemePartial) -> Rect {
    rect()
        .width(Size::fill())
        .horizontal()
        .content(Content::Flex)
        .cross_align(Alignment::Center)
        .spacing(8.)
        .child(
            label()
                .text(label_text)
                .color(DARK.muted)
                .font_size(12.)
                .width(Size::px(60.)),
        )
        .child(field_box(
            Input::new(value)
                .flat()
                .compact()
                .width(Size::fill())
                .theme_colors(theme),
        ))
}

/// Escape a string for safe inclusion in HTML text content.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

const EMAIL_SIGNATURE_HTML_PREFIX: &str = "photon-mail-html-v1:";

fn email_signature_body(signature: &str) -> DraftBody {
    if let Some(html) = signature.strip_prefix(EMAIL_SIGNATURE_HTML_PREFIX) {
        html_to_editor(html, &[])
    } else {
        DraftBody {
            text: signature.to_string(),
            formats: signature.chars().map(|_| FormatFlags::default()).collect(),
            ..DraftBody::default()
        }
    }
}

fn trim_draft_body(mut body: DraftBody) -> DraftBody {
    let chars: Vec<char> = body.text.chars().collect();
    let start = chars
        .iter()
        .position(|ch| !ch.is_whitespace())
        .unwrap_or(chars.len());
    let end = chars
        .iter()
        .rposition(|ch| !ch.is_whitespace())
        .map_or(start, |index| index + 1);
    body.formats.resize(chars.len(), FormatFlags::default());
    body.text = chars[start..end].iter().collect();
    body.formats = body.formats[start..end].to_vec();
    body
}

fn append_email_signature(mut body: DraftBody, signature: &str) -> DraftBody {
    let signature = trim_draft_body(email_signature_body(signature));
    if signature.text.is_empty() {
        return body;
    }

    let body_is_empty = body.text.trim().is_empty();
    if body_is_empty {
        body.text.clear();
        body.formats.clear();
        body.links.clear();
    } else {
        body.text.push_str("\n\n");
        body.formats
            .extend([FormatFlags::default(), FormatFlags::default()]);
    }

    let link_offset = body.links.len();
    body.links.extend(signature.links);
    body.text.push_str(&signature.text);
    body.formats
        .extend(signature.formats.into_iter().map(|mut format| {
            format.link = format.link.map(|link| link + link_offset);
            format
        }));
    body
}

fn replace_email_signature(
    mut body: DraftBody,
    previous_signature: &str,
    next_signature: &str,
) -> DraftBody {
    let previous = trim_draft_body(email_signature_body(previous_signature));
    if !previous.text.is_empty()
        && let Some(start_byte) = body.text.rfind(&previous.text)
    {
        let chars: Vec<char> = body.text.chars().collect();
        let start = body.text[..start_byte].chars().count();
        let end = start + previous.text.chars().count();
        let remove_start = if start >= 2 && chars[start - 2..start] == ['\n', '\n'] {
            start - 2
        } else {
            start
        };
        body.formats.resize(chars.len(), FormatFlags::default());
        body.formats.drain(remove_start..end);
        body.text = chars[..remove_start]
            .iter()
            .chain(chars[end..].iter())
            .collect();
    }
    append_email_signature(body, next_signature)
}

fn save_email_signature(
    mut state: AppState,
    account_id: &str,
    editable: UseEditable,
    formats: State<Vec<FormatFlags>>,
    links: State<Vec<String>>,
) {
    let text = editable.editor().read().to_string();
    let value = if text.trim().is_empty() {
        String::new()
    } else {
        let mut formats = formats.read().clone();
        formats.resize(text.chars().count(), FormatFlags::default());
        format!(
            "{EMAIL_SIGNATURE_HTML_PREFIX}{}",
            build_html_body_with_images(&text, &formats, &links.read(), &[])
        )
    };
    state.update_settings(|settings| settings.set_email_signature(account_id, value));
}

/// Converts bold, italic, underline, and links to inline HTML tags.
/// Images are rendered as `<img src="cid:...">` references.
fn build_html_body_with_images(
    text: &str,
    formats: &[FormatFlags],
    links: &[String],
    images: &[(char, String)],
) -> String {
    if text.is_empty() && images.is_empty() {
        return String::new();
    }

    let mut html = String::with_capacity(text.len() + 256);
    let mut current_flags = FormatFlags::default();

    for (i, ch) in text.chars().enumerate() {
        let flags = formats.get(i).copied().unwrap_or_default();

        // Re-open the active tags as a group when any style changes, keeping nested HTML valid.
        if current_flags != flags {
            if current_flags.link.is_some() {
                html.push_str("</a>");
            }
            if current_flags.code {
                html.push_str("</code>");
            }
            if current_flags.strikethrough {
                html.push_str("</s>");
            }
            if current_flags.underline {
                html.push_str("</u>");
            }
            if current_flags.italic {
                html.push_str("</em>");
            }
            if current_flags.bold {
                html.push_str("</strong>");
            }

            if flags.bold {
                html.push_str("<strong>");
            }
            if flags.italic {
                html.push_str("<em>");
            }
            if flags.underline {
                html.push_str("<u>");
            }
            if flags.strikethrough {
                html.push_str("<s>");
            }
            if flags.code {
                html.push_str("<code>");
            }
            if let Some(link_idx) = flags.link {
                if let Some(url) = links.get(link_idx) {
                    html.push_str("<a href=\"");
                    html.push_str(&html_escape(url));
                    html.push_str("\">");
                }
            }
        }

        // Write the character or image
        if is_placeholder(ch) {
            // Render as inline image with cid: reference
            if let Some((_, path)) = images.iter().find(|(pc, _)| *pc == ch) {
                let filename = std::path::Path::new(path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("image.png");
                let img_id = format!("img_{}@photonmail", u32::from(ch));
                html.push_str("<img src=\"cid:");
                html.push_str(&img_id);
                html.push_str("\" alt=\"");
                html.push_str(&html_escape(filename));
                html.push_str("\" style=\"max-width:360px;max-height:240px;border-radius:6px;\">");
            }
        } else {
            html_escape_char(ch, &mut html);
        }

        current_flags = flags;
    }

    // Close any remaining open tags
    if current_flags.link.is_some() {
        html.push_str("</a>");
    }
    if current_flags.code {
        html.push_str("</code>");
    }
    if current_flags.strikethrough {
        html.push_str("</s>");
    }
    if current_flags.underline {
        html.push_str("</u>");
    }
    if current_flags.italic {
        html.push_str("</em>");
    }
    if current_flags.bold {
        html.push_str("</strong>");
    }

    // Wrap lines in HTML blocks, preserving inline list and quote markers.
    let mut final_html = String::with_capacity(html.len() + 128);
    let mut in_paragraph = false;
    let mut in_blockquote = false;
    let mut list_kind = None;
    for line in html.split('\n') {
        let list_item = list_item_content(line);
        let heading = heading_content(line);
        if line.is_empty() {
            if in_paragraph {
                final_html.push_str("</p>");
                in_paragraph = false;
            }
            if let Some(kind) = list_kind.take() {
                final_html.push_str(match kind {
                    ListKind::Unordered => "</ul>",
                    ListKind::Ordered => "</ol>",
                });
            }
            if in_blockquote {
                final_html.push_str("</blockquote>");
                in_blockquote = false;
            }
        } else if let Some((kind, content)) = list_item {
            if in_paragraph {
                final_html.push_str("</p>");
                in_paragraph = false;
            }
            if in_blockquote {
                final_html.push_str("</blockquote>");
                in_blockquote = false;
            }
            if list_kind != Some(kind) {
                if let Some(previous) = list_kind.take() {
                    final_html.push_str(match previous {
                        ListKind::Unordered => "</ul>",
                        ListKind::Ordered => "</ol>",
                    });
                }
                final_html.push_str(match kind {
                    ListKind::Unordered => "<ul>",
                    ListKind::Ordered => "<ol>",
                });
                list_kind = Some(kind);
            }
            final_html.push_str("<li>");
            final_html.push_str(content);
            final_html.push_str("</li>");
        } else if let Some((level, content)) = heading {
            if in_paragraph {
                final_html.push_str("</p>");
                in_paragraph = false;
            }
            if let Some(kind) = list_kind.take() {
                final_html.push_str(match kind {
                    ListKind::Unordered => "</ul>",
                    ListKind::Ordered => "</ol>",
                });
            }
            if in_blockquote {
                final_html.push_str("</blockquote>");
                in_blockquote = false;
            }
            final_html.push_str("<h");
            final_html.push(char::from_digit(level.into(), 10).unwrap_or('1'));
            final_html.push('>');
            final_html.push_str(content);
            final_html.push_str("</h");
            final_html.push(char::from_digit(level.into(), 10).unwrap_or('1'));
            final_html.push('>');
        } else {
            if let Some(kind) = list_kind.take() {
                final_html.push_str(match kind {
                    ListKind::Unordered => "</ul>",
                    ListKind::Ordered => "</ol>",
                });
            }
            let is_quoted = line.trim_start().starts_with("&gt;");
            // Close blockquote if this line is not quoted
            if in_blockquote && !is_quoted {
                if in_paragraph {
                    final_html.push_str("</p>");
                    in_paragraph = false;
                }
                final_html.push_str("</blockquote>");
                in_blockquote = false;
            }
            // Open blockquote if this line is quoted
            if is_quoted && !in_blockquote {
                final_html.push_str("<blockquote style=\"margin:0 0 0 0.8ex;border-left:2px solid #ccc;padding-left:1ex\">");
                in_blockquote = true;
            }
            if !in_paragraph {
                final_html.push_str("<p>");
                in_paragraph = true;
            } else {
                final_html.push_str("<br>");
            }
            // Strip the leading ">" from quoted lines for HTML display
            if is_quoted {
                // Find the first "&gt;" and skip it
                if let Some(pos) = line.find("&gt;") {
                    let rest = &line[pos + 4..];
                    final_html.push_str(rest.trim_start());
                } else {
                    final_html.push_str(line);
                }
            } else {
                final_html.push_str(line);
            }
        }
    }
    if in_paragraph {
        final_html.push_str("</p>");
    }
    if let Some(kind) = list_kind {
        final_html.push_str(match kind {
            ListKind::Unordered => "</ul>",
            ListKind::Ordered => "</ol>",
        });
    }
    if in_blockquote {
        final_html.push_str("</blockquote>");
    }

    final_html
}

/// Escape a single character for HTML, appending to the given string.
fn html_escape_char(ch: char, out: &mut String) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        c => out.push(c),
    }
}

fn list_item_content(line: &str) -> Option<(ListKind, &str)> {
    if let Some(content) = line.strip_prefix("• ") {
        return Some((ListKind::Unordered, content));
    }
    let dot = line.find(". ")?;
    line[..dot]
        .chars()
        .all(|ch| ch.is_ascii_digit())
        .then_some((ListKind::Ordered, &line[dot + 2..]))
}

fn heading_content(line: &str) -> Option<(u8, &str)> {
    let level = line.chars().take_while(|ch| *ch == '#').count();
    if (1..=6).contains(&level) && line.as_bytes().get(level) == Some(&b' ') {
        Some((level as u8, &line[level + 1..]))
    } else {
        None
    }
}

fn normalize_shortcut_key(key: &Key, ctrl_or_meta: bool) -> Key {
    match (key, ctrl_or_meta) {
        (Key::Character(character), true) => Key::Character(character.to_lowercase().into()),
        _ => key.clone(),
    }
}

/// Decode the HTML entities we care about.
fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        "copy" => Some('©'),
        "reg" => Some('®'),
        "mdash" => Some('—'),
        "ndash" => Some('–'),
        "hellip" => Some('…'),
        "bull" => Some('•'),
        _ => {
            let num = name.strip_prefix('#')?;
            let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                num.parse::<u32>().ok()?
            };
            char::from_u32(code)
        }
    }
}

/// Extract an attribute value (`href="..."`) from the inside of a tag.
fn tag_attr(tag: &str, attr: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(attr) {
        let start = from + pos;
        let before_ok = start == 0 || lower.as_bytes()[start - 1].is_ascii_whitespace();
        let rest = tag[start + attr.len()..].trim_start();
        if before_ok && rest.starts_with('=') {
            let rest = rest[1..].trim_start();
            return Some(match rest.chars().next() {
                Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or("").to_string(),
                _ => rest
                    .split(|c: char| c.is_whitespace() || c == '>')
                    .next()
                    .unwrap_or("")
                    .to_string(),
            });
        }
        from = start + attr.len();
    }
    None
}

/// Convert a draft's HTML into editor text plus per-character formatting. This is the
/// inverse of `build_html_body` (strong/b, em/i, u, a[href], br, p/div); other tags are
/// ignored and script/style content is dropped.
///
/// Inline images (`<img src="cid:...">`) are converted to placeholder characters.
/// The image paths are stored in the `images` field of the returned DraftBody.
fn html_to_editor(html: &str, attachments: &[crate::mail::AttachmentInfo]) -> DraftBody {
    let mut out = DraftBody::default();
    let mut text = String::new();
    let mut formats = Vec::new();
    let mut bold = 0usize;
    let mut italic = 0usize;
    let mut underline = 0usize;
    let mut strikethrough = 0usize;
    let mut code = 0usize;
    let mut link_stack: Vec<Option<usize>> = Vec::new();
    let mut blockquote_depth = 0usize;
    let mut list_stack: Vec<(ListKind, usize)> = Vec::new();
    let mut pending_nl = 0usize;
    let mut skip_until: Option<&'static str> = None;
    let mut next_img: u32 = 0;
    // True right after an image: the line break that follows it is already implied by the
    // editor's "image + Enter" convention, so the next <br> must not add a second one.
    let mut after_img = false;

    let chars: Vec<char> = html.chars().collect();
    let mut i = 0;

    // Flush pending paragraph breaks (only between content, never at the very start).
    fn flush(text: &mut String, formats: &mut Vec<FormatFlags>, pending: &mut usize) {
        if *pending > 0 && !text.is_empty() {
            for _ in 0..*pending {
                text.push('\n');
                formats.push(FormatFlags::default());
            }
        }
        *pending = 0;
    }

    while i < chars.len() {
        let ch = chars[i];

        if let Some(end_tag) = skip_until {
            if ch == '<' {
                let rest: String = chars[i..].iter().take(end_tag.len() + 2).collect();
                if rest
                    .to_ascii_lowercase()
                    .starts_with(&format!("</{}", end_tag))
                {
                    skip_until = None;
                }
            }
            i += 1;
            continue;
        }

        if ch == '<' {
            // HTML comment
            if chars[i..].iter().take(4).collect::<String>() == "<!--" {
                let rest: String = chars[i..].iter().collect();
                match rest.find("-->") {
                    Some(end) => {
                        i += rest[..end + 3].chars().count();
                        continue;
                    }
                    None => break,
                }
            }
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '>' {
                j += 1;
            }
            if j >= chars.len() {
                break;
            }
            let tag: String = chars[i + 1..j].iter().collect();
            i = j + 1;

            let closing = tag.starts_with('/');
            let body = tag.trim_start_matches('/').trim_end_matches('/').trim();
            let name = body
                .split(|c: char| c.is_whitespace())
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();

            match name.as_str() {
                "script" | "style" | "head" if !closing => {
                    skip_until = Some(match name.as_str() {
                        "script" => "script",
                        "style" => "style",
                        _ => "head",
                    });
                }
                "strong" | "b" => {
                    if closing {
                        bold = bold.saturating_sub(1)
                    } else {
                        bold += 1
                    }
                }
                "em" | "i" => {
                    if closing {
                        italic = italic.saturating_sub(1)
                    } else {
                        italic += 1
                    }
                }
                "u" => {
                    if closing {
                        underline = underline.saturating_sub(1)
                    } else {
                        underline += 1
                    }
                }
                "s" | "strike" | "del" => {
                    if closing {
                        strikethrough = strikethrough.saturating_sub(1)
                    } else {
                        strikethrough += 1
                    }
                }
                "code" | "pre" => {
                    if closing {
                        code = code.saturating_sub(1);
                        if name == "pre" {
                            pending_nl = pending_nl.max(2);
                        }
                    } else {
                        code += 1;
                        if name == "pre" {
                            pending_nl = pending_nl.max(2);
                        }
                    }
                }
                "a" => {
                    if closing {
                        link_stack.pop();
                    } else {
                        let idx = tag_attr(body, "href").filter(|u| !u.is_empty()).map(|u| {
                            let u = decode_entities(&u);
                            out.links.push(u);
                            out.links.len() - 1
                        });
                        link_stack.push(idx);
                    }
                }
                "br" => {
                    if after_img {
                        after_img = false;
                        pending_nl = pending_nl.max(1);
                    } else {
                        flush(&mut text, &mut formats, &mut pending_nl);
                        text.push('\n');
                        formats.push(FormatFlags::default());
                    }
                }
                "blockquote" => {
                    pending_nl = pending_nl.max(2);
                    if closing {
                        blockquote_depth = blockquote_depth.saturating_sub(1);
                    } else {
                        blockquote_depth += 1;
                    }
                }
                "ul" | "ol" => {
                    pending_nl = pending_nl.max(2);
                    if closing {
                        list_stack.pop();
                    } else {
                        list_stack.push((
                            if name == "ul" {
                                ListKind::Unordered
                            } else {
                                ListKind::Ordered
                            },
                            1,
                        ));
                    }
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    if closing {
                        pending_nl = pending_nl.max(2);
                    } else {
                        flush(&mut text, &mut formats, &mut pending_nl);
                        let level = name[1..].parse::<usize>().unwrap_or(1);
                        let prefix = format!("{} ", "#".repeat(level));
                        text.push_str(&prefix);
                        formats.extend(prefix.chars().map(|_| FormatFlags::default()));
                    }
                }
                "p" | "div" | "table" => {
                    pending_nl = pending_nl.max(2);
                }
                "li" => {
                    if closing {
                        pending_nl = pending_nl.max(1);
                    } else {
                        flush(&mut text, &mut formats, &mut pending_nl);
                        if let Some((kind, next_number)) = list_stack.last_mut() {
                            let prefix = match kind {
                                ListKind::Unordered => "• ".to_string(),
                                ListKind::Ordered => format!("{next_number}. "),
                            };
                            *next_number += 1;
                            text.push_str(&prefix);
                            formats.extend(prefix.chars().map(|_| FormatFlags::default()));
                        }
                    }
                }
                "tr" => {
                    pending_nl = pending_nl.max(1);
                }
                "img" if !closing => {
                    // Inline images: resolve `cid:` references against the mail's inline parts
                    // (or decode `data:` URIs) into temp files, then show them via a placeholder.
                    if let Some(src) = tag_attr(body, "src") {
                        let src = decode_entities(&src);
                        let path = if src
                            .get(..4)
                            .map_or(false, |s| s.eq_ignore_ascii_case("cid:"))
                        {
                            let cid = src[4..]
                                .trim()
                                .trim_start_matches('<')
                                .trim_end_matches('>');
                            attachments
                                .iter()
                                .find(|a| {
                                    a.content_id
                                        .as_deref()
                                        .map_or(false, |id| id.eq_ignore_ascii_case(cid))
                                })
                                .and_then(|a| {
                                    a.data.as_deref().and_then(|d| {
                                        store_draft_image(d, &a.content_type, &a.name)
                                    })
                                })
                        } else if src
                            .get(..5)
                            .map_or(false, |s| s.eq_ignore_ascii_case("data:"))
                        {
                            decode_data_uri(&src)
                                .and_then(|(ct, d)| store_draft_image(&d, &ct, "image"))
                        } else {
                            None
                        };
                        if let Some(path) = path {
                            flush(&mut text, &mut formats, &mut pending_nl);
                            let ch =
                                char::from_u32(0xE000 + (next_img % 6400)).unwrap_or('\u{E000}');
                            next_img += 1;
                            text.push(ch);
                            formats.push(FormatFlags::default());
                            out.images.push((ch, path));
                            // The editor puts the next text on the line below the image.
                            pending_nl = pending_nl.max(1);
                            after_img = true;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }

        // Character data (entities decoded, whitespace collapsed like a browser would)
        let mut c = ch;
        if ch == '&' {
            let mut j = i + 1;
            while j < chars.len()
                && j - i <= 10
                && chars[j] != ';'
                && chars[j] != '&'
                && chars[j] != '<'
            {
                j += 1;
            }
            if j < chars.len() && chars[j] == ';' {
                let name: String = chars[i + 1..j].iter().collect();
                if let Some(d) = decode_entity(&name) {
                    c = d;
                    i = j;
                }
            }
        }
        i += 1;

        if is_placeholder(c) || c == '\r' {
            continue;
        }
        if c.is_whitespace() && c != '\u{a0}' && code == 0 {
            let prev_ws = text
                .chars()
                .next_back()
                .map_or(true, |p| p == ' ' || p == '\n');
            if prev_ws || pending_nl > 0 {
                continue;
            }
            c = ' ';
        }

        after_img = false;
        flush(&mut text, &mut formats, &mut pending_nl);
        if blockquote_depth > 0 && text.chars().next_back().is_none_or(|last| last == '\n') {
            for _ in 0..blockquote_depth {
                text.push_str("> ");
                formats.extend([FormatFlags::default(), FormatFlags::default()]);
            }
        }
        text.push(c);
        formats.push(FormatFlags {
            bold: bold > 0,
            italic: italic > 0,
            underline: underline > 0,
            strikethrough: strikethrough > 0,
            code: code > 0,
            link: link_stack.iter().rev().find_map(|l| *l),
        });
    }

    // A trailing image gets its own cursor line, like in the editor.
    if text.chars().next_back().map_or(false, is_placeholder) {
        text.push('\n');
        formats.push(FormatFlags::default());
    }
    out.text = text;
    out.formats = formats;
    out
}

/// Decode entities in a whole string (used for href values).
fn decode_entities(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '&' {
            if let Some(end) = chars[i..].iter().take(12).position(|&c| c == ';') {
                let name: String = chars[i + 1..i + end].iter().collect();
                if let Some(d) = decode_entity(&name) {
                    out.push(d);
                    i += end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Write image bytes from a draft to a temp file (so the editor can render it and a later
/// save can embed it again). Returns the file path.
fn store_draft_image(data: &[u8], content_type: &str, name: &str) -> Option<String> {
    if data.is_empty() {
        return None;
    }
    let ext = image_extension_for_content_type(content_type)
        .map(str::to_string)
        .or_else(|| {
            let ext = Path::new(name)
                .extension()
                .and_then(|extension| extension.to_str())?
                .to_ascii_lowercase();
            image_content_type(&ext)
                .starts_with("image/")
                .then_some(ext)
        })
        .unwrap_or_else(|| "bin".to_string());
    store_with_ext(data, name, &ext)
}

fn store_with_ext(data: &[u8], name: &str, ext: &str) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut h);
    let stem: String = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(40)
        .collect();
    let dir = std::env::temp_dir().join("photon-mail-draft-images");
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(format!(
        "{:016x}-{}.{}",
        h.finish(),
        if stem.is_empty() { "image" } else { &stem },
        ext
    ));
    if !file.exists() {
        std::fs::write(&file, data).ok()?;
    }
    Some(file.to_string_lossy().to_string())
}

/// Decode `data:image/png;base64,....` into (content type, bytes).
fn decode_data_uri(uri: &str) -> Option<(String, Vec<u8>)> {
    use base64::Engine;
    let rest = uri.get(5..)?;
    let (meta, payload) = rest.split_once(',')?;
    if !meta.to_ascii_lowercase().ends_with(";base64") {
        return None;
    }
    let ct = meta.split(';').next().unwrap_or("image/png").to_string();
    let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    let data = base64::engine::general_purpose::STANDARD
        .decode(clean)
        .ok()?;
    Some((ct, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use freya::text_edit::{EditorHistory, RopeEditor, TextSelection};
    use mail_parser::MimeHeaders;

    #[test]
    fn email_signature_is_appended_without_a_separator_and_blank_signatures_are_ignored() {
        let signature = append_email_signature(DraftBody::default(), "Best,\nAlex");
        assert_eq!(signature.text, "Best,\nAlex");
        assert!(
            signature
                .formats
                .iter()
                .all(|format| *format == FormatFlags::default())
        );

        let body = DraftBody {
            text: "Hello".to_string(),
            formats: vec![FormatFlags::default(); 5],
            ..DraftBody::default()
        };
        let combined = append_email_signature(body.clone(), "Best,\nAlex");
        assert_eq!(combined.text, "Hello\n\nBest,\nAlex");
        assert!(!combined.text.contains("-- "));
        assert_eq!(
            append_email_signature(body.clone(), "  \n ").text,
            body.text
        );
    }

    #[test]
    fn rich_email_signature_keeps_text_formatting_and_links_when_appended() {
        let value = format!(
            "{EMAIL_SIGNATURE_HTML_PREFIX}<strong>Best</strong><br><a href=\"https://example.com\">Photon</a>"
        );
        let signature = append_email_signature(DraftBody::default(), &value);
        assert_eq!(signature.text, "Best\nPhoton");
        assert!(signature.formats[..4].iter().all(|format| format.bold));
        assert!(
            signature.formats[5..]
                .iter()
                .all(|format| format.link == Some(0))
        );

        let html =
            build_html_body_with_images(&signature.text, &signature.formats, &signature.links, &[]);
        assert!(html.contains("<strong>Best</strong>"));
        assert!(html.contains("<a href=\"https://example.com\">Photon</a>"));
    }

    #[test]
    fn changing_sender_replaces_rich_signature_and_preserves_message_formatting() {
        let previous = format!(
            "{EMAIL_SIGNATURE_HTML_PREFIX}<em>Best</em> <a href=\"https://old.example\">Alex</a>"
        );
        let next = format!(
            "{EMAIL_SIGNATURE_HTML_PREFIX}<strong>Thanks</strong><br><a href=\"https://new.example\">Morgan</a>"
        );
        let mut body_format = FormatFlags::default();
        body_format.bold = true;
        let body = DraftBody {
            text: "Hello".to_string(),
            formats: vec![body_format; 5],
            links: vec!["https://body.example".to_string()],
            ..DraftBody::default()
        };
        let composed = append_email_signature(body, &previous);
        let switched = replace_email_signature(composed, &previous, &next);

        assert_eq!(switched.text, "Hello\n\nThanks\nMorgan");
        assert!(switched.formats[..5].iter().all(|format| format.bold));
        assert!(
            switched.formats[14..20]
                .iter()
                .all(|format| format.link == Some(2))
        );
        assert_eq!(
            switched.links,
            [
                "https://body.example",
                "https://old.example",
                "https://new.example"
            ]
        );
    }

    #[test]
    fn changing_sender_can_remove_or_add_a_signature() {
        let composed = append_email_signature(DraftBody::default(), "Best, Alex");
        let without_signature = replace_email_signature(composed, "Best, Alex", "");
        assert!(without_signature.text.is_empty());

        let with_signature = replace_email_signature(without_signature, "", "Thanks, Morgan");
        assert_eq!(with_signature.text, "Thanks, Morgan");
    }

    #[test]
    fn legacy_signature_text_is_not_interpreted_as_html() {
        let signature = append_email_signature(DraftBody::default(), "<Best & Alex>");
        assert_eq!(signature.text, "<Best & Alex>");
        let html =
            build_html_body_with_images(&signature.text, &signature.formats, &signature.links, &[]);
        assert!(html.contains("&lt;Best &amp; Alex&gt;"));
    }

    #[test]
    fn ctrl_a_with_caps_lock_selects_all_without_inserting_text() {
        let mut editor = RopeEditor::new(
            "select me".to_string(),
            TextSelection::new_cursor(0),
            0,
            EditorHistory::new(std::time::Duration::from_millis(10)),
        );
        let key = Key::Character("A".into());
        let modifiers = Modifiers::CONTROL | Modifiers::CAPS_LOCK;
        let editor_key = normalize_shortcut_key(&key, true);
        editor.process_key(
            &editor_key,
            &modifiers,
            Some(EditorLine::SingleParagraph),
            None,
            true,
            true,
            true,
            true,
        );

        assert_eq!(editor.to_string(), "select me");
        assert_eq!(editor.get_selection(), Some((0, 9)));
    }

    #[test]
    fn uppercase_control_letters_are_normalized_for_editor_shortcuts() {
        for letter in ["A", "C", "X", "V", "Z", "Y"] {
            let key = normalize_shortcut_key(&Key::Character(letter.into()), true);
            assert_eq!(key, Key::Character(letter.to_lowercase().into()));
        }
        assert_eq!(
            normalize_shortcut_key(&Key::Character("A".into()), false),
            Key::Character("A".into())
        );
    }

    #[test]
    fn code_and_headings_survive_draft_round_trip() {
        let code_draft = html_to_editor("<p>Text <code>x &amp; y</code></p>", &[]);
        let code_html = build_html_body_with_images(
            &code_draft.text,
            &code_draft.formats,
            &code_draft.links,
            &[],
        );
        assert!(code_html.contains("<code>x &amp; y</code>"));

        for level in 1..=6 {
            let heading = format!("<h{level}>Section</h{level}>");
            let heading_draft = html_to_editor(&heading, &[]);
            let heading_html = build_html_body_with_images(
                &heading_draft.text,
                &heading_draft.formats,
                &heading_draft.links,
                &[],
            );
            assert_eq!(heading_draft.text, format!("{} Section", "#".repeat(level)));
            assert!(heading_html.contains(&heading));
        }
    }

    #[test]
    fn forwarded_draft_split_keeps_user_authored_blockquotes() {
        let user_html = "<p>My reply</p><blockquote><p>A quote I wrote</p></blockquote>";
        let html = format!(
            "{user_html}<p>--- Forwarded message ---</p><blockquote><p>Original</p></blockquote>"
        );

        let (actual_user_html, forwarded_html, quote_toggle_idx) =
            split_draft_forwarded_html(&html).expect("forwarded section should be found");

        assert_eq!(actual_user_html, user_html);
        assert!(forwarded_html.contains("Original"));
        assert!(!actual_user_html.contains("Forwarded message"));
        assert_eq!(quote_toggle_idx, None);
    }

    #[test]
    fn forwarded_draft_split_recognizes_the_private_section_marker() {
        let html = concat!(
            "<p>My reply</p><blockquote><p>User quote</p></blockquote>",
            "<p data-photonmail-forwarded=\"true\">--- Forwarded message ---</p>",
            "<blockquote><p>Original message</p></blockquote>",
        );

        let (user_html, forwarded_html, quote_toggle_idx) =
            split_draft_forwarded_html(html).expect("marked forwarded section should be found");

        assert!(user_html.contains("User quote"));
        assert!(!user_html.contains("Forwarded message"));
        assert!(forwarded_html.contains("Original message"));
        assert_eq!(quote_toggle_idx, None);
    }

    #[test]
    fn reply_quote_draft_split_keeps_the_quote_out_of_the_editor() {
        let html = concat!(
            "<p>My reply</p>",
            "<p data-photonmail-reply-quote=\"true\" data-photonmail-quote-index=\"7\">",
            "On Monday, Alice wrote:</p>",
            "<blockquote><p>Original message</p></blockquote>",
        );

        let (user_html, quoted_html, quote_toggle_idx) =
            split_draft_forwarded_html(html).expect("reply quote section should be found");

        assert_eq!(user_html, "<p>My reply</p>");
        assert!(quoted_html.contains("data-photonmail-reply-quote=\"true\""));
        assert!(quoted_html.contains("Original message"));
        assert_eq!(quote_toggle_idx, Some(7));
    }

    #[test]
    fn common_serializer_keeps_message_id_send_only() {
        let threading = ComposePreThreading {
            original_message_id: "parent@example.test".to_string(),
            original_in_reply_to: String::new(),
            original_references: String::new(),
        };
        let serialize = |include_message_id| {
            build_raw_message(
                "Sender <sender@example.test>",
                "sender@example.test",
                "recipient@example.test",
                "",
                "",
                "Re: Test",
                "",
                &[],
                &[],
                &[],
                &[],
                None,
                None,
                Some(&threading),
                include_message_id,
            )
        };
        let sent = serialize(true);
        let draft = serialize(false);

        assert!(sent.contains("Message-ID: <"));
        assert!(!draft.contains("Message-ID:"));
        for raw in [&sent, &draft] {
            assert!(raw.contains("In-Reply-To: <parent@example.test>"));
            assert!(raw.contains("References: <parent@example.test>"));
            assert!(raw.contains("Content-Type: multipart/alternative;"));
            assert!(raw.contains("boundary=\""));
        }
    }

    #[test]
    fn standard_attachments_are_serialized_as_multipart_mixed_parts() {
        let attachment = ComposeAttachment {
            name: "archive.bin".to_string(),
            content_type: "application/octet-stream".to_string(),
            data: vec![0, 1, 2, 127, 255],
        };
        let raw = build_raw_message(
            "Sender <sender@example.test>",
            "sender@example.test",
            "recipient@example.test",
            "",
            "",
            "Attachment test",
            "Message body",
            &[],
            &[],
            &[],
            std::slice::from_ref(&attachment),
            None,
            None,
            None,
            true,
        );

        assert!(raw.contains("Content-Type: multipart/mixed;"));
        assert!(raw.contains("Content-Disposition: attachment; filename*=UTF-8''archive.bin"));
        let parsed = mail_parser::MessageParser::default()
            .parse(raw.as_bytes())
            .expect("serialized message should parse");
        let part = parsed
            .attachments()
            .find(|part| part.attachment_name() == Some("archive.bin"))
            .expect("regular attachment should be recognized");
        let data = match &part.body {
            mail_parser::PartType::Binary(data) | mail_parser::PartType::InlineBinary(data) => {
                data.to_vec()
            }
            mail_parser::PartType::Text(text) => text.as_bytes().to_vec(),
            _ => panic!("attachment should contain decoded data"),
        };
        assert_eq!(data, attachment.data);
    }

    #[test]
    fn strikethrough_survives_draft_round_trip() {
        let draft = html_to_editor("<p><s>obsolete</s></p>", &[]);
        let html = build_html_body_with_images(&draft.text, &draft.formats, &draft.links, &[]);

        assert!(html.contains("<s>obsolete</s>"));
    }

    #[test]
    fn lists_survive_draft_round_trip() {
        let mut draft = html_to_editor("<ul><li>One</li><li>Two</li></ul>", &[]);
        assert_eq!(draft.text, "• One\n• Two");
        let html = build_html_body_with_images(&draft.text, &draft.formats, &draft.links, &[]);
        assert!(html.contains("<ul><li>One</li><li>Two</li></ul>"));

        for format in &mut draft.formats[2..5] {
            format.bold = true;
        }
        let html = build_html_body_with_images(&draft.text, &draft.formats, &draft.links, &[]);
        assert!(html.contains("<ul><li><strong>One</strong></li><li>Two</li></ul>"));
    }

    #[test]
    fn ordered_lists_keep_their_item_numbers_in_editor_text() {
        let draft = html_to_editor("<ol><li>First</li><li>Second</li></ol>", &[]);
        let html = build_html_body_with_images(&draft.text, &draft.formats, &draft.links, &[]);

        assert_eq!(draft.text, "1. First\n2. Second");
        assert!(html.contains("<ol><li>First</li><li>Second</li></ol>"));
    }

    #[test]
    fn blockquotes_survive_draft_round_trip() {
        let draft = html_to_editor("<blockquote><p>Quoted text</p></blockquote>", &[]);
        let html = build_html_body_with_images(&draft.text, &draft.formats, &draft.links, &[]);

        assert_eq!(draft.text, "> Quoted text");
        assert!(html.contains("<blockquote"));
        assert!(html.contains("<p>Quoted text</p></blockquote>"));
    }
}

/// Split a saved draft's HTML body into user-authored content and its quoted or forwarded supplement.
fn split_draft_forwarded_html(html: &str) -> Option<(String, String, Option<usize>)> {
    let lower = html.to_ascii_lowercase();
    let reply_marker = "<p data-photonmail-reply-quote=\"true\"";
    if let Some(marker_pos) = lower.find(reply_marker) {
        let tag_end = lower[marker_pos..].find('>')? + marker_pos + 1;
        let quote_idx = tag_attr(&html[marker_pos..tag_end], "data-photonmail-quote-index")
            .and_then(|index| index.parse().ok());
        let user_html = html[..marker_pos].trim().to_string();
        let quoted_html = crate::html_viewer::sanitize_forwarded_html(&html[marker_pos..]);
        return Some((user_html, quoted_html, quote_idx));
    }

    let new_marker = "<p data-photonmail-forwarded=\"true\">--- forwarded message ---</p>";
    let (split_pos, forwarded_pos) = if let Some(marker_pos) = lower.find(new_marker) {
        let mut forwarded_pos = marker_pos + new_marker.len();
        while html
            .as_bytes()
            .get(forwarded_pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            forwarded_pos += 1;
        }
        if !lower[forwarded_pos..].starts_with("<blockquote") {
            return None;
        }
        (marker_pos, forwarded_pos)
    } else {
        let old_marker = "<p>--- forwarded message ---</p>";
        let mut search_from = 0;
        loop {
            let marker_pos = lower[search_from..].find(old_marker)? + search_from;
            let mut forwarded_pos = marker_pos + old_marker.len();
            while html
                .as_bytes()
                .get(forwarded_pos)
                .is_some_and(u8::is_ascii_whitespace)
            {
                forwarded_pos += 1;
            }
            if lower[forwarded_pos..].starts_with("<blockquote") {
                break (marker_pos, forwarded_pos);
            }
            search_from = marker_pos + old_marker.len();
        }
    };

    let user_html = html[..split_pos].trim().to_string();

    let forwarded_html = crate::html_viewer::sanitize_forwarded_html(&html[forwarded_pos..]);

    Some((user_html, forwarded_html, None))
}

fn reply_quote_html_to_plain(html: &str) -> String {
    let text = crate::mail::parse::strip_html_tags(html);
    let Some((attribution, quoted)) = text.split_once('\n') else {
        return text;
    };
    let quoted = quoted
        .lines()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                format!(">{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{}\n{}", attribution.trim(), quoted.trim())
}
