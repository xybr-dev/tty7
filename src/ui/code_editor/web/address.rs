//! The rules for web tabs: which addresses open in one, how an address is
//! shown and which keys drive the page. No webview in here, so all of it is
//! built and tested everywhere.

use url::{Host, Url};

/// Anything longer is not a link someone means to follow.
const MAX_URL: usize = 8 * 1024;
const MAX_TITLE: usize = 80;

/// What becomes of a navigation a page asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Navigation {
    /// It goes ahead in the page.
    Stay,
    /// Handed to whatever opens such links outside.
    Browse,
    Refuse,
}

/// `url` in its normal spelling, when a web tab may be asked to open it.
pub(crate) fn accept(url: &str) -> Option<String> {
    if url.len() > MAX_URL || url.chars().any(char::is_control) {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    (is_web(&parsed) && !own_pages(&parsed)).then(|| parsed.into())
}

/// Whether `url` is an http or https address at all.
pub(crate) fn is_web_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| is_web(&u))
}

fn is_web(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host().is_some()
}

/// The origins file pages are served from, which the web must never reach.
fn own_pages(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| host.starts_with("tty7page."))
}

/// Where a web tab's page may go by itself or by a click in it.
pub(crate) fn navigation(url: &str, clicked: bool) -> Navigation {
    if url == "about:blank" {
        return Navigation::Stay;
    }
    let Ok(parsed) = Url::parse(url) else {
        return Navigation::Refuse;
    };
    match parsed.scheme() {
        "http" | "https" if !own_pages(&parsed) => Navigation::Stay,
        "mailto" | "tel" if clicked => Navigation::Browse,
        _ => Navigation::Refuse,
    }
}

/// What becomes of a window a page asks for: `Stay` is a new web tab.
pub(crate) fn popup(url: &str, clicked: bool) -> Navigation {
    match clicked {
        true => navigation(url, true),
        false => Navigation::Refuse,
    }
}

/// `url` without any `user:password@`, which is never shown or kept.
pub(crate) fn without_userinfo(url: &str) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return url.to_string();
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return url.to_string();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.into()
}

/// Whether two addresses are the same document.
pub(crate) fn same(a: &str, b: &str) -> bool {
    let document = |url: &str| {
        Url::parse(url).ok().map(|mut u| {
            u.set_fragment(None);
            u
        })
    };
    match (document(a), document(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// An address in the pieces the header row draws.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Shown {
    pub(crate) scheme: String,
    /// In punycode, so a lookalike name does not pass for another.
    pub(crate) host: String,
    /// The port, path, query and fragment.
    pub(crate) rest: String,
    /// Plain http to somewhere other than this machine.
    pub(crate) insecure: bool,
}

pub(crate) fn display(url: &str) -> Shown {
    let whole = || Shown {
        scheme: String::new(),
        host: url.to_string(),
        rest: String::new(),
        insecure: false,
    };
    let Ok(parsed) = Url::parse(url) else {
        return whole();
    };
    let (Some(host), Some(name)) = (parsed.host(), parsed.host_str()) else {
        return whole();
    };
    let mut rest = String::new();
    if let Some(port) = parsed.port() {
        rest = format!(":{port}");
    }
    rest.push_str(&parsed[url::Position::BeforePath..]);
    Shown {
        scheme: format!("{}://", parsed.scheme()),
        host: name.to_string(),
        rest,
        insecure: parsed.scheme() == "http" && !loopback(&host),
    }
}

fn loopback(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(name) => {
            let name = name.strip_suffix('.').unwrap_or(name);
            name == "localhost" || name.ends_with(".localhost")
        }
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// A page's title fit for a tab: no control or direction-changing characters,
/// and not unbounded.
pub(crate) fn clean_title(title: &str) -> String {
    let kept: String = title
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    kept.trim().chars().take(MAX_TITLE).collect()
}

/// The scheme, host and port of `url`, for telling one server from another.
pub(crate) fn origin(url: &str) -> String {
    Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageCommand {
    Reload,
    Stop,
    Back,
    Forward,
}

/// The browser keys a web tab answers, by Windows virtual key.
pub(crate) fn page_command(key: u32, control: bool, shift: bool, alt: bool) -> Option<PageCommand> {
    match (key, control, shift, alt) {
        // F5, Ctrl+R.
        (0x74, false, false, false) | (0x52, true, false, false) => Some(PageCommand::Reload),
        // Alt+Left, Alt+Right.
        (0x25, false, false, true) => Some(PageCommand::Back),
        (0x27, false, false, true) => Some(PageCommand::Forward),
        _ => None,
    }
}

#[cfg(test)]
#[path = "address/tests.rs"]
mod tests;
