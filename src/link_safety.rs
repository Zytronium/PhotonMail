use std::{collections::HashMap, sync::LazyLock};

use regex::Regex;
use url::Url;

static RE_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<a\b([^>]*)>(.*?)</a\s*>").unwrap());
static RE_HREF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)(?:^|\s)href\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap()
});
static RE_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<[^>]*>").unwrap());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Concern {
    DifferentSite,
    Credentials,
    HiddenCharacters,
}

impl Concern {
    pub fn description(self) -> &'static str {
        match self {
            Self::DifferentSite => "The displayed address points to a different website.",
            Self::Credentials => {
                "This address contains a username or password that can disguise its destination."
            }
            Self::HiddenCharacters => "This link contains hidden or direction-changing characters.",
        }
    }
}

fn inspect(href: &str, text: &str) -> Option<Concern> {
    let url = Url::parse(href.trim()).ok()?;
    match url.scheme() {
        "http" | "https" if site_of(&url).is_none() => return None,
        "http" | "https" | "mailto" => {}
        _ => return None,
    }
    if href.chars().any(hidden)
        || text
            .chars()
            .any(|character| hidden(character) && !matches!(character, '\n' | '\r' | '\t'))
    {
        Some(Concern::HiddenCharacters)
    } else if !url.username().is_empty() || url.password().is_some() {
        Some(Concern::Credentials)
    } else {
        displayed_url(text)
            .filter(|shown| site_of(shown) != site_of(&url))
            .map(|_| Concern::DifferentSite)
    }
}

fn site_of(url: &Url) -> Option<&str> {
    let host = url.host_str()?;
    Some(psl::domain_str(host).unwrap_or(host).trim_end_matches('.'))
}

fn displayed_url(text: &str) -> Option<Url> {
    let text = text.trim();
    if text.chars().any(char::is_whitespace) {
        return None;
    }
    let url = Url::parse(text).ok().or_else(|| {
        (text.contains('.') && !text.contains('@'))
            .then(|| Url::parse(&format!("https://{text}")).ok())
            .flatten()
            .filter(|url| {
                url.host_str().is_some_and(|host| {
                    psl::suffix(host.as_bytes()).is_some_and(|suffix| suffix.is_known())
                })
            })
    })?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

fn hidden(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{00ad}'
                | '\u{061c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
        )
}

pub fn suspicious_links(html: &str) -> HashMap<String, Concern> {
    let mut suspicious = HashMap::new();
    for anchor in RE_LINK.captures_iter(html) {
        let Some(href) = RE_HREF.captures(&anchor[1]).and_then(|attribute| {
            attribute
                .get(1)
                .or_else(|| attribute.get(2))
                .or_else(|| attribute.get(3))
        }) else {
            continue;
        };
        let href = html_escape::decode_html_entities(href.as_str());
        let text = RE_TAG.replace_all(&anchor[2], "");
        let text = html_escape::decode_html_entities(&text);
        if let Some(concern) = inspect(&href, &text) {
            if let Ok(url) = Url::parse(&href) {
                suspicious.insert(url.to_string(), concern);
            }
        }
    }
    suspicious
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displayed_address_cannot_disguise_a_different_site() {
        assert_eq!(
            inspect("https://evil.example/login", "https://bank.example"),
            Some(Concern::DifferentSite)
        );
    }

    #[test]
    fn related_subdomains_and_ordinary_labels_are_not_suspicious() {
        for (href, text) in [
            ("https://login.example.co.uk/", "https://www.example.co.uk"),
            ("https://example.com/", "Read more"),
            ("https://example.com/", "example.com"),
            ("https://example.com/", "v1.0.8"),
            ("https://example.com/", "statement.pdf"),
        ] {
            assert_eq!(inspect(href, text), None, "{href}");
        }
    }

    #[test]
    fn credential_urls_and_hidden_characters_are_flagged() {
        assert_eq!(
            inspect("https://bank.example@evil.example/login", "Sign in"),
            Some(Concern::Credentials)
        );

        assert_eq!(
            inspect("https://example.com/\u{202e}fdp.exe", "Download"),
            Some(Concern::HiddenCharacters)
        );
    }

    #[test]
    fn suspicious_html_links_are_indexed_by_normalized_destination() {
        let links = suspicious_links(
            r#"<a href="https://evil.example/?x=1&amp;y=2"><strong>https://bank.example</strong></a>
               <a href="https://example.com">Read more</a>"#,
        );

        assert_eq!(
            links.get("https://evil.example/?x=1&y=2"),
            Some(&Concern::DifferentSite)
        );
        assert_eq!(links.len(), 1);
    }
}
