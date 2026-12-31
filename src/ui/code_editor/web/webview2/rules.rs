//! What a page may read, where it may go and which keys stay with it. No
//! webview in here, so all of it can be tested.

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use tty7_core::host::Host;
use wry::http::{Method, Request, Response, header};

use super::super::address::Navigation;

/// The protocol pages are served by. WebView2 knows it as
/// `http://tty7page.<host>`.
pub(super) const SCHEME: &str = "tty7page";

#[path = "rules/video.rs"]
mod video;
pub(crate) use video::video_site;

const MAX_BYTES: u64 = 128 * 1024 * 1024;

/// One page's files and its address.
#[derive(Clone, Debug)]
pub(crate) struct Site {
    /// Canonical project root, or the exact file for a video.
    root: PathBuf,
    /// A player serves one file only, never the folder around it.
    video: Option<&'static str>,
    /// Named after the root, so pages of different folders do not share
    /// storage. Ends in `.localhost`, which no network resolves elsewhere.
    host: String,
    pub(super) origin: String,
    pub(super) url: String,
}

/// Finds what to serve for `file`, and where it then is.
pub(crate) fn locate(host: &dyn Host, file: &Path) -> Result<Site, String> {
    let file = host.canonicalize(file).map_err(|e| e.to_string())?;
    let home =
        std::env::var_os("USERPROFILE").and_then(|home| host.canonicalize(Path::new(&home)).ok());
    let root = choose_root(host, &file, home.as_deref())?;
    Ok(site(root, &file))
}

fn site(root: PathBuf, file: &Path) -> Site {
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    let label = tty7_core::host::fnv1a64(root.as_os_str().as_encoded_bytes());
    let name = format!("r{label:x}.localhost");
    let origin = format!("http://{SCHEME}.{name}");
    let mut url = origin.clone();
    for part in file.strip_prefix(&root).unwrap_or(file).components() {
        url.push('/');
        url.extend(utf8_percent_encode(
            &part.as_os_str().to_string_lossy(),
            KEEP,
        ));
    }
    Site {
        root,
        video: None,
        host: name,
        origin,
        url,
    }
}

fn hidden(part: &std::ffi::OsStr) -> bool {
    part.as_encoded_bytes().starts_with(b".")
}

/// Every step a plain name that does not start with a dot.
fn plain(path: &Path) -> bool {
    path.components()
        .all(|c| matches!(c, Component::Normal(part) if !hidden(part)))
}

/// The nearest folder with a `.git` above `file`, otherwise its own. The home
/// folder and a drive are never taken for a project, though a repository of
/// dot files often makes them look like one.
fn choose_root(host: &dyn Host, file: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    let own = file.parent().ok_or("not a file")?;
    let repo = own
        .ancestors()
        .find(|dir| host.exists(&dir.join(".git")))
        .filter(|dir| Some(*dir) != home && dir.parent().is_some())
        // A page inside a dot folder could not be served from above it.
        .filter(|dir| file.strip_prefix(dir).is_ok_and(plain));
    Ok(repo.unwrap_or(own).to_path_buf())
}

/// The file a request path names, if it names one inside the root that may be
/// read.
fn resolve(host: &dyn Host, root: &Path, path: &str) -> Option<PathBuf> {
    let path = percent_decode_str(path.strip_prefix('/')?)
        .decode_utf8()
        .ok()?;
    // Drive letters and alternate data streams both need a colon.
    if path.contains(['\\', '\0', ':']) {
        return None;
    }
    let mut file = root.to_path_buf();
    for part in path.split('/') {
        // Empty is an absolute path or a folder; a leading dot is `.`, `..`,
        // `.env`, `.git`.
        if part.is_empty() || part.starts_with('.') {
            return None;
        }
        file.push(part);
    }
    // Asked again of where it really is: a link, a junction or a short name
    // (`GIT~1`) can lead out of the root or into a hidden folder.
    let real = host.canonicalize(&file).ok()?;
    plain(real.strip_prefix(root).ok()?).then_some(real)
}

fn content_type(path: &Path, bytes: &[u8]) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        // A header's charset overrides the page's own, so it is only named
        // when the bytes settle it.
        "html" | "htm" if !bytes.is_ascii() && std::str::from_utf8(bytes).is_ok() => {
            "text/html; charset=utf-8"
        }
        "html" | "htm" => "text/html",
        "xhtml" => "application/xhtml+xml",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "json" | "map" => "application/json",
        "xml" => "application/xml",
        "txt" | "md" => "text/plain",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

type Reply = Response<Cow<'static, [u8]>>;

fn reply(status: u16, kind: &str, body: Vec<u8>) -> Reply {
    let mut reply = Response::new(Cow::Owned(body));
    *reply.status_mut() = status.try_into().unwrap_or_default();
    let headers = reply.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, kind),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        // A reload has to read the file again.
        (header::CACHE_CONTROL, "no-store"),
        // Nothing from another origin may load these, even unread.
        (
            header::HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
    ] {
        if let Ok(value) = value.parse() {
            headers.insert(name, value);
        }
    }
    reply
}

/// Answers one request. Reads the file, so not for the UI thread.
pub(super) fn respond(host: &dyn Host, site: &Site, request: &Request<Vec<u8>>) -> Reply {
    let refuse = |status| reply(status, "text/plain", Vec::new());
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return refuse(405);
    }
    let uri = request.uri();
    let foreign = uri.scheme_str() != Some(SCHEME)
        || uri.authority().map(|a| a.as_str()) != Some(site.host.as_str())
        || request
            .headers()
            .get(header::ORIGIN)
            .is_some_and(|origin| origin.as_bytes() != site.origin.as_bytes());
    if foreign {
        return refuse(403);
    }
    if let Some(kind) = site.video {
        return video::respond_video(host, site, kind, request);
    }
    let Some(file) = resolve(host, &site.root, uri.path()) else {
        return refuse(404);
    };
    match host.stat(&file) {
        Ok(meta) if meta.is_dir => return refuse(404),
        Ok(meta) if meta.len > MAX_BYTES => return refuse(413),
        Ok(_) => {}
        Err(_) => return refuse(404),
    }
    let Ok(bytes) = host.read_file(&file, MAX_BYTES) else {
        return refuse(404);
    };
    let kind = content_type(&file, &bytes);
    let body = match *request.method() == Method::HEAD {
        true => Vec::new(),
        false => bytes,
    };
    reply(200, kind, body)
}

/// `Stay` is the page's own files, `Browse` a web link someone clicked.
pub(super) fn navigation(url: &str, origin: &str, clicked: bool) -> Navigation {
    if url
        .strip_prefix(origin)
        .is_some_and(|rest| rest.starts_with('/'))
    {
        return Navigation::Stay;
    }
    let web = url::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    match web && clicked {
        true => Navigation::Browse,
        false => Navigation::Refuse,
    }
}

/// Whether `url` is the file at `address`, at any place or query in it.
pub(super) fn same_file(url: &str, address: &str) -> bool {
    url.split(['#', '?']).next() == Some(address)
}

#[derive(Clone, Copy, Default)]
pub(super) struct Held {
    pub(super) control: bool,
    pub(super) shift: bool,
    pub(super) alt: bool,
    pub(super) alt_graph: bool,
}

/// Shift, Control and Alt, as key messages name them.
pub(super) fn modifier(key: u32) -> bool {
    matches!(key, 0x10..=0x12)
}

/// Whether a key pressed in the page is the page's: typing and the editing
/// chords. Everything else is the app's.
pub(super) fn page_keeps(key: u32, held: Held) -> bool {
    match key {
        // Modifiers and the Windows keys on their own.
        _ if modifier(key) => true,
        0x5B | 0x5C | 0xA0..=0xA5 => true,
        // F1 to F24.
        0x70..=0x87 => false,
        // AltGr arrives as Control and Alt, and types characters.
        _ if held.alt_graph => true,
        _ if held.alt => false,
        _ if !held.control => true,
        // Enter, Backspace, End, Home, the arrows, Delete.
        0x0D | 0x08 | 0x23..=0x28 | 0x2E => true,
        // C, X, V, A, Z, Y.
        0x43 | 0x58 | 0x56 | 0x41 | 0x5A | 0x59 => !held.shift,
        _ => false,
    }
}

#[cfg(test)]
#[path = "rules/tests.rs"]
mod tests;
