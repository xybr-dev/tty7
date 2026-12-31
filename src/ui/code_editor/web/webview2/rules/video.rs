//! A local player and its one media resource. Never put a path into HTML.
use super::{Host, Method, Path, Reply, Request, SCHEME, Site, header, reply};
use crate::ui::i18n::{L10nKey, t};

// WebView2 takes a complete response in memory, even on an open-ended seek.
const CHUNK: u64 = 2 * 1024 * 1024;

const PLAYER: &str = r#"<!doctype html>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; media-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'">
<style>body{margin:0;background:black}video{width:100vw;height:100vh;display:block}</style>
<video controls preload="metadata" src="/clip" disablepictureinpicture controlslist="nodownload nofullscreen"></video>
<p hidden style="color:white;padding:1rem;font:16px system-ui">PLAYER_ERROR</p>
<script>
const clip = document.querySelector('video');
function unavailable() {
    clip.style.display = 'none';
    document.querySelector('p').hidden = false;
}
clip.addEventListener('error', unavailable);
if (clip.error) unavailable();
document.addEventListener('visibilitychange', () => { if (document.hidden) clip.pause(); });
</script>"#;

pub(crate) fn video_site(host: &dyn Host, file: &Path, kind: &'static str) -> Result<Site, String> {
    let file = host.canonicalize(file).map_err(|e| e.to_string())?;
    let label = tty7_core::host::fnv1a64(file.as_os_str().as_encoded_bytes());
    let name = format!("v{label:x}.localhost");
    let origin = format!("http://{SCHEME}.{name}");
    Ok(Site {
        root: file,
        video: Some(kind),
        host: name,
        url: format!("{origin}/"),
        origin,
    })
}

/// A single byte range as inclusive offsets, clipped to this response.
fn range(value: &str, size: u64) -> Option<(u64, u64)> {
    let last = size.checked_sub(1)?;
    let (unit, value) = value.split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (left, right) = value.split_once('-')?;
    let number = |s: &str| {
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse::<u64>().ok()
    };
    let (start, end) = if left.is_empty() {
        (size.saturating_sub(number(right)?), last)
    } else {
        (
            number(left)?,
            if right.is_empty() {
                last
            } else {
                number(right)?.min(last)
            },
        )
    };
    (start <= end).then(|| (start, end.min(start.saturating_add(CHUNK - 1))))
}

pub(super) fn respond_video(
    host: &dyn Host,
    site: &Site,
    kind: &str,
    request: &Request<Vec<u8>>,
) -> Reply {
    let refuse = |status| reply(status, "text/plain", Vec::new());
    let head = request.method() == Method::HEAD;
    match request.uri().path() {
        "/" => {
            let body = if head {
                Vec::new()
            } else {
                PLAYER
                    .replace("PLAYER_ERROR", t(L10nKey::EditorVideoFailed))
                    .into_bytes()
            };
            return reply(200, "text/html; charset=utf-8", body);
        }
        "/clip" => {}
        _ => return refuse(404),
    }
    let file = &site.root;
    if host.canonicalize(file).as_ref().ok() != Some(file) {
        return refuse(404);
    }
    let Ok(meta) = host.stat(file) else {
        return refuse(404);
    };
    let size = meta.len;
    let (status, start, len) = if head {
        (200, 0, size)
    } else if request.headers().contains_key(header::RANGE) {
        let mut ranges = request.headers().get_all(header::RANGE).iter();
        let requested = ranges
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| range(v, size));
        let Some((start, end)) = requested.filter(|_| ranges.next().is_none()) else {
            let mut response = refuse(416);
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{size}").parse().unwrap(),
            );
            return response;
        };
        (206, start, end - start + 1)
    } else if size <= CHUNK {
        (200, 0, size)
    } else {
        return refuse(413);
    };
    let body = if head {
        Vec::new()
    } else {
        match host.read_range(file, start, len as usize) {
            Ok(bytes) if bytes.len() as u64 == len => bytes,
            _ => return refuse(404),
        }
    };
    let mut response = reply(status, kind, body);
    let headers = response.headers_mut();
    headers.insert(
        header::ACCEPT_RANGES,
        header::HeaderValue::from_static("bytes"),
    );
    headers.insert(header::CONTENT_LENGTH, len.into());
    if status == 206 {
        let end = start + len - 1;
        headers.insert(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{size}").parse().unwrap(),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seek_never_reads_the_rest_of_a_large_movie() {
        assert_eq!(range("bytes=42-", u64::MAX), Some((42, 42 + CHUNK - 1)));
        assert_eq!(range("bytes=2-90", 8), Some((2, 7)));
        assert_eq!(range("bytes=-3", 8), Some((5, 7)));
        assert_eq!(range("bytes=-90", 8), Some((0, 7)));
        assert_eq!(range("bytes=0-0", 0), None);
        for bad in [
            "bits=0-1",
            "bytes=2-1",
            "bytes=8-",
            "bytes=-0",
            "bytes=1-2,4-5",
            "bytes=+1-2",
            "bytes=18446744073709551616-",
        ] {
            assert_eq!(range(bad, 8), None, "{bad}");
        }
    }
}
