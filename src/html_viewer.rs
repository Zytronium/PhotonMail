//! HTML email rendering with security sandboxing and external link handling.
//!
//! Wraps Freya's `HtmlViewer` (Blitz-powered) to render email HTML safely:
//! - Sanitizes untrusted HTML with an HTML5 allow-list parser
//! - Blocks remote content until explicitly allowed for a message
//! - Intercepts link clicks and shows a confirmation dialog before opening externally
//! - Persists the user's global link-confirmation preference

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use ammonia::Builder as HtmlSanitizer;
use freya::html::*;
use freya::prelude::*;
use freya::winit::window::CursorIcon;
use regex::Regex;
use url::Url;

use crate::grain;
use crate::icons::INFO;
use crate::link_safety::{self, Concern};
use crate::mail::AttachmentInfo;
use crate::state::AppState;
use crate::theme::{DARK, ThemeMode};
use crate::widgets::{QuoteToggle, icon};

static RE_BG_DECL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)(?:background(?:-(?:color|image))?\s*:\s*|bgcolor\s*=\s*["']?)([^;}"']+)"#)
        .unwrap()
});
static RE_CSS_COLOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)#[0-9a-f]{3,8}\b|rgba?\([^)]*\)|\b(?:aqua|aliceblue|antiquewhite|beige|black|blue|brown|chocolate|coral|crimson|cyan|darkblue|darkgray|darkgreen|darkgrey|darkorange|darkred|darkslategray|darkslategrey|fuchsia|gainsboro|gold|gray|green|grey|hotpink|indigo|lightblue|lightgray|lightgrey|lime|magenta|maroon|midnightblue|navy|olive|orange|pink|purple|rebeccapurple|red|seagreen|silver|skyblue|steelblue|teal|tomato|violet|white|whitesmoke|yellow)\b").unwrap()
});
static RE_CSS_TEXT_COLOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|[^\w-])(color\s*:\s*)([^;{}]+)").unwrap());
static RE_FORCE_DARK_COLOR_PROPERTY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|[;{]\s*)(background(?:-(?:color|image))?|border(?:-(?:top|right|bottom|left))?(?:-color)?|box-shadow|outline(?:-color)?|color)(\s*:\s*)([^;}]+)").unwrap()
});
static RE_BGCOLOR_ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(\bbgcolor\s*=\s*)(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap()
});
static RE_COLOR_SCHEME_DARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)(?:color-scheme\s*:\s*[^;"}]*\bdark\b|<meta[^>]*name=["']color-scheme["'][^>]*dark|supported-color-schemes[^>]*dark)"#).unwrap()
});
static RE_PAGE_RULE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(?:^|[}\s,>])(?:html|body)\s*(?:,\s*(?:html|body)\s*)*\{([^}]*)\}").unwrap()
});
static RE_BODY_BGCOLOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<body\b[^>]*?\bbgcolor\s*=\s*["']?([^"'\s>]+)"#).unwrap());
static RE_STYLE_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<style\b[^>]*>(.*?)</style\s*>").unwrap());
static RE_BODY_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<body\b((?:[^>"']|"[^"]*"|'[^']*')*)>"#).unwrap());
static RE_STYLE_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bstyle="([^"]*)""#).unwrap());
static RE_RGBA_FUNCTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\brgba\(\s*[+-]?(?:\d+(?:\.\d*)?|\.\d+)%?\s*,\s*[+-]?(?:\d+(?:\.\d*)?|\.\d+)%?\s*,\s*[+-]?(?:\d+(?:\.\d*)?|\.\d+)%?\s*,\s*[+-]?(?:\d+(?:\.\d*)?|\.\d+)%?\s*\)").unwrap()
});
static RE_TABLE_DISPLAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|[;\s])(display\s*:\s*)(table-cell|table)(\s*!important)?(\s*(?:;|$))")
        .unwrap()
});
static RE_FIXED_MAX_WIDTH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|[;\s])max-width\s*:\s*\d+(?:\.\d+)?px").unwrap());
static RE_MARGIN_AUTO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|[;\s])margin(?:-left|-right)?\s*:[^;]*\bauto\b").unwrap());
static RE_HAS_OVERFLOW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|[;\s])overflow(?:-x)?\s*:").unwrap());
static RE_IMG_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<img\b[^>]*>").unwrap());
static RE_IMG_SOURCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bsrc="([^"]*)""#).unwrap());
static RE_INTERNAL_IMG_ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\s+data-photon-(?:remote-src|tracking)(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?"#,
    )
    .unwrap()
});
static RE_IMG_ALT_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\s+alt\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)"#).unwrap());
static RE_HTML_ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)(?:^|\s)([a-z_:][a-z0-9_:.-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#)
        .unwrap()
});

/// URL used for locally cached attachment bytes. The HTML renderer only loads HTTP(S) images.
pub(crate) fn attachment_image_url(mail_idx: usize, att_idx: usize) -> String {
    format!("http://localhost/attachment/{}/{}", mail_idx, att_idx)
}

/// Parse a CSS/HTML color into (r, g, b). Returns None for unknown / transparent values.
fn parse_color(v: &str) -> Option<(u8, u8, u8)> {
    let v = v.trim().to_ascii_lowercase();
    if let Some(hex) = v.strip_prefix('#') {
        let h: Vec<u8> = hex
            .chars()
            .filter_map(|c| c.to_digit(16).map(|d| d as u8))
            .collect();
        return match h.len() {
            3 => Some((h[0] * 17, h[1] * 17, h[2] * 17)),
            4 if h[3] != 0 => Some((h[0] * 17, h[1] * 17, h[2] * 17)),
            6 => Some((h[0] * 16 + h[1], h[2] * 16 + h[3], h[4] * 16 + h[5])),
            8 if h[6] != 0 || h[7] != 0 => {
                Some((h[0] * 16 + h[1], h[2] * 16 + h[3], h[4] * 16 + h[5]))
            }
            _ => None,
        };
    }
    if v.starts_with("rgb") {
        let inner = v.split('(').nth(1)?.split(')').next()?;
        let components: Vec<_> = inner
            .split(|c: char| c == ',' || c == ' ' || c == '/')
            .filter(|component| !component.is_empty())
            .collect();
        if components.len() >= 3 {
            let parse_channel = |component: &str| {
                let percentage = component.ends_with('%');
                let value = component.trim_end_matches('%').parse::<f32>().ok()?;
                let value = if percentage { value * 2.55 } else { value };
                Some(value.clamp(0.0, 255.0).round() as u8)
            };
            if let Some(alpha) = components.get(3) {
                let percentage = alpha.ends_with('%');
                let value = alpha.trim_end_matches('%').parse::<f32>().ok()?;
                if (if percentage { value / 100.0 } else { value }) <= 0.0 {
                    return None;
                }
            }
            if let (Some(red), Some(green), Some(blue)) = (
                parse_channel(components[0]),
                parse_channel(components[1]),
                parse_channel(components[2]),
            ) {
                return Some((red, green, blue));
            }
            return None;
        }
        return None;
    }
    match v.as_str() {
        "black" => Some((0, 0, 0)),
        "white" => Some((255, 255, 255)),
        "navy" => Some((0, 0, 128)),
        "darkblue" => Some((0, 0, 139)),
        "midnightblue" => Some((25, 25, 112)),
        "darkslategray" | "darkslategrey" => Some((47, 79, 79)),
        "darkgray" | "darkgrey" => Some((169, 169, 169)),
        "lightgray" | "lightgrey" => Some((211, 211, 211)),
        "blue" => Some((0, 0, 255)),
        "green" => Some((0, 128, 0)),
        "red" => Some((255, 0, 0)),
        "yellow" => Some((255, 255, 0)),
        "aqua" | "cyan" => Some((0, 255, 255)),
        "fuchsia" | "magenta" => Some((255, 0, 255)),
        "lime" => Some((0, 255, 0)),
        "maroon" => Some((128, 0, 0)),
        "olive" => Some((128, 128, 0)),
        "orange" => Some((255, 165, 0)),
        "purple" => Some((128, 0, 128)),
        "silver" => Some((192, 192, 192)),
        "teal" => Some((0, 128, 128)),
        "pink" => Some((255, 192, 203)),
        "brown" => Some((165, 42, 42)),
        "gold" => Some((255, 215, 0)),
        "coral" => Some((255, 127, 80)),
        "violet" => Some((238, 130, 238)),
        "indigo" => Some((75, 0, 130)),
        "lightblue" => Some((173, 216, 230)),
        "darkred" => Some((139, 0, 0)),
        "darkgreen" => Some((0, 100, 0)),
        "darkorange" => Some((255, 140, 0)),
        "crimson" => Some((220, 20, 60)),
        "tomato" => Some((255, 99, 71)),
        "hotpink" => Some((255, 105, 180)),
        "beige" => Some((245, 245, 220)),
        "chocolate" => Some((210, 105, 30)),
        "aliceblue" => Some((240, 248, 255)),
        "antiquewhite" => Some((250, 235, 215)),
        "gainsboro" => Some((220, 220, 220)),
        "seagreen" => Some((46, 139, 87)),
        "skyblue" => Some((135, 206, 235)),
        "steelblue" => Some((70, 130, 180)),
        "whitesmoke" => Some((245, 245, 245)),
        "rebeccapurple" => Some((102, 51, 153)),
        "gray" | "grey" => Some((128, 128, 128)),
        _ => None,
    }
}

fn luminance((r, g, b): (u8, u8, u8)) -> f32 {
    (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0
}

/// Apply theme-aware text adjustments only when the message has no authored background.
fn has_authored_background(html: &str) -> bool {
    RE_BG_DECL.captures_iter(html).any(|background| {
        let value = background[1]
            .trim()
            .trim_end_matches("!important")
            .trim()
            .to_ascii_lowercase();
        !value.is_empty()
            && !matches!(
                value.as_str(),
                "transparent" | "none" | "initial" | "unset" | "revert"
            )
    })
}

/// True when the message's authored text colors are mostly light, meaning it was
/// designed to sit on a dark surface. Messages with no authored text color use the
/// default dark text and are not considered light.
fn uses_light_text(html: &str) -> bool {
    let (mut light, mut dark) = (0usize, 0usize);
    for captures in RE_CSS_TEXT_COLOR.captures_iter(html) {
        let value = &captures[3];
        if value.to_ascii_lowercase().contains("var(") {
            continue;
        }
        let Some(color) = RE_CSS_COLOR
            .find_iter(value)
            .find_map(|color| parse_color(color.as_str()))
        else {
            continue;
        };
        if luminance(color) >= 0.55 {
            light += 1;
        } else {
            dark += 1;
        }
    }
    light > dark
}

/// True when the message itself paints the whole page (html/body) with a dark
/// color. Messages that do this were designed for a dark surface. Anything else,
/// including messages that only color a header bar or an inner table, sits on the
/// page canvas, which email clients show as white.
fn paints_dark_page_background(html: &str) -> bool {
    let is_dark = |value: &str| {
        let value = value.trim().trim_end_matches("!important").trim();
        RE_CSS_COLOR
            .find_iter(value)
            .find_map(|color| parse_color(color.as_str()))
            .is_some_and(|color| luminance(color) < 0.35)
    };
    let declaration_is_dark = |css: &str| {
        RE_BG_DECL
            .captures_iter(css)
            .any(|background| is_dark(&background[1]))
    };

    if RE_BODY_BGCOLOR
        .captures(html)
        .is_some_and(|captures| is_dark(&captures[1]))
    {
        return true;
    }
    if RE_BODY_TAG.captures_iter(html).any(|captures| {
        RE_STYLE_ATTRIBUTE
            .captures(&captures[1])
            .is_some_and(|style| declaration_is_dark(&style[1]))
    }) {
        return true;
    }
    RE_STYLE_BLOCK.captures_iter(html).any(|block| {
        RE_PAGE_RULE
            .captures_iter(&block[1])
            .any(|rule| declaration_is_dark(&rule[1]))
    })
}

fn adjust_css_text_colors(css: &str, lighten: bool) -> String {
    RE_CSS_TEXT_COLOR
        .replace_all(css, |captures: &regex::Captures<'_>| {
            let value = &captures[3];
            if value.to_ascii_lowercase().contains("var(") {
                return captures[0].to_owned();
            }
            let replacement = RE_CSS_COLOR
                .find_iter(value)
                .find_map(|color| parse_color(color.as_str()))
                .and_then(|color| {
                    let current_luminance = luminance(color);
                    let target_luminance = if lighten { 0.72 } else { 0.18 };
                    let needs_adjustment = if lighten {
                        current_luminance < 0.55
                    } else {
                        current_luminance > 0.45
                    };
                    needs_adjustment.then(|| {
                        let mix = if lighten {
                            ((target_luminance - current_luminance) / (1.0 - current_luminance))
                                .clamp(0.0, 1.0)
                        } else {
                            ((current_luminance - target_luminance) / current_luminance)
                                .clamp(0.0, 1.0)
                        };
                        let adjust = |channel: u8| {
                            if lighten {
                                (channel as f32 + (255.0 - channel as f32) * mix).round() as u8
                            } else {
                                (channel as f32 * (1.0 - mix)).round() as u8
                            }
                        };
                        let (red, green, blue) = color;
                        format!(
                            "#{:02x}{:02x}{:02x}",
                            adjust(red),
                            adjust(green),
                            adjust(blue)
                        )
                    })
                });
            let Some(replacement) = replacement else {
                return captures[0].to_owned();
            };
            let important = if value.to_ascii_lowercase().contains("!important") {
                "!important"
            } else {
                ""
            };
            format!("{}{}{replacement}{important}", &captures[1], &captures[2])
        })
        .into_owned()
}

fn adjust_email_text_colors(html: &str, lighten: bool) -> String {
    let styled_blocks = RE_STYLE_BLOCK.replace_all(html, |captures: &regex::Captures<'_>| {
        format!(
            "<style>{}</style>",
            adjust_css_text_colors(&captures[1], lighten)
        )
    });
    RE_STYLE_ATTRIBUTE
        .replace_all(&styled_blocks, |captures: &regex::Captures<'_>| {
            format!(
                "style=\"{}\"",
                adjust_css_text_colors(&captures[1], lighten)
            )
        })
        .into_owned()
}

#[derive(Clone, Copy)]
enum DarkColorRole {
    Text,
    Surface,
}

fn rgb_to_hsl((red, green, blue): (u8, u8, u8)) -> (f32, f32, f32) {
    let red = red as f32 / 255.0;
    let green = green as f32 / 255.0;
    let blue = blue as f32 / 255.0;
    let maximum = red.max(green).max(blue);
    let minimum = red.min(green).min(blue);
    let delta = maximum - minimum;
    let lightness = (maximum + minimum) / 2.0;
    if delta == 0.0 {
        return (0.0, 0.0, lightness);
    }

    let saturation = delta / (1.0 - (2.0 * lightness - 1.0).abs());
    let hue = if maximum == red {
        60.0 * (((green - blue) / delta).rem_euclid(6.0))
    } else if maximum == green {
        60.0 * ((blue - red) / delta + 2.0)
    } else {
        60.0 * ((red - green) / delta + 4.0)
    };
    (hue, saturation, lightness)
}

fn hsl_to_rgb(hue: f32, saturation: f32, lightness: f32) -> (u8, u8, u8) {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let hue_section = hue / 60.0;
    let second_component = chroma * (1.0 - (hue_section.rem_euclid(2.0) - 1.0).abs());
    let (red, green, blue) = match hue_section as u8 {
        0 => (chroma, second_component, 0.0),
        1 => (second_component, chroma, 0.0),
        2 => (0.0, chroma, second_component),
        3 => (0.0, second_component, chroma),
        4 => (second_component, 0.0, chroma),
        _ => (chroma, 0.0, second_component),
    };
    let match_value = lightness - chroma / 2.0;
    let to_channel = |value: f32| ((value + match_value) * 255.0).round() as u8;
    (to_channel(red), to_channel(green), to_channel(blue))
}

fn force_dark_color(color: (u8, u8, u8), role: DarkColorRole) -> Option<(u8, u8, u8)> {
    let current_luminance = luminance(color);
    let target_luminance = match role {
        DarkColorRole::Surface if current_luminance > 0.55 => 0.18,
        DarkColorRole::Text if current_luminance < 0.45 => 0.82,
        _ => return None,
    };

    let (hue, saturation, lightness) = rgb_to_hsl(color);
    let (mut lower, mut upper) = if target_luminance < current_luminance {
        (0.0, lightness)
    } else {
        (lightness, 1.0)
    };
    for _ in 0..16 {
        let candidate = (lower + upper) / 2.0;
        if luminance(hsl_to_rgb(hue, saturation, candidate)) < target_luminance {
            lower = candidate;
        } else {
            upper = candidate;
        }
    }
    Some(hsl_to_rgb(hue, saturation, (lower + upper) / 2.0))
}

fn css_color_alpha(value: &str) -> Option<String> {
    if let Some(hex) = value.trim().strip_prefix('#') {
        return match hex.len() {
            4 => hex.chars().nth(3).map(|alpha| format!("{alpha}{alpha}")),
            8 => Some(hex[6..8].to_string()),
            _ => None,
        };
    }

    let inner = value.split_once('(')?.1.split_once(')')?.0;
    let components: Vec<_> = inner
        .split(|character: char| character == ',' || character == '/' || character.is_whitespace())
        .filter(|component| !component.is_empty())
        .collect();
    components.get(3).map(|alpha| alpha.to_string())
}

fn transform_css_color_tokens(value: &str, role: DarkColorRole) -> String {
    RE_CSS_COLOR
        .replace_all(value, |captures: &regex::Captures<'_>| {
            let original = &captures[0];
            let Some(replacement) =
                parse_color(original).and_then(|color| force_dark_color(color, role))
            else {
                return original.to_string();
            };
            let (red, green, blue) = replacement;
            if let Some(alpha) = css_color_alpha(original) {
                format!("rgba({red}, {green}, {blue}, {alpha})")
            } else {
                format!("#{red:02x}{green:02x}{blue:02x}")
            }
        })
        .into_owned()
}

fn force_dark_css_colors(css: &str) -> String {
    RE_FORCE_DARK_COLOR_PROPERTY
        .replace_all(css, |captures: &regex::Captures<'_>| {
            let role = if captures[2].eq_ignore_ascii_case("color") {
                DarkColorRole::Text
            } else {
                DarkColorRole::Surface
            };
            format!(
                "{}{}{}{}",
                &captures[1],
                &captures[2],
                &captures[3],
                transform_css_color_tokens(&captures[4], role)
            )
        })
        .into_owned()
}

fn force_dark_email_colors(html: &str) -> String {
    let styled_blocks = RE_STYLE_BLOCK.replace_all(html, |captures: &regex::Captures<'_>| {
        format!("<style>{}</style>", force_dark_css_colors(&captures[1]))
    });
    let styled_attributes =
        RE_STYLE_ATTRIBUTE.replace_all(&styled_blocks, |captures: &regex::Captures<'_>| {
            format!("style=\"{}\"", force_dark_css_colors(&captures[1]))
        });
    RE_BGCOLOR_ATTRIBUTE
        .replace_all(&styled_attributes, |captures: &regex::Captures<'_>| {
            let (value, quote) = if let Some(value) = captures.get(2) {
                (value.as_str(), "\"")
            } else if let Some(value) = captures.get(3) {
                (value.as_str(), "'")
            } else if let Some(value) = captures.get(4) {
                (value.as_str(), "")
            } else {
                return captures[0].to_string();
            };
            format!(
                "{}{quote}{}{quote}",
                &captures[1],
                transform_css_color_tokens(value, DarkColorRole::Surface)
            )
        })
        .into_owned()
}

/// Analyze an HTML body and return a sanitized version plus privacy warnings.
#[derive(Clone, Default, PartialEq)]
pub struct HtmlAnalysis {
    /// The sanitized HTML ready for rendering.
    pub sanitized: String,
    /// Number of resource attributes blocked by the active privacy policy.
    pub remote_resources_blocked: usize,
    /// Number of likely tracking-pixel image sources blocked by the active policy.
    pub tracking_pixels_blocked: usize,
    /// Suspicious links indexed by their normalized destination URL.
    pub suspicious_links: HashMap<String, Concern>,
}

/// Sanitize HTML content for safe rendering in an email client, blocking
/// external resources unless the user explicitly chooses to load them.
#[cfg(test)]
pub fn sanitize_html(html: &str) -> HtmlAnalysis {
    sanitize_html_for_theme(html, ThemeMode::Dark)
}

#[cfg(test)]
fn sanitize_html_for_theme(html: &str, theme: ThemeMode) -> HtmlAnalysis {
    sanitize_html_with_policy_and_theme(html, false, false, theme, false)
}

#[cfg(test)]
fn sanitize_html_with_policy(
    html: &str,
    allow_remote: bool,
    allow_tracking_pixels: bool,
) -> HtmlAnalysis {
    sanitize_html_with_policy_and_theme(
        html,
        allow_remote,
        allow_tracking_pixels,
        ThemeMode::Dark,
        false,
    )
}

fn sanitize_html_with_policy_and_theme(
    html: &str,
    allow_remote: bool,
    allow_tracking_pixels: bool,
    theme: ThemeMode,
    force_dark_email_rendering: bool,
) -> HtmlAnalysis {
    let (mut result, remote_resources_blocked, tracking_pixels_blocked) =
        sanitize_fragment(html, allow_remote, allow_tracking_pixels, true);

    // Ammonia parses a fragment using the HTML5 parsing algorithm, so document
    // wrapper casing and doctype placement no longer affect style insertion.
    let style = if force_dark_email_rendering {
        result = force_dark_email_colors(&result);
        let page_background = if matches!(theme, ThemeMode::Light) || has_authored_background(html)
        {
            "background:#303238;"
        } else {
            ""
        };
        result.insert_str(
            0,
            &format!("<style>html,body{{{page_background}color:#e5e7eb}}</style>"),
        );
        "<style>a{cursor:pointer!important}</style>".to_string()
    } else {
        let has_background = has_authored_background(html);
        let has_dark_color_scheme = RE_COLOR_SCHEME_DARK.is_match(html);
        let adjust_text =
            !has_background && (!has_dark_color_scheme || matches!(theme, ThemeMode::Light));
        let style = if adjust_text {
            let (default_color, lighten) = match theme {
                ThemeMode::Light => ("#20222b", false),
                ThemeMode::Dark | ThemeMode::Black => ("#e5e7eb", true),
            };
            result = adjust_email_text_colors(&result, lighten);
            format!(
                "<style>html,body{{color:{default_color}!important}}a{{cursor:pointer!important}}</style>"
            )
        } else {
            "<style>a{cursor:pointer!important}</style>".to_string()
        };
        // Text that will not be rendered in the theme's light color (white-ish in the
        // dark themes) needs a white surface behind it. Backgroundless messages were
        // just recolored for the theme, so they only need it in the light theme, where
        // their text was darkened. Messages with some authored background keep their
        // text colors, so, like in other email clients, the page canvas behind them is
        // white unless the message paints the whole page dark itself (or opts in to
        // dark mode). Colored header bars or inner tables do not count as that. The rule is not `!important` and goes first, so any
        // background the email sets on html/body overrides it.
        let on_dark_theme = matches!(theme, ThemeMode::Dark | ThemeMode::Black);
        let needs_white_surface = if on_dark_theme {
            has_background && !has_dark_color_scheme && !paints_dark_page_background(html)
        } else {
            !has_background || !uses_light_text(&result)
        };
        if needs_white_surface {
            result.insert_str(0, "<style>html,body{background:#fff}</style>");
        }
        style
    };
    // Blitz applies the browser default `border-spacing: 2px` to every table, and
    // does not map `cellspacing="0"` onto it. Email layouts nest tables many levels
    // deep, so the spacing accumulates into a visible shift and overflow. Start from
    // zero spacing; this goes first so the email's own CSS can still override it.
    result.insert_str(0, "<style>table{border-spacing:0}</style>");
    result.push_str(&style);
    result.push_str(
        "<style>html,body{min-width:0!important}img,video{max-width:100%!important}img{height:auto!important}</style>",
    );
    let suspicious_links = link_safety::suspicious_links(&result);
    HtmlAnalysis {
        sanitized: result,
        remote_resources_blocked,
        tracking_pixels_blocked,
        suspicious_links,
    }
}

/// Sanitize HTML before including it in a forwarded message. Remote resources
/// stay blocked so tracking URLs are not propagated to the recipient.
pub(crate) fn sanitize_forwarded_html(html: &str) -> String {
    sanitize_fragment(html, false, false, false).0
}

/// Elements that are genuine table structure; their `display` must be left alone.
fn is_table_structure_tag(tag: &str) -> bool {
    matches!(
        tag,
        "table" | "thead" | "tbody" | "tfoot" | "tr" | "td" | "th" | "caption" | "col" | "colgroup"
    )
}

/// Email builders such as Klaviyo lay out columns with
/// `<div style="display:table">` wrapping `<div style="display:table-cell">`
/// children and no `table-row` in between. Browsers build the missing anonymous
/// row, but Blitz's table layout expects real rows/cells and drops the content,
/// leaving only the empty background. Flexbox gives the same equal-column,
/// percentage-width result and is reliable in Blitz, so non-table elements that
/// ask for table display are rewritten to flex (row) / block (cell).
fn rewrite_table_display(style: &str) -> String {
    RE_TABLE_DISPLAY
        .replace_all(style, |captures: &regex::Captures<'_>| {
            let replacement = if captures[3].eq_ignore_ascii_case("table") {
                "flex"
            } else {
                "block"
            };
            format!(
                "{}{}{}{}{}",
                &captures[1],
                &captures[2],
                replacement,
                captures.get(4).map_or("", |m| m.as_str()),
                &captures[5]
            )
        })
        .into_owned()
}

/// Email builders (MJML, Klaviyo, ...) wrap the layout in a centered fixed-width
/// container: `<div style="max-width:600px;margin:0 auto">`. Blitz's table layout can
/// let nested content run a few pixels past that width, which pokes full-width bars
/// out of the container. Clip such wrappers so nothing renders outside the column the
/// sender designed. Only applied when the sender set no overflow of their own.
fn clip_centered_fixed_width_container(style: &str) -> String {
    if RE_FIXED_MAX_WIDTH.is_match(style)
        && RE_MARGIN_AUTO.is_match(style)
        && !RE_HAS_OVERFLOW.is_match(style)
    {
        let separator = if style.trim_end().is_empty() || style.trim_end().ends_with(';') {
            ""
        } else {
            ";"
        };
        format!("{}{separator}overflow:hidden", style.trim_end())
    } else {
        style.to_owned()
    }
}

fn sanitize_fragment(
    html: &str,
    allow_remote: bool,
    allow_tracking_pixels: bool,
    preserve_sources: bool,
) -> (String, usize, usize) {
    let html_with_blocked_sources = if preserve_sources {
        preserve_blocked_image_sources(html, allow_remote, allow_tracking_pixels)
    } else {
        html.to_owned()
    };
    let mut stylesheets = String::new();
    let mut body_styles = String::new();
    for body_tag in RE_BODY_TAG.captures_iter(&html_with_blocked_sources) {
        for attribute in RE_HTML_ATTRIBUTE.captures_iter(&body_tag[1]) {
            if !attribute[1].eq_ignore_ascii_case("style") {
                continue;
            }
            let style = attribute
                .get(2)
                .or_else(|| attribute.get(3))
                .or_else(|| attribute.get(4))
                .map(|value| value.as_str())
                .unwrap_or_default();
            body_styles.push_str("body{");
            body_styles.push_str(style);
            body_styles.push_str("}\n");
            break;
        }
    }
    let html_without_styles = RE_STYLE_BLOCK
        .replace_all(
            &html_with_blocked_sources,
            |captures: &regex::Captures<'_>| {
                stylesheets.push_str(&captures[1]);
                stylesheets.push('\n');
                ""
            },
        )
        .into_owned();
    stylesheets.push_str(&body_styles);
    let blocked = Arc::new(AtomicUsize::new(0));
    let blocked_for_filter = Arc::clone(&blocked);
    let tracking_pixels_blocked = Arc::new(AtomicUsize::new(0));
    let tracking_pixels_blocked_for_filter = Arc::clone(&tracking_pixels_blocked);
    let protected_css_values = Arc::new(Mutex::new(HashMap::new()));
    let protected_css_values_for_filter = Arc::clone(&protected_css_values);
    let tracking_pixel_sources = tracking_pixel_sources(html);
    let mut sanitizer = HtmlSanitizer::default();
    sanitizer
        .clean_content_tags(HashSet::from(["script", "style", "title"]))
        .url_schemes(HashSet::from(["http", "https", "mailto", "cid", "data"]))
        .url_relative(ammonia::UrlRelative::Deny)
        .add_generic_attributes(&[
            "style",
            "class",
            "id",
            "align",
            "valign",
            "width",
            "height",
            "bgcolor",
            "border",
            "cellpadding",
            "cellspacing",
            "colspan",
            "rowspan",
            "dir",
            "role",
        ])
        .add_generic_attribute_prefixes(&["data-"])
        .filter_style_properties(allowed_style_properties())
        .attribute_filter(move |tag, attribute, value| {
            if attribute == "href" && safe_external_url(value).is_none() {
                return None;
            }
            if attribute == "style" {
                let mut protected_css_values = protected_css_values_for_filter
                    .lock()
                    .expect("CSS value map lock");
                let style = protect_rgba_functions(value, &mut protected_css_values);
                let style = if is_table_structure_tag(tag) {
                    style
                } else {
                    rewrite_table_display(&style)
                };
                let style = if tag == "div" {
                    clip_centered_fixed_width_container(&style)
                } else {
                    style
                };
                return Some(Cow::Owned(sanitize_css_declarations(&style)));
            }
            let is_resource = matches!(attribute, "src" | "srcset" | "background" | "poster");
            let allowed_embedded_resource = is_embedded_resource_reference(value);
            let is_tracking_pixel = tag == "img"
                && attribute == "src"
                && normalized_web_resource_reference(value)
                    .is_some_and(|source| tracking_pixel_sources.contains(&source));
            if is_tracking_pixel && !allow_tracking_pixels {
                tracking_pixels_blocked_for_filter.fetch_add(1, Ordering::Relaxed);
            }
            let allowed_remote_resource = attribute != "srcset"
                && is_web_resource_reference(value)
                && !is_private_network_reference(value)
                && (if is_tracking_pixel {
                    allow_tracking_pixels
                } else {
                    allow_remote
                });
            if is_resource && !allowed_embedded_resource && !allowed_remote_resource {
                blocked_for_filter.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            Some(Cow::Borrowed(value))
        });

    let cleaned_html = sanitizer.clean(&html_without_styles).to_string();
    let mut sanitized = render_blocked_image_fallbacks(&cleaned_html);
    restore_style_attribute_values(&mut sanitized, &protected_css_values);
    let sanitized_styles = sanitize_stylesheet(&stylesheets);
    if !sanitized_styles.is_empty() {
        sanitized.insert_str(0, &format!("<style>{sanitized_styles}</style>"));
    }
    let blocked = blocked.load(Ordering::Relaxed);
    let tracking_pixels_blocked = tracking_pixels_blocked.load(Ordering::Relaxed);
    (sanitized, blocked, tracking_pixels_blocked)
}

fn preserve_blocked_image_sources(
    html: &str,
    allow_remote: bool,
    allow_tracking_pixels: bool,
) -> String {
    let tracking_sources = tracking_pixel_sources(html);
    RE_IMG_TAG
        .replace_all(html, |captures: &regex::Captures<'_>| {
            let image = &captures[0];
            let cleaned_image = RE_INTERNAL_IMG_ATTRIBUTE.replace_all(image, "");
            let source = RE_HTML_ATTRIBUTE
                .captures_iter(&cleaned_image)
                .find(|attribute| attribute[1].eq_ignore_ascii_case("src"))
                .and_then(|attribute| {
                    attribute
                        .get(2)
                        .or_else(|| attribute.get(3))
                        .or_else(|| attribute.get(4))
                })
                .map(|source| source.as_str());
            let Some(source) = source else {
                return cleaned_image.into_owned();
            };
            let Some(source) = normalized_web_resource_reference(source) else {
                if is_web_resource_reference(source) {
                    return RE_IMG_ALT_ATTRIBUTE
                        .replace_all(&cleaned_image, "")
                        .into_owned();
                }
                return cleaned_image.into_owned();
            };
            if is_private_network_reference(&source) {
                return RE_IMG_ALT_ATTRIBUTE
                    .replace_all(&cleaned_image, "")
                    .into_owned();
            }

            let is_tracking_pixel = tracking_sources.contains(&source);
            let allowed = if is_tracking_pixel {
                allow_tracking_pixels
            } else {
                allow_remote
            };
            if allowed {
                return cleaned_image.into_owned();
            }

            let image_without_alt = RE_IMG_ALT_ATTRIBUTE.replace_all(&cleaned_image, "");
            let image = image_without_alt.as_ref();
            let Some((before_close, _)) = image.rsplit_once('>') else {
                return image.to_owned();
            };
            let self_closing = before_close.trim_end().ends_with('/');
            let tag_body = if self_closing {
                before_close
                    .trim_end()
                    .strip_suffix('/')
                    .unwrap_or(before_close)
            } else {
                before_close
            };
            let tracking_attribute = if is_tracking_pixel {
                " data-photon-tracking=\"true\""
            } else {
                ""
            };
            format!(
                "{tag_body} data-photon-remote-src=\"{}\"{tracking_attribute}{}>",
                escape_html_attribute(&source),
                if self_closing { " /" } else { "" }
            )
        })
        .into_owned()
}

fn escape_html_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&#39;")
}

fn tracking_pixel_sources(html: &str) -> HashSet<String> {
    RE_IMG_TAG
        .captures_iter(html)
        .filter_map(|captures| {
            let image = &captures[0];
            let mut source = None;
            let mut width = None;
            let mut height = None;
            let mut hidden = false;

            for attribute in RE_HTML_ATTRIBUTE.captures_iter(image) {
                let name = attribute[1].to_ascii_lowercase();
                let value = attribute
                    .get(2)
                    .or_else(|| attribute.get(3))
                    .or_else(|| attribute.get(4))
                    .map(|value| value.as_str().trim())
                    .unwrap_or_default();
                match name.as_str() {
                    "src" => source = Some(value),
                    "width" => width = parse_image_dimension(value),
                    "height" => height = parse_image_dimension(value),
                    "style" => {
                        for declaration in value.split(';') {
                            let Some((property, value)) = declaration.split_once(':') else {
                                continue;
                            };
                            let property = property.trim();
                            let value = value.trim().to_ascii_lowercase();
                            match property.to_ascii_lowercase().as_str() {
                                "width" => width = parse_image_dimension(&value),
                                "height" => height = parse_image_dimension(&value),
                                "display" if value == "none" => hidden = true,
                                "visibility" if value == "hidden" => hidden = true,
                                "opacity" if value == "0" => hidden = true,
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }

            let source = source?;
            if !is_web_resource_reference(source) || is_private_network_reference(source) {
                return None;
            }
            let is_tiny = matches!((width, height), (Some(width), Some(height)) if width <= 3. && height <= 3.);
            (hidden || is_tiny)
                .then(|| normalized_web_resource_reference(source))
                .flatten()
        })
        .collect()
}

fn parse_image_dimension(value: &str) -> Option<f32> {
    value
        .trim()
        .strip_suffix("px")
        .unwrap_or(value.trim())
        .parse::<f32>()
        .ok()
        .filter(|dimension| dimension.is_finite() && *dimension >= 0.)
}

fn normalized_web_resource_reference(value: &str) -> Option<String> {
    let decoded = value
        .replace("&amp;", "&")
        .replace("&#38;", "&")
        .replace("&#x26;", "&")
        .replace("&#X26;", "&");
    let value = decoded.trim();
    let absolute = if value.starts_with("//") {
        format!("https:{value}")
    } else {
        value.to_string()
    };
    let url = Url::parse(&absolute).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

fn render_blocked_image_fallbacks(html: &str) -> String {
    RE_IMG_TAG
        .replace_all(html, |captures: &regex::Captures<'_>| {
            let image = &captures[0];
            let has_source = RE_IMG_SOURCE
                .captures(image)
                .is_some_and(|source| !source[1].trim().is_empty())
                || image.contains("data-photon-remote-src=");
            if has_source {
                return image.to_owned();
            }

            String::new()
        })
        .into_owned()
}

fn allowed_style_properties() -> HashSet<&'static str> {
    HashSet::from([
        "align-items",
        "background",
        "background-color",
        "border",
        "border-bottom",
        "border-bottom-color",
        "border-bottom-style",
        "border-bottom-width",
        "border-collapse",
        "border-color",
        "border-left",
        "border-left-color",
        "border-left-style",
        "border-left-width",
        "border-radius",
        "border-right",
        "border-right-color",
        "border-right-style",
        "border-right-width",
        "border-spacing",
        "border-style",
        "border-top",
        "border-top-color",
        "border-top-style",
        "border-top-width",
        "border-width",
        "box-shadow",
        "color",
        "display",
        "font",
        "font-family",
        "font-size",
        "font-style",
        "font-weight",
        "height",
        "letter-spacing",
        "line-height",
        "margin",
        "margin-bottom",
        "margin-left",
        "margin-right",
        "margin-top",
        "max-height",
        "max-width",
        "min-height",
        "min-width",
        "opacity",
        "overflow",
        "overflow-x",
        "overflow-y",
        "padding",
        "padding-bottom",
        "padding-left",
        "padding-right",
        "padding-top",
        "text-align",
        "text-decoration",
        "text-indent",
        "text-transform",
        "transition",
        "vertical-align",
        "visibility",
        "white-space",
        "width",
        "word-break",
        "word-wrap",
    ])
}

fn sanitize_stylesheet(css: &str) -> String {
    let mut sanitized = String::new();
    append_safe_css_rules(css, &mut sanitized);
    sanitized
}

fn append_safe_css_rules(css: &str, output: &mut String) {
    let mut cursor = 0;
    while let Some(open) = find_css_open_brace(css, cursor) {
        if let Some(semicolon) = css[cursor..open].rfind(';') {
            cursor += semicolon + 1;
            continue;
        }
        let prelude = css[cursor..open].trim();
        let Some(close) = find_css_close_brace(css, open) else {
            break;
        };
        let body = &css[open + 1..close];

        if is_safe_media_rule(prelude) {
            let mut nested = String::new();
            append_safe_css_rules(body, &mut nested);
            if !nested.is_empty() {
                output.push_str(prelude);
                output.push('{');
                output.push_str(&nested);
                output.push('}');
            }
        } else if !prelude.starts_with('@') && is_safe_css_selector(prelude) {
            let mut protected_values = HashMap::new();
            let protected_body = protect_rgba_functions(body, &mut protected_values);
            let declarations = sanitize_css_declarations(&protected_body);
            let declarations = restore_css_values(&declarations, &protected_values);
            if !declarations.is_empty() {
                output.push_str(prelude);
                output.push('{');
                output.push_str(&declarations);
                output.push('}');
            }
        }

        cursor = close + 1;
    }
}

fn find_css_open_brace(css: &str, start: usize) -> Option<usize> {
    let bytes = css.as_bytes();
    let mut index = start;
    let mut quote = None;
    let mut parentheses = 0usize;
    let mut brackets = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index = skip_css_comment(bytes, index)?;
            continue;
        }
        if let Some(delimiter) = quote {
            if byte == b'\\' {
                index = (index + 2).min(bytes.len());
                continue;
            }
            if byte == delimiter {
                quote = None;
            }
        } else {
            match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'(' => parentheses += 1,
                b')' => parentheses = parentheses.saturating_sub(1),
                b'[' => brackets += 1,
                b']' => brackets = brackets.saturating_sub(1),
                b'{' if parentheses == 0 && brackets == 0 => return Some(index),
                b'}' if parentheses == 0 && brackets == 0 => return None,
                _ => {}
            }
        }
        index += 1;
    }
    None
}

fn find_css_close_brace(css: &str, open: usize) -> Option<usize> {
    let bytes = css.as_bytes();
    let mut index = open + 1;
    let mut depth = 1usize;
    let mut quote = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index = skip_css_comment(bytes, index)?;
            continue;
        }
        if let Some(delimiter) = quote {
            if byte == b'\\' {
                index = (index + 2).min(bytes.len());
                continue;
            }
            if byte == delimiter {
                quote = None;
            }
        } else {
            match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(index);
                    }
                }
                _ => {}
            }
        }
        index += 1;
    }
    None
}

fn skip_css_comment(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start + 2;
    while index + 1 < bytes.len() {
        if bytes[index] == b'*' && bytes[index + 1] == b'/' {
            return Some(index + 2);
        }
        index += 1;
    }
    None
}

fn is_safe_css_selector(selector: &str) -> bool {
    !selector.is_empty()
        && selector.len() <= 4096
        && !selector
            .chars()
            .any(|character| character.is_control() || matches!(character, '<' | '>' | '\\' | '@'))
}

fn is_safe_media_rule(rule: &str) -> bool {
    let Some(condition) = rule.strip_prefix("@media") else {
        return false;
    };
    !condition.trim().is_empty()
        && condition.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || character.is_ascii_whitespace()
                || matches!(
                    character,
                    '-' | '_' | ':' | '(' | ')' | '.' | ',' | '%' | '/'
                )
        })
}

fn sanitize_css_declarations(declarations: &str) -> String {
    let escaped = declarations
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let input = format!("<span style=\"{escaped}\"></span>");
    let mut sanitizer = HtmlSanitizer::default();
    sanitizer
        .add_generic_attributes(&["style"])
        .filter_style_properties(allowed_style_properties())
        .url_schemes(HashSet::new())
        .url_relative(ammonia::UrlRelative::Deny);
    let clean = sanitizer.clean(&input).to_string();
    let Some(captures) = RE_STYLE_ATTRIBUTE.captures(&clean) else {
        return String::new();
    };
    let style = decode_style_attribute(&captures[1]);
    let lowercase = style.to_ascii_lowercase();
    if style
        .chars()
        .any(|character| matches!(character, '<' | '>'))
        || lowercase.contains("url(")
        || lowercase.contains("expression(")
        || lowercase.contains("-moz-binding")
    {
        String::new()
    } else {
        style
    }
}

fn protect_rgba_functions(css: &str, protected_values: &mut HashMap<String, String>) -> String {
    let mut protected = String::with_capacity(css.len());
    let mut cursor = 0;
    for captures in RE_RGBA_FUNCTION.captures_iter(css) {
        let Some(function) = captures.get(0) else {
            continue;
        };
        protected.push_str(&css[cursor..function.start()]);
        let placeholder = format!("photonmailrgba{}", protected_values.len());
        protected_values.insert(placeholder.clone(), function.as_str().to_owned());
        protected.push_str(&placeholder);
        cursor = function.end();
    }
    protected.push_str(&css[cursor..]);
    protected
}

fn restore_css_values(css: &str, protected_values: &HashMap<String, String>) -> String {
    protected_values
        .iter()
        .fold(css.to_owned(), |css, (placeholder, value)| {
            css.replace(placeholder, value)
        })
}

fn restore_style_attribute_values(
    html: &mut String,
    protected_values: &Arc<Mutex<HashMap<String, String>>>,
) {
    let Ok(values) = protected_values.lock() else {
        return;
    };
    if values.is_empty() {
        return;
    }
    *html = RE_STYLE_ATTRIBUTE
        .replace_all(html, |captures: &regex::Captures<'_>| {
            format!("style=\"{}\"", restore_css_values(&captures[1], &values))
        })
        .into_owned();
}

fn decode_style_attribute(style: &str) -> String {
    style
        .replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&#x22;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn is_embedded_resource_reference(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    value.starts_with('#') || value.starts_with("cid:") || value.starts_with("data:")
}

fn is_web_resource_reference(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    value.starts_with("http://") || value.starts_with("https://") || value.starts_with("//")
}

fn is_private_network_reference(value: &str) -> bool {
    let value = value.trim();
    let lowercase = value.to_ascii_lowercase();
    let absolute = if value.starts_with("//") {
        format!("https:{value}")
    } else if lowercase.starts_with("http:") || lowercase.starts_with("https:") {
        value.to_string()
    } else {
        return false;
    };
    let Ok(url) = Url::parse(&absolute) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
    {
        return true;
    }

    let ip_host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(&host);
    ip_host
        .parse::<IpAddr>()
        .is_ok_and(|address| match address {
            IpAddr::V4(address) => {
                address.is_private()
                    || address.is_loopback()
                    || address.is_link_local()
                    || address.is_unspecified()
                    || address.is_broadcast()
                    || address.is_multicast()
            }
            IpAddr::V6(address) => {
                address.is_loopback()
                    || address.is_unique_local()
                    || address.is_unicast_link_local()
                    || address.is_unspecified()
                    || address.is_multicast()
                    || address.to_ipv4_mapped().is_some_and(|mapped| {
                        mapped.is_private()
                            || mapped.is_loopback()
                            || mapped.is_link_local()
                            || mapped.is_unspecified()
                            || mapped.is_broadcast()
                            || mapped.is_multicast()
                    })
            }
        })
}

fn safe_external_url(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    matches!(parsed.scheme(), "http" | "https" | "mailto").then(|| parsed.to_string())
}

fn normalized_content_id(value: &str) -> String {
    let decoded = html_escape::decode_html_entities(value);
    let value = decoded.trim();
    let value = value
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("cid:"))
        .map_or(value, |_| &value[4..]);
    value
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_ascii_lowercase()
}

fn inline_image_attachment(attachment: &AttachmentInfo) -> Option<(&str, &[u8])> {
    let content_id = attachment.content_id.as_deref()?;
    if !attachment
        .content_type
        .to_ascii_lowercase()
        .starts_with("image/")
    {
        return None;
    }
    Some((content_id, attachment.data.as_deref()?))
}

fn inline_attachment_urls(
    attachments: &[AttachmentInfo],
    mail_idx: usize,
) -> HashMap<String, String> {
    attachments
        .iter()
        .enumerate()
        .filter_map(|(att_idx, attachment)| {
            let (content_id, _) = inline_image_attachment(attachment)?;
            let content_id = normalized_content_id(content_id);
            (!content_id.is_empty()).then(|| (content_id, attachment_image_url(mail_idx, att_idx)))
        })
        .collect()
}

fn cache_inline_attachment_images(attachments: &[AttachmentInfo], mail_idx: usize) {
    let cache = ResourceCache::get();
    for (att_idx, attachment) in attachments.iter().enumerate() {
        let Some((_, data)) = inline_image_attachment(attachment) else {
            continue;
        };
        let url = Url::parse(&attachment_image_url(mail_idx, att_idx))
            .expect("attachment image URL should be valid");
        if cache.read(&url).is_none() {
            cache.set(url, data.to_vec().into());
        }
    }
}

fn rewrite_inline_attachment_sources(html: &str, urls: &HashMap<String, String>) -> String {
    RE_IMG_TAG
        .replace_all(html, |captures: &regex::Captures<'_>| {
            let image = &captures[0];
            let source = RE_HTML_ATTRIBUTE
                .captures_iter(image)
                .find(|attribute| attribute[1].eq_ignore_ascii_case("src"))
                .and_then(|attribute| {
                    attribute
                        .get(2)
                        .or_else(|| attribute.get(3))
                        .or_else(|| attribute.get(4))
                })
                .map(|source| normalized_content_id(source.as_str()));
            let Some(url) = source.and_then(|source| urls.get(&source)) else {
                return image.to_owned();
            };
            RE_IMG_SOURCE
                .replace(image, format!("src=\"{url}\""))
                .into_owned()
        })
        .into_owned()
}

/// A secure HTML viewer component for rendering email bodies.
/// Wraps `HtmlViewer` with pre-sanitization, security warnings, link click interception,
/// and pointer cursor on hover over links.
#[derive(PartialEq)]
pub struct SecureHtmlViewer {
    pub html: String,
    /// Sender address displayed in the confirmation dialog and optional sender preference.
    pub sender_email: String,
    /// Shared app state for link dialog and preferences.
    pub state: AppState,
    /// Index of the message being shown when its HTML contains the quote-button spacer
    /// (see `mail::quoting::prepare_html_quotes`). The native "..." button is drawn over the
    /// spacer and flips this message in `AppState::quoted_expanded`.
    pub quote_toggle_idx: Option<usize>,
    /// MIME image parts that can be resolved from `cid:` references in this message.
    pub inline_attachments: Vec<AttachmentInfo>,
    /// Message index used to give cached attachment resources unique URLs.
    pub mail_idx: Option<usize>,
}

impl Component for SecureHtmlViewer {
    fn render(&self) -> impl IntoElement {
        let html = self.html.clone();
        let sender_email = self.sender_email.clone();
        let state = self.state;
        let quote_toggle_idx = self.quote_toggle_idx;
        let inline_attachments = self.inline_attachments.clone();
        let mail_idx = self.mail_idx;
        let remote_content_allowed = use_state(|| false);
        let tracking_pixels_allowed = use_state(|| false);
        let mut show_privacy_explanation = use_state(|| false);
        let privacy_tooltip_position = use_state(|| (0.0_f32, 0.0_f32));

        // Sanitize the HTML content
        let html_for_analysis = html.clone();
        let state_for_analysis = state;
        let analysis = use_memo(move || {
            let settings = state_for_analysis.settings.read();
            sanitize_html_with_policy_and_theme(
                &html_for_analysis,
                false,
                false,
                settings.theme,
                settings.force_dark_email_rendering,
            )
        });
        let settings = state.settings.read();
        let allow_remote = !settings.block_remote_images || *remote_content_allowed.read();
        let allow_tracking_pixels =
            !settings.block_tracking_pixels || *tracking_pixels_allowed.read();
        let sanitized_ref = analysis.read();
        let suspicious_links = sanitized_ref.suspicious_links.clone();
        let tracking_pixels_blocked = if allow_tracking_pixels {
            0
        } else {
            sanitized_ref.tracking_pixels_blocked
        };

        let inline_urls = mail_idx
            .map(|mail_idx| {
                cache_inline_attachment_images(&inline_attachments, mail_idx);
                inline_attachment_urls(&inline_attachments, mail_idx)
            })
            .unwrap_or_default();
        let sanitized = rewrite_inline_attachment_sources(&sanitized_ref.sanitized, &inline_urls);
        let remote_resources_blocked = if allow_remote {
            tracking_pixels_blocked
        } else if allow_tracking_pixels {
            sanitized_ref
                .remote_resources_blocked
                .saturating_sub(sanitized_ref.tracking_pixels_blocked)
        } else {
            sanitized_ref.remote_resources_blocked
        };

        let has_warnings = remote_resources_blocked > 0 || tracking_pixels_blocked > 0;

        // Initialize the HtmlHandle with the sanitized HTML.
        // When the email changes, the parent keys this component by the mail index,
        // forcing a full remount so use_hook runs again with the new HTML.
        let mut handle = use_html(|| HtmlSource::html(sanitized.clone()));
        let mut rendered_html = use_state(|| sanitized.clone());
        if *rendered_html.read() != sanitized {
            handle.replace_html(sanitized.clone());
            rendered_html.set(sanitized.clone());
        }
        handle.set_navigation_interception(true);
        handle.allow_remote_content(allow_remote, allow_tracking_pixels);

        // Watch for link clicks without navigating away from the email document.
        // Use create_sync so the first run is immediate and establishes reactive deps right away.
        use_hook(|| {
            let mut handle = handle;
            let sender_email = sender_email.clone();
            let mut dialog_url = state.link_dialog_url.clone();
            let mut dialog_sender = state.link_dialog_sender.clone();
            let mut dialog_concern = state.link_dialog_concern.clone();
            let mut dialog_open = state.link_dialog_open.clone();
            let link_prefs = state.link_prefs.clone();
            let suspicious_links = suspicious_links.clone();

            Effect::create_sync(move || {
                let url = match handle.take_intercepted_navigation() {
                    Some(u) => u,
                    None => return,
                };

                let Some(url) = safe_external_url(&url) else {
                    return;
                };

                let concern = suspicious_links.get(&url).copied();
                let skip_confirmation = link_prefs.read().should_skip(&sender_email);
                if skip_confirmation && concern.is_none() {
                    dialog_concern.set(None);
                    let _ = open::that(&url);
                    return;
                }

                // Show the dialog via app state
                dialog_url.set(url.clone());
                dialog_sender.set(sender_email.clone());
                dialog_concern.set(concern);
                dialog_open.set(true);
            });
        });

        let mut viewer = HtmlViewer::new(handle).height(Size::flex(1.));
        if quote_toggle_idx.is_some() {
            // Report where the spacer is so the native button can be drawn over it
            viewer = viewer.track(crate::mail::quoting::ANCHOR_ID);
        }

        let mut col = rect()
            .height(Size::fill())
            .width(Size::fill())
            .vertical()
            .content(Content::Flex)
            .cursor(handle.cursor_icon())
            .on_mouse_move({
                let h = handle;
                move |e: Event<MouseEventData>| {
                    let x = e.element_location.x as f32;
                    let y = e.element_location.y as f32;
                    h.mouse_move(x, y);
                }
            })
            .child(viewer);

        // Native "..." button, drawn over the spacer at the end of the new content.
        if let (Some(idx), Some(anchor)) = (quote_toggle_idx, handle.anchor_rect()) {
            col = col.child(
                rect()
                    .position(Position::new_absolute().top(anchor.y).left(anchor.x))
                    .width(Size::px(anchor.width))
                    .height(Size::px(anchor.height))
                    .horizontal()
                    .cross_align(Alignment::Center)
                    .child(QuoteToggle {
                        state,
                        mail_idx: idx,
                    }),
            );
        }

        if has_warnings {
            let warning_text = format!(
                "{} remote resource{} blocked; {} likely tracking pixel{} blocked",
                remote_resources_blocked,
                if remote_resources_blocked == 1 {
                    ""
                } else {
                    "s"
                },
                tracking_pixels_blocked,
                if tracking_pixels_blocked == 1 {
                    ""
                } else {
                    "s"
                }
            );
            let warning_details = rect().width(Size::flex(1.)).vertical().spacing(4.).child(
                paragraph()
                    .width(Size::fill())
                    .span(warning_text)
                    .color(DARK.warning)
                    .font_size(11.),
            );
            let root_size = *Platform::get().current_window().root_size.read();
            let (pointer_x, pointer_y) = privacy_tooltip_position();
            let tooltip_width = (root_size.width - 32.).min(260.).max(0.);
            let max_tooltip_x = (root_size.width - tooltip_width - 24.).max(8.);
            let tooltip_x = if pointer_x + 14. <= max_tooltip_x {
                pointer_x + 14.
            } else {
                pointer_x - tooltip_width - 30.
            }
            .clamp(8., max_tooltip_x);
            let tooltip_height = 48.;
            let max_tooltip_y = (root_size.height - tooltip_height - 8.).max(8.);
            let tooltip_y = if pointer_y + 10. + tooltip_height <= root_size.height - 8. {
                pointer_y + 10.
            } else {
                pointer_y - tooltip_height - 8.
            }
            .clamp(8., max_tooltip_y);
            let mut privacy_info = rect()
                .width(Size::px(24.))
                .height(Size::px(24.))
                .center()
                .on_pointer_enter(move |_| show_privacy_explanation.set(true))
                .on_pointer_leave(move |_| show_privacy_explanation.set(false))
                .on_pointer_move({
                    let mut position = privacy_tooltip_position.clone();
                    move |e: Event<PointerEventData>| {
                        let pointer = e.global_location();
                        position.set((pointer.x as f32, pointer.y as f32));
                    }
                })
                .child(icon(INFO, 16., DARK.warning));
            if show_privacy_explanation() {
                privacy_info = privacy_info.child(
                    rect()
                        .layer(Layer::Overlay)
                        .position(
                            Position::new_global()
                                .top(tooltip_y)
                                .left(tooltip_x),
                        )
                        .width(Size::px(tooltip_width))
                        .padding(8.)
                        .corner_radius(6.)
                        .background(DARK.panel)
                        .child(
                            label()
                                .text("Loading remote content may reveal your IP address and that you opened this message.")
                                .color(DARK.text)
                                .font_size(11.),
                        ),
                );
            }
            let mut warning_actions = rect()
                .horizontal()
                .spacing(8.)
                .cross_align(Alignment::Center);

            if !allow_remote {
                let mut remote_content_allowed = remote_content_allowed.clone();
                warning_actions = warning_actions.child(
                    rect()
                        .padding((3., 8., 3., 8.))
                        .corner_radius(4.)
                        .background(DARK.hover_strong)
                        .cursor(CursorIcon::Pointer)
                        .on_press(move |_| remote_content_allowed.set(true))
                        .child(
                            label()
                                .text("Load remote content")
                                .color(DARK.text)
                                .font_size(11.),
                        ),
                );
            }
            if !allow_tracking_pixels && tracking_pixels_blocked > 0 {
                let mut tracking_pixels_allowed = tracking_pixels_allowed.clone();
                warning_actions = warning_actions.child(
                    rect()
                        .padding((3., 8., 3., 8.))
                        .corner_radius(4.)
                        .background(DARK.hover_strong)
                        .cursor(CursorIcon::Pointer)
                        .on_press(move |_| tracking_pixels_allowed.set(true))
                        .child(
                            label()
                                .text("Show tracking pixels")
                                .color(DARK.text)
                                .font_size(11.),
                        ),
                );
            }
            let warning = rect()
                .width(Size::fill())
                .padding((6., 10., 6., 10.))
                .corner_radius(6.)
                .background(DARK.warning_bg)
                .horizontal()
                .content(Content::Flex)
                .spacing(8.)
                .cross_align(Alignment::Center)
                .child(privacy_info)
                .child(warning_details)
                .child(warning_actions);
            col = col.child(warning);
        }

        col
    }
}

/// Confirmation dialog shown when a link in an HTML email is clicked.
/// Renders inside Freya's Popup component, which handles overlay, centering, and z-order.
#[derive(PartialEq)]
pub struct LinkConfirmDialog {
    pub state: AppState,
}

impl Component for LinkConfirmDialog {
    fn render(&self) -> impl IntoElement {
        let state = self.state;
        let url = state.link_dialog_url.read().clone();
        let sender = state.link_dialog_sender.read().clone();
        let concern = *state.link_dialog_concern.read();
        let always_open = use_state(|| false);
        let sender_open = use_state(|| false);

        let close_dialog = {
            let mut dialog_open = state.link_dialog_open.clone();
            let mut dialog_url = state.link_dialog_url.clone();
            let mut dialog_sender = state.link_dialog_sender.clone();
            let mut dialog_concern = state.link_dialog_concern.clone();
            EventHandler::new(move |_| {
                dialog_open.set(false);
                dialog_url.set(String::new());
                dialog_sender.set(String::new());
                dialog_concern.set(None);
            })
        };

        let open_link = {
            let url = url.clone();
            let mut link_prefs = state.link_prefs.clone();
            let mut dialog_open = state.link_dialog_open.clone();
            let mut dialog_url = state.link_dialog_url.clone();
            let mut dialog_sender = state.link_dialog_sender.clone();
            let mut dialog_concern = state.link_dialog_concern.clone();
            let always_open = always_open.clone();
            let sender_open = sender_open.clone();
            let sender = sender.clone();
            EventHandler::new(move |_| {
                let ao = *always_open.read();
                let so = *sender_open.read();
                if concern.is_none() && (ao || so) {
                    {
                        let mut prefs = link_prefs.write();
                        if ao {
                            prefs.set_always_open();
                        }
                        if so {
                            prefs.trust_sender(&sender);
                        }
                    }
                    link_prefs.read().save_to_disk();
                }
                dialog_open.set(false);
                dialog_url.set(String::new());
                dialog_sender.set(String::new());
                dialog_concern.set(None);
                if let Some(url) = safe_external_url(&url) {
                    let _ = open::that(url);
                }
            })
        };

        // Dialog card with grainy texture matching the rest of the app
        rect()
            .width(Size::px(480.))
            .corner_radius(12.)
            .background(grain::dialog())
            .padding(20.)
            .vertical()
            .spacing(14.)
            .child(
                // Title
                label()
                    .text(if concern.is_some() {
                        "Potentially Deceptive Link"
                    } else {
                        "Open External Link?"
                    })
                    .font_size(16.)
                    .font_weight(FontWeight::BOLD)
                    .color(DARK.text),
            )
            .child(
                // Warning message
                label()
                    .text(if concern.is_some() {
                        "This link has a characteristic commonly used to disguise its destination:"
                            .to_string()
                    } else {
                        format!("This email from {} contains an external link:", sender)
                    })
                    .font_size(13.)
                    .color(if concern.is_some() {
                        (255, 180, 90)
                    } else {
                        DARK.muted
                    }),
            )
            .maybe_child(concern.map(|concern| {
                label()
                    .text(concern.description())
                    .font_size(12.)
                    .color((255, 180, 90))
            }))
            .maybe_child((!sender.trim().is_empty()).then(|| {
                label()
                    .text("The message's From address is not authenticated.")
                    .font_size(11.)
                    .color(DARK.muted)
            }))
            .child(
                // Full URL display
                rect()
                    .width(Size::fill())
                    .padding(10.)
                    .corner_radius(6.)
                    .background(DARK.hover)
                    .child(label().text(url.clone()).font_size(12.).color(DARK.accent)),
            )
            .maybe_child((concern.is_none() && !sender.trim().is_empty()).then(|| {
                link_preference_option("Do not show again for this sender", sender_open.clone())
            }))
            .maybe_child(concern.is_none().then(|| {
                link_preference_option("Do not show again (all senders)", always_open.clone())
            }))
            .child(
                // Divider
                rect()
                    .width(Size::fill())
                    .height(Size::px(1.))
                    .background(DARK.divider),
            )
            .child(
                // Buttons
                rect()
                    .horizontal()
                    .spacing(10.)
                    .content(Content::Flex)
                    .child(
                        // Cancel button
                        rect()
                            .padding((8., 18., 8., 18.))
                            .corner_radius(6.)
                            .background(DARK.hover)
                            .cursor(CursorIcon::Pointer)
                            .on_press(close_dialog.clone())
                            .child(label().text("Cancel").font_size(13.).color(DARK.text)),
                    )
                    .child(
                        // Open button
                        rect()
                            .padding((8., 18., 8., 18.))
                            .corner_radius(6.)
                            .background(DARK.accent)
                            .cursor(CursorIcon::Pointer)
                            .on_press(open_link)
                            .child(
                                label()
                                    .text("Open Link")
                                    .font_size(13.)
                                    .font_weight(FontWeight::BOLD)
                                    .color((255, 255, 255)),
                            ),
                    ),
            )
    }
}

fn link_preference_option(text: &'static str, checked: State<bool>) -> Element {
    let is_checked = *checked.read();
    let mut checked_state = checked;
    rect()
        .horizontal()
        .spacing(8.)
        .cross_align(Alignment::Center)
        .cursor(CursorIcon::Pointer)
        .on_press(move |_event: Event<freya::prelude::PressEventData>| {
            checked_state.set(!checked_state());
        })
        .child(
            rect()
                .width(Size::px(18.))
                .height(Size::px(18.))
                .corner_radius(4.)
                .border(freya::prelude::Border::new().width(1.5).fill(DARK.muted))
                .background(if is_checked {
                    DARK.accent
                } else {
                    (30, 30, 40)
                })
                .center()
                .child(if is_checked {
                    label()
                        .text("✓")
                        .color((255, 255, 255))
                        .font_size(12.)
                        .font_weight(FontWeight::BOLD)
                } else {
                    label().text("")
                }),
        )
        .child(label().text(text).font_size(12.).color(DARK.muted))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image_attachment(content_id: Option<&str>, content_type: &str) -> AttachmentInfo {
        AttachmentInfo {
            name: "inline-image".to_string(),
            size: 4,
            content_type: content_type.to_string(),
            data: Some(vec![1, 2, 3, 4]),
            content_id: content_id.map(str::to_string),
        }
    }

    #[test]
    fn cid_images_are_resolved_from_attachments_without_enabling_remote_images() {
        let attachments = vec![image_attachment(Some("Logo&1@example.test"), "image/png")];
        let analysis = sanitize_html(concat!(
            "<img src='CID:Logo&amp;1@example.test' alt='logo'>",
            "<img src='https://images.example.test/banner.png' alt='remote'>",
        ));
        let urls = inline_attachment_urls(&attachments, 7);
        let rendered = rewrite_inline_attachment_sources(&analysis.sanitized, &urls);

        assert_eq!(analysis.remote_resources_blocked, 1);
        assert!(rendered.contains("src=\"http://localhost/attachment/7/0\""));
        assert!(
            rendered.contains("data-photon-remote-src=\"https://images.example.test/banner.png\"")
        );
        assert!(!rendered.contains("src=\"cid:"));
    }

    #[test]
    fn only_matching_image_attachments_are_used_for_cid_sources() {
        let attachments = vec![
            image_attachment(Some("text@example.test"), "text/plain"),
            image_attachment(None, "image/png"),
        ];
        let urls = inline_attachment_urls(&attachments, 3);
        let html = "<img src=\"cid:text@example.test\"><img src=\"cid:missing@example.test\">";
        let rendered = rewrite_inline_attachment_sources(html, &urls);

        assert!(rendered.contains("src=\"cid:text@example.test\""));
        assert!(rendered.contains("src=\"cid:missing@example.test\""));
    }

    #[test]
    fn html5_sanitization_removes_obfuscated_active_markup_without_rewriting_text() {
        let html = concat!(
            "<p>javascript: is mentioned as plain text.</p>",
            "<SCRIPT>script text should be removed</SCRIPT >",
            "<script>unclosed script text should also be removed",
            "<img/onerror=alert(1) src='x'>",
            "<img src=x onerror=alert(2)>",
            "<a href='javascript:alert(3)'>unsafe link</a>",
        );

        let sanitized = sanitize_html(html).sanitized.to_ascii_lowercase();

        assert!(sanitized.contains("javascript: is mentioned as plain text."));
        assert!(!sanitized.contains("script text"));
        assert!(!sanitized.contains("onerror"));
        assert!(!sanitized.contains("href=\"javascript:"));
    }

    #[test]
    fn sanitized_html_preserves_warnings_for_deceptive_links() {
        let analysis = sanitize_html(concat!(
            "<a href='https://evil.example/login'><strong>",
            "https://bank.example</strong></a>",
            "<a href='https://example.com'>Read more</a>",
        ));

        assert_eq!(
            analysis.suspicious_links.get("https://evil.example/login"),
            Some(&Concern::DifferentSite)
        );
        assert_eq!(analysis.suspicious_links.len(), 1);
    }

    #[test]
    fn remote_images_are_blocked_by_default_but_tracking_pixels_require_separate_opt_in() {
        let html = concat!(
            "<img src='https://tracker.example/pixel' width='1' alt='open tracker' data-id='abc' height='1'>",
            "<img src='https://example.test/collections/banner.png' width='500' height='120'>",
            "<img src='https://spacer.example/spacer.gif' width='1' height='20'>",
        );

        let blocked = sanitize_html(html);
        let allowed = sanitize_html_with_policy(html, true, false);
        let trackers_only = sanitize_html_with_policy(html, false, true);
        let all_allowed = sanitize_html_with_policy(html, true, true);

        assert_eq!(blocked.remote_resources_blocked, 3);
        assert_eq!(blocked.tracking_pixels_blocked, 1);
        assert!(
            blocked
                .sanitized
                .contains("data-photon-remote-src=\"https://tracker.example/pixel\"")
        );
        assert!(blocked.sanitized.contains("data-photon-tracking=\"true\""));
        assert!(
            blocked
                .sanitized
                .contains("data-photon-remote-src=\"https://example.test/collections/banner.png\"")
        );
        assert_eq!(allowed.remote_resources_blocked, 1);
        assert_eq!(allowed.tracking_pixels_blocked, 1);
        assert!(
            allowed
                .sanitized
                .contains("data-photon-remote-src=\"https://tracker.example/pixel\"")
        );
        assert!(
            allowed
                .sanitized
                .contains("https://example.test/collections/banner.png")
        );
        assert!(
            allowed
                .sanitized
                .contains("https://spacer.example/spacer.gif")
        );
        assert_eq!(trackers_only.remote_resources_blocked, 2);
        assert_eq!(trackers_only.tracking_pixels_blocked, 0);
        assert!(
            trackers_only
                .sanitized
                .contains("https://tracker.example/pixel")
        );
        assert!(
            !trackers_only
                .sanitized
                .contains(" src=\"https://example.test/collections/banner.png\"")
        );
        assert_eq!(all_allowed.remote_resources_blocked, 0);
        assert_eq!(all_allowed.tracking_pixels_blocked, 0);
        assert!(
            all_allowed
                .sanitized
                .contains("https://tracker.example/pixel")
        );
    }

    #[test]
    fn hidden_remote_images_are_kept_blocked_with_remote_content_opted_in() {
        let html = "<img src='https://tracker.example/open?id=123' alt='hidden tracker' style='display:none' width='300' height='20'>";

        let allowed = sanitize_html_with_policy(html, true, false);

        assert_eq!(allowed.remote_resources_blocked, 1);
        assert_eq!(allowed.tracking_pixels_blocked, 1);
        assert!(
            allowed
                .sanitized
                .contains("data-photon-remote-src=\"https://tracker.example/open?id=123\"")
        );
        assert!(!allowed.sanitized.contains("hidden tracker"));
    }

    #[test]
    fn blocked_remote_images_do_not_expose_their_alt_text() {
        let analysis = sanitize_html(
            "<img src='https://cdn.example.test/logo.png' alt='LinkedIn' width='80' height='24'>",
        );

        assert_eq!(analysis.remote_resources_blocked, 1);
        assert!(
            analysis
                .sanitized
                .contains("data-photon-remote-src=\"https://cdn.example.test/logo.png\"")
        );
        assert!(!analysis.sanitized.contains("LinkedIn"));
        assert!(analysis.sanitized.contains("<img"));
    }

    #[test]
    fn blocked_remote_image_sources_are_preserved_for_later_opt_in() {
        let analysis = sanitize_html(
            "<img src='https://cdn.example.test/logo.png' alt='LinkedIn' width='80' height='24'>",
        );

        assert!(
            analysis
                .sanitized
                .contains("data-photon-remote-src=\"https://cdn.example.test/logo.png\"")
        );
        assert!(
            !analysis
                .sanitized
                .contains(" src=\"https://cdn.example.test/logo.png\"")
        );
        assert!(!analysis.sanitized.contains("LinkedIn"));
    }

    #[test]
    fn responsive_sizing_does_not_override_nested_email_tables() {
        let sanitized = sanitize_html(
            "<table width='600'><tr><td><table width='280'><tr><td>content</td></tr></table></td></tr></table>",
        )
            .sanitized;

        assert!(!sanitized.contains("img,table,video{max-width:100%!important}"));
        assert!(sanitized.contains("img,video{max-width:100%!important}"));
    }

    #[test]
    fn safe_email_stylesheets_are_kept_without_enabling_css_resources() {
        let html = concat!(
            "<style>",
            "body { width: 720px; max-width: 720px; margin: 0 auto; }",
            ".message { width: 720px; color: #333; background-image: url(https://tracker.example/bg); }",
            "@import url(https://tracker.example/import.css);",
            "@media screen and (max-width: 600px) { .message { max-width: 100%; } }",
            "</style><div class='message'>Message</div>"
        );

        let sanitized = sanitize_html(html).sanitized;

        assert!(sanitized.contains(".message"));
        assert!(sanitized.contains("width:720px"));
        assert!(sanitized.contains("color:#333"));
        assert!(sanitized.contains("@media screen and (max-width: 600px)"));
        assert!(sanitized.contains("max-width:100%"));
        assert!(!sanitized.contains("url("));
        assert!(!sanitized.contains("@import"));
        assert!(sanitized.contains("body{width:720px;max-width:720px;margin:0 auto}"));
        assert!(!sanitized.contains("html,body{width:100%!important"));
    }

    #[test]
    fn dark_text_is_lightened_without_inverting_backgroundless_emails() {
        let sanitized = sanitize_html("<p style=\"color:#111\">Message text</p>").sanitized;

        assert!(sanitized.contains("color:#b8b8b8"), "{sanitized}");
        assert!(
            sanitized.contains("html,body{color:#e5e7eb!important}"),
            "{sanitized}"
        );
        assert!(
            !sanitized.contains("html,body{background:#fff}"),
            "{sanitized}"
        );
        assert!(!sanitized.contains("filter:invert"), "{sanitized}");
    }

    #[test]
    fn dark_text_with_a_partial_background_gets_a_white_surface_in_dark_themes() {
        for theme in [ThemeMode::Dark, ThemeMode::Black] {
            let sanitized = sanitize_html_for_theme(
                concat!(
                    "<p style=\"color:#222\">Message text</p>",
                    "<a style=\"background:#2563eb;color:#fff\">Confirm</a>",
                ),
                theme,
            )
            .sanitized;

            assert!(
                sanitized.contains("html,body{background:#fff}"),
                "{sanitized}"
            );
            assert!(sanitized.contains("color:#222"), "{sanitized}");
            assert!(!sanitized.contains("html,body{color:"), "{sanitized}");
        }
    }

    #[test]
    fn header_bar_with_light_text_does_not_hide_dark_text_on_the_page() {
        let sanitized = sanitize_html(concat!(
        "<table bgcolor=\"#1a4480\" width=\"100%\"><tr><td style=\"color:#fff\">Agency</td></tr></table>",
        "<h1 style=\"color:#1a4480\">Title</h1>",
        "<table bgcolor=\"#fafafa\"><tr><td style=\"color:#111\">Body</td></tr></table>",
        "<span style=\"color:#fff\">a</span><span style=\"color:#fff\">b</span>",
        ))
            .sanitized;

        assert!(
            sanitized.contains("html,body{background:#fff}"),
            "{sanitized}"
        );
    }

    #[test]
    fn light_text_with_a_background_gets_no_white_surface_in_dark_themes() {
        let sanitized = sanitize_html(
            "<body style=\"background:#0b1020;color:#f5f5f5\"><p style=\"color:#eee\">Hi</p></body>",
        )
            .sanitized;

        assert!(
            !sanitized.contains("html,body{background:#fff}"),
            "{sanitized}"
        );
    }

    #[test]
    fn dark_scheme_emails_get_no_white_surface_in_dark_themes() {
        let sanitized = sanitize_html(
            "<style>html{color-scheme:dark;background:#000}.copy{color:#222}</style><p class=\"copy\">Text</p>",
        )
            .sanitized;

        assert!(
            !sanitized.contains("html,body{background:#fff}"),
            "{sanitized}"
        );
    }

    #[test]
    fn light_mode_keeps_backgroundless_email_text_dark_and_readable() {
        let sanitized =
            sanitize_html_for_theme("<p style=\"color:#fff\">Message text</p>", ThemeMode::Light)
                .sanitized;

        assert!(
            sanitized.contains("html,body{color:#20222b!important}"),
            "{sanitized}"
        );
        assert!(sanitized.contains("color:#2e2e2e"), "{sanitized}");
        assert!(!sanitized.contains("color:#e5e7eb"), "{sanitized}");
        assert!(
            sanitized.contains("html,body{background:#fff}"),
            "{sanitized}"
        );
    }

    #[test]
    fn light_mode_adjusts_dark_scheme_text_without_an_authored_background() {
        let sanitized = sanitize_html_for_theme(
            "<style>html{color-scheme:dark}.copy{color:#fff}</style><p class=\"copy\">Text</p>",
            ThemeMode::Light,
        )
        .sanitized;

        assert!(
            sanitized.contains("html,body{color:#20222b!important}"),
            "{sanitized}"
        );
        assert!(sanitized.contains("color:#2e2e2e"), "{sanitized}");
    }

    #[test]
    fn white_background_emails_keep_their_authored_background_and_text_colors() {
        let sanitized = sanitize_html(concat!(
            "<style>body{background-color:#fff}.copy{color:#222}</style>",
            "<body><p class=\"copy\">Message text</p></body>",
        ))
        .sanitized;

        assert!(sanitized.contains("background-color:#fff"), "{sanitized}");
        assert!(sanitized.contains("color:#222"), "{sanitized}");
        assert!(!sanitized.contains("html,body{color:"), "{sanitized}");
        assert!(!sanitized.contains("filter:invert"), "{sanitized}");
    }

    #[test]
    fn forced_dark_mode_recolors_surfaces_and_text_without_inverting_images_or_dark_designs() {
        let sanitized = sanitize_html_with_policy_and_theme(
            concat!(
                "<style>body{background:#fff}.copy{color:#111}.card{background:#101010;color:#f8f8f8}</style>",
                "<body bgcolor='white'><table bgcolor='white'><tr><td class='copy'>Text</td></tr></table>",
                "<div class='card'>Dark design</div>",
                "<span style='background-color:rgb(100%, 100%, 100%);color:rgba(0, 0, 0, .5)'>Colors</span>",
                "<img src='https://images.example.test/photo.png'></body>"
            ),
            false,
            false,
            ThemeMode::Light,
            true,
        )
        .sanitized;

        assert!(sanitized.contains("background:#2d2d2d"), "{sanitized}");
        assert!(sanitized.contains("bgcolor=\"#2d2d2d\""), "{sanitized}");
        assert!(sanitized.contains("color:#d2d2d2"), "{sanitized}");
        assert!(sanitized.contains("background:#101010"), "{sanitized}");
        assert!(sanitized.contains("color:#f8f8f8"), "{sanitized}");
        assert!(sanitized.contains("rgba(210, 210, 210, .5)"), "{sanitized}");
        assert!(
            sanitized.contains("data-photon-remote-src=\"https://images.example.test/photo.png\"")
        );
        assert!(!sanitized.contains("filter:invert"), "{sanitized}");

        assert_eq!(
            force_dark_color((255, 255, 255), DarkColorRole::Surface),
            Some((45, 45, 45))
        );
        let remapped_red = force_dark_color((255, 0, 0), DarkColorRole::Text).unwrap();
        assert!(remapped_red.0 > remapped_red.1);
        assert_eq!(remapped_red.1, remapped_red.2);
    }

    #[test]
    fn forced_dark_mode_only_adds_a_page_background_for_backgroundless_emails_in_light_theme() {
        for theme in [ThemeMode::Dark, ThemeMode::Black] {
            let sanitized = sanitize_html_with_policy_and_theme(
                "<p>Backgroundless message</p>",
                false,
                false,
                theme,
                true,
            )
            .sanitized;

            assert!(!sanitized.contains("html,body{background:"), "{sanitized}");
        }

        let sanitized = sanitize_html_with_policy_and_theme(
            "<p>Backgroundless message</p>",
            false,
            false,
            ThemeMode::Light,
            true,
        )
        .sanitized;
        assert!(
            sanitized.contains("html,body{background:#303238;color:#e5e7eb}"),
            "{sanitized}"
        );
    }

    #[test]
    fn common_inline_email_background_styles_survive_sanitization() {
        let sanitized = sanitize_html(concat!(
            "<body style=\"margin:0;padding:0;font-family:'Helvetica Neue',Arial,sans-serif; ",
            "background:linear-gradient(to bottom,#020617,#000000);color:#ededed\">",
            "<table style=\"background:linear-gradient(to bottom, rgba(30, 58, 138, 0.8), ",
            "rgba(15, 23, 42, 0.9)); border-radius:12px;overflow:hidden; ",
            "box-shadow:0 10px 40px rgba(0, 0, 0, 0.5)\">",
            "<a style=\"display:inline-block;padding:16px 48px;background:#2563eb;color:#fff; ",
            "text-decoration:none;border-radius:8px;box-shadow:0 4px 14px rgba(37,99,235,.4); ",
            "transition:background .2s\">Confirm</a></table></body>",
        ))
        .sanitized;

        assert!(sanitized.contains("body{margin:0;padding:0"), "{sanitized}");
        assert!(
            sanitized.contains("background:linear-gradient"),
            "{sanitized}"
        );
        assert!(sanitized.contains("rgba(30, 58, 138, 0.8)"), "{sanitized}");
        assert!(sanitized.contains("rgba(15, 23, 42, 0.9)"), "{sanitized}");
        assert!(sanitized.contains("box-shadow:0 10px 40px"), "{sanitized}");
        assert!(
            sanitized.contains("transition:background 0.2s"),
            "{sanitized}"
        );
        assert!(!sanitized.contains("photonmailrgba"), "{sanitized}");
        assert!(!sanitized.contains("filter:invert(1)"), "{sanitized}");
    }

    #[test]
    fn remote_css_and_non_web_link_schemes_are_removed() {
        let html = concat!(
            "<style>@import url('https://tracker.example/style.css');</style>",
            "<p style=\"background:URL(https://tracker.example/bg.png);color:#333\">text</p>",
            "<a href='file:///etc/passwd'>file</a>",
            "<a href='/relative/path'>relative</a>",
            "<a href='cid:embedded@example.test'>cid</a>",
            "<a href='mailto:someone@example.test'>mail</a>",
        );

        let sanitized = sanitize_html(html).sanitized;

        assert!(!sanitized.contains("tracker.example"));
        assert!(!sanitized.contains("file:///"));
        assert!(!sanitized.contains("href=\"/relative/path\""));
        assert!(!sanitized.contains("cid:embedded@example.test"));
        assert!(sanitized.contains("href=\"mailto:someone@example.test\""));
        assert!(sanitized.contains("color"));
    }

    #[test]
    fn explicitly_allowed_remote_content_still_cannot_reach_local_network_hosts() {
        let html = concat!(
            "<img src='http://127.0.0.1/private' alt='private server'>",
            "<img src='http://192.168.1.1/admin'>",
            "<img src='http://[::1]/private'>",
            "<img src='http://printer.local./status'>",
            "<img src='HTTPS://127.0.0.1./private'>",
            "<img srcset='https://cdn.example.com/image.png 1x, http://127.0.0.1/pixel 2x'>",
            "<img src='https://cdn.example.com/image.png'>",
        );

        let allowed = sanitize_html_with_policy(html, true, false);

        assert_eq!(allowed.remote_resources_blocked, 5);
        assert!(!allowed.sanitized.contains("127.0.0.1"));
        assert!(!allowed.sanitized.contains("private server"));
        assert!(!allowed.sanitized.contains("192.168.1.1"));
        assert!(!allowed.sanitized.contains("[::1]"));
        assert!(!allowed.sanitized.contains("printer.local"));
        assert!(!allowed.sanitized.contains("127.0.0.1."));
        assert!(!allowed.sanitized.contains("srcset"));
        assert!(
            allowed
                .sanitized
                .contains("https://cdn.example.com/image.png")
        );
    }

    #[test]
    fn style_injection_handles_uppercase_wrappers_and_doctype() {
        let sanitized = sanitize_html("<!DOCTYPE html><HTML><BODY>hello</BODY></HTML>").sanitized;

        assert!(sanitized.contains("<style>"));
        assert!(sanitized.contains("max-width:100%!important"));
        assert!(!sanitized.to_ascii_lowercase().contains("doctype"));
        assert!(sanitized.contains("hello"));
    }

    #[test]
    fn document_title_is_not_rendered_as_message_body_text() {
        let subject = "Hoffman Construction Company mentioned you in a comment.";
        let html = format!(
            "<!doctype html><html><head><title>{subject}</title></head><body><p>Message body</p></body></html>"
        );

        let sanitized = sanitize_html(&html).sanitized;

        assert!(!sanitized.contains(subject));
        assert!(sanitized.contains("Message body"));
    }

    #[test]
    fn hidden_preheader_styles_survive_sanitization() {
        let sanitized = sanitize_html(
            "<style>.preheader{display:none;max-height:0;max-width:0;overflow:hidden;opacity:0;visibility:hidden}</style><span class='preheader'>Hidden preview text</span><table><tr><td>Visible email</td></tr></table>",
        )
            .sanitized;

        assert!(sanitized.contains("display:none"));
        assert!(sanitized.contains("overflow:hidden"));
        assert!(sanitized.contains("opacity:0"));
        assert!(sanitized.contains("visibility:hidden"));
        assert!(sanitized.contains("Hidden preview text"));
        assert!(sanitized.contains("Visible email"));

        let inline_styled = sanitize_html(
            "<span style='display:none;max-height:0;max-width:0;overflow:hidden;opacity:0;visibility:hidden'>Inline preview text</span>",
        )
            .sanitized;
        assert!(inline_styled.contains("overflow:hidden"));
        assert!(inline_styled.contains("opacity:0"));
        assert!(inline_styled.contains("visibility:hidden"));
    }

    #[test]
    fn div_table_layouts_are_rewritten_to_flex_but_real_tables_are_untouched() {
        let sanitized = sanitize_html(
            "<div style='display:table;table-layout:fixed;width:100%'>\
             <div style='display:table-cell;vertical-align:top;width:50%'>Left</div>\
             <div style='display:table-cell;width:50%'>Right</div></div>\
             <table><tr><td style='display:table-cell;width:100%'>Cell</td></tr></table>\
             <div style='display:table-row'>Row</div>",
        )
        .sanitized;

        assert!(sanitized.contains("display:flex"));
        assert!(sanitized.contains("display:block"));
        assert!(sanitized.contains("display:table-row"));
        // The real <td> keeps table-cell.
        assert!(sanitized.contains("<td style=\"display:table-cell"));
        assert!(sanitized.contains("Left") && sanitized.contains("Right"));
    }

    #[test]
    fn centered_fixed_width_wrappers_are_clipped_unless_sender_set_overflow() {
        let sanitized = sanitize_html(
            "<div style='margin:0px auto;max-width:600px'>a</div>\
             <div style='margin:0 auto;max-width:600px;overflow:visible'>b</div>\
             <div style='max-width:100%'>c</div>",
        )
        .sanitized;

        assert!(sanitized.contains("max-width:600px;overflow:hidden"));
        assert!(sanitized.contains("overflow:visible"));
        assert_eq!(sanitized.matches("overflow:hidden").count(), 1);
    }

    #[test]
    fn table_spacing_styles_survive_and_default_spacing_is_zeroed() {
        let sanitized = sanitize_html(
            "<style>table,td{border-collapse:collapse;border-spacing:0}</style><table style='border-collapse:collapse'><tr><td>x</td></tr></table>",
        )
            .sanitized;

        assert!(sanitized.starts_with("<style>table{border-spacing:0}</style>"));
        assert!(sanitized.contains("border-collapse:collapse"));
    }

    #[test]
    fn forwarded_html_is_sanitized_and_link_launch_schemes_are_limited() {
        let forwarded = sanitize_forwarded_html(
            "<script>secret()</script><img src='https://tracker.example/pixel'><p>forward</p>",
        );

        assert!(!forwarded.contains("<script"));
        assert!(!forwarded.contains("tracker.example"));
        assert!(forwarded.contains("forward"));
        assert!(safe_external_url("https://example.com").is_some());
        assert!(safe_external_url("mailto:someone@example.com").is_some());
        assert!(safe_external_url("javascript:alert(1)").is_none());
        assert!(safe_external_url("file:///etc/passwd").is_none());
        assert!(safe_external_url("data:text/html,hi").is_none());
    }
}
