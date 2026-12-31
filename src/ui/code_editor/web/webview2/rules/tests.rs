use std::fs;

use tty7_core::host::SharedHost;
use tty7_core::host::local::LocalHost;

use super::*;

/// A project with a `.git`, secrets, and a file beside it that is not part of
/// it.
struct Project {
    _dir: tempfile::TempDir,
    host: SharedHost,
    root: PathBuf,
    outside: PathBuf,
}

fn project() -> Project {
    let dir = tempfile::tempdir().unwrap();
    let host = LocalHost::new();
    let top = host.canonicalize(dir.path()).unwrap();
    let root = top.join("project");
    let outside = top.join("outside");
    for folder in [".git", "docs", ".cache"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    fs::create_dir_all(&outside).unwrap();
    for file in [
        "index.html",
        "docs/a page.html",
        "docs/style.css",
        ".env",
        ".git/config",
        ".cache/report.html",
    ] {
        fs::write(root.join(file), "x").unwrap();
    }
    fs::write(outside.join("secret.txt"), "secret").unwrap();
    Project {
        _dir: dir,
        host,
        root,
        outside,
    }
}

impl Project {
    fn site(&self) -> Site {
        locate(&*self.host, &self.root.join("index.html")).unwrap()
    }

    fn get(&self, method: &str, path: &str, origin: Option<&str>) -> Reply {
        let site = self.site();
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{SCHEME}://{}{path}", site.host));
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        respond(&*self.host, &site, &request.body(Vec::new()).unwrap())
    }
}

#[test]
fn files_of_the_project_are_served_with_their_type_and_no_sniffing() {
    let p = project();
    for (path, kind) in [
        ("/index.html", "text/html"),
        ("/docs/a%20page.html", "text/html"),
        ("/docs/style.css", "text/css"),
    ] {
        let reply = p.get("GET", path, None);
        assert_eq!(reply.status(), 200, "{path}");
        assert_eq!(reply.headers()["content-type"], kind, "{path}");
        assert_eq!(reply.headers()["x-content-type-options"], "nosniff");
        assert!(reply.headers().get("access-control-allow-origin").is_none());
        assert_eq!(reply.body().as_ref(), b"x");
    }
}

#[test]
fn paths_that_name_anything_else_are_not_found() {
    let p = project();
    for path in [
        "/",
        "/docs",
        "/docs/",
        "/../outside/secret.txt",
        "/%2e%2e/outside/secret.txt",
        "/docs/..%2f..%2foutside/secret.txt",
        "/docs/../index.html",
        "/./index.html",
        "//index.html",
        "/%2Findex.html",
        "/C:/Windows/win.ini",
        "/c%3a/Windows/win.ini",
        "/docs%5C..%5C..%5Coutside%5Csecret.txt",
        "/index.html%00",
        "/index.html::$DATA",
        "/index.html%3Astream",
        "/.env",
        "/%2Eenv",
        "/.git/config",
        "/.cache/report.html",
        "/%ff",
        "/missing.html",
        "/CON",
    ] {
        assert_eq!(p.get("GET", path, None).status(), 404, "{path}");
    }
}

#[test]
fn a_link_out_of_the_root_or_into_a_hidden_folder_is_not_followed() {
    let p = project();
    // A junction needs no privilege to make, unlike a symbolic link.
    for (name, target) in [("out", p.outside.clone()), ("repo", p.root.join(".git"))] {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(p.root.join(name))
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    assert!(p.root.join("out/secret.txt").exists());
    assert_eq!(p.get("GET", "/out/secret.txt", None).status(), 404);
    assert_eq!(p.get("GET", "/repo/config", None).status(), 404);
}

#[test]
fn only_get_and_head_from_the_page_itself_are_served() {
    let p = project();
    let origin = p.site().origin;
    let head = p.get("HEAD", "/index.html", None);
    assert_eq!((head.status().as_u16(), head.body().len()), (200, 0));
    assert_eq!(p.get("GET", "/index.html", Some(&origin)).status(), 200);
    assert_eq!(p.get("POST", "/index.html", None).status(), 405);
    for origin in ["https://example.com", "null"] {
        assert_eq!(p.get("GET", "/index.html", Some(origin)).status(), 403);
    }
    let other = Request::builder()
        .uri(format!("{SCHEME}://other.localhost/index.html"))
        .body(Vec::new())
        .unwrap();
    assert_eq!(respond(&*p.host, &p.site(), &other).status(), 403);
}

#[test]
fn the_root_is_the_repository_and_otherwise_the_files_folder() {
    let p = project();
    let root =
        |file: &str, home: Option<&Path>| choose_root(&*p.host, &p.root.join(file), home).unwrap();
    assert_eq!(root("docs/a page.html", None), p.root);
    assert_eq!(root(".cache/report.html", None), p.root.join(".cache"));
    assert_eq!(
        root("docs/a page.html", Some(&p.root)),
        p.root.join("docs"),
        "a home folder under version control is not a project"
    );
    let loose = p.outside.join("page.html");
    assert_eq!(choose_root(&*p.host, &loose, None).unwrap(), p.outside);
}

#[test]
fn the_address_names_the_file_under_its_own_origin() {
    let p = project();
    let site = locate(&*p.host, &p.root.join("docs/a page.html")).unwrap();
    assert_eq!(site.url, format!("{}/docs/a%20page.html", site.origin));
    assert!(site.origin.starts_with("http://tty7page.r"));
    assert!(site.origin.ends_with(".localhost"));
    let other = locate(&*p.host, &p.outside.join("secret.txt")).unwrap();
    assert_ne!(other.origin, site.origin);
}

#[test]
fn content_types_follow_the_extension() {
    for (name, kind) in [
        ("a.HTM", "text/html"),
        ("a.xhtml", "application/xhtml+xml"),
        ("a.mjs", "text/javascript"),
        ("a.svg", "image/svg+xml"),
        ("a.woff2", "font/woff2"),
        ("a.wasm", "application/wasm"),
        ("a.exe", "application/octet-stream"),
        ("a", "application/octet-stream"),
    ] {
        assert_eq!(content_type(Path::new(name), b"x"), kind, "{name}");
    }
    let page = Path::new("a.html");
    assert_eq!(
        content_type(page, "é".as_bytes()),
        "text/html; charset=utf-8"
    );
    assert_eq!(content_type(page, b"\xe9"), "text/html");
}

#[test]
fn a_page_stays_on_its_own_origin_and_only_clicked_web_links_leave() {
    use Navigation::*;
    let origin = "http://tty7page.r1.localhost";
    for (url, clicked, expected) in [
        ("http://tty7page.r1.localhost/b.html", false, Stay),
        ("http://tty7page.r1.localhost/b.html", true, Stay),
        ("http://tty7page.r1.localhost.example.com/", false, Refuse),
        ("http://tty7page.r2.localhost/b.html", false, Refuse),
        ("https://example.com/", true, Browse),
        ("http://example.com/", true, Browse),
        ("https://example.com/", false, Refuse),
        ("file:///C:/Windows/win.ini", true, Refuse),
        ("javascript:alert(1)", true, Refuse),
        ("data:text/html,x", true, Refuse),
        ("ms-settings:privacy", true, Refuse),
        ("mailto:a@example.com", true, Refuse),
        ("about:blank", false, Refuse),
    ] {
        assert_eq!(navigation(url, origin, clicked), expected, "{url}");
    }
}

#[test]
fn the_page_keeps_typing_and_editing_keys_and_the_app_gets_the_rest() {
    let none = Held::default();
    let control = Held {
        control: true,
        ..none
    };
    let control_shift = Held {
        shift: true,
        ..control
    };
    let alt = Held { alt: true, ..none };
    let alt_graph = Held {
        control: true,
        alt: true,
        alt_graph: true,
        ..none
    };
    let key = |c: char| c as u32;
    for c in ['C', 'X', 'V', 'A', 'Z', 'Y'] {
        assert!(page_keeps(key(c), control), "ctrl+{c}");
        assert!(!page_keeps(key(c), control_shift), "ctrl+shift+{c}");
        assert!(!page_keeps(key(c), alt), "alt+{c}");
    }
    // Arrows, Home, End, Backspace, Delete, Enter.
    for vk in [0x25, 0x26, 0x27, 0x28, 0x24, 0x23, 0x08, 0x2E, 0x0D] {
        assert!(page_keeps(vk, control) && page_keeps(vk, control_shift));
        assert!(!page_keeps(vk, alt), "alt+{vk:#x}");
    }
    // Ctrl+W, Ctrl+P, Ctrl+S, Ctrl+Tab.
    for vk in [key('W'), key('P'), key('S'), 0x09] {
        assert!(!page_keeps(vk, control), "ctrl+{vk:#x}");
        assert!(page_keeps(vk, none), "{vk:#x}");
    }
    // F1, F5, F12.
    for vk in [0x70, 0x74, 0x7B] {
        assert!(!page_keeps(vk, none));
    }
    assert!(page_keeps(key('Q'), alt_graph), "AltGr types");
    assert!(page_keeps(0x12, alt), "Alt on its own");
}

#[test]
fn a_page_is_still_its_file_at_any_place_in_it_but_not_after_a_link() {
    let file = "http://tty7page.r1.localhost/a.html";
    for place in ["", "#top", "?q=1", "?q=1#top"] {
        assert!(same_file(&format!("{file}{place}"), file), "{place}");
    }
    for other in ["http://tty7page.r1.localhost/b.html", "about:blank", ""] {
        assert!(!same_file(other, file), "{other}");
    }
}

#[test]
fn the_private_video_player_can_only_serve_its_own_clip() {
    let p = project();
    let file = p.root.join("a & b.mp4");
    fs::write(&file, b"abcdefgh").unwrap();
    let site = video_site(&*p.host, &file, "video/mp4").unwrap();
    assert_ne!(site.origin, p.site().origin);
    let get = |method: &str, path: &str, range: Option<&str>, origin: &str| {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{SCHEME}://{}{path}", site.host))
            .header("Origin", origin);
        if let Some(r) = range {
            request = request.header("Range", r);
        }
        respond(&*p.host, &site, &request.body(Vec::new()).unwrap())
    };
    let player = get("GET", "/", None, &site.origin);
    let html = std::str::from_utf8(player.body()).unwrap();
    assert!(html.contains("<video controls"));
    assert!(!html.contains("autoplay") && !html.contains("a & b"));
    assert_eq!(get("GET", "/index.html", None, &site.origin).status(), 404);
    assert_eq!(get("GET", "/clip", None, &p.site().origin).status(), 403);
    assert_eq!(get("POST", "/clip", None, &site.origin).status(), 405);
    let head = get("HEAD", "/clip", None, &site.origin);
    assert!(head.body().is_empty());
    assert_eq!(head.headers()["content-length"], "8");
    let seek = get("GET", "/clip", Some("bytes=3-5"), &site.origin);
    assert_eq!(seek.status(), 206);
    assert_eq!(seek.body().as_ref(), b"def");
    assert_eq!(seek.headers()["content-range"], "bytes 3-5/8");
    assert_eq!(seek.headers()["content-length"], "3");
    assert_eq!(seek.headers()["accept-ranges"], "bytes");
    assert_eq!(seek.headers()["content-type"], "video/mp4");
    let past = get("GET", "/clip", Some("bytes=8-"), &site.origin);
    assert_eq!(past.status(), 416);
    assert_eq!(past.headers()["content-range"], "bytes */8");

    // A movie beyond the normal page resource limit never becomes one response.
    fs::File::create(&file)
        .unwrap()
        .set_len(MAX_BYTES + 1)
        .unwrap();
    assert_eq!(get("GET", "/clip", None, &site.origin).status(), 413);
    let tail = get("GET", "/clip", Some("bytes=-1"), &site.origin);
    assert_eq!(tail.status(), 206);
    assert_eq!(tail.body().as_ref(), &[0]);
    let start = get("GET", "/clip", Some("bytes=0-"), &site.origin);
    assert_eq!(start.status(), 206);
    assert_eq!(start.body().len(), 2 * 1024 * 1024);
    let next = get("GET", "/clip", Some("bytes=2097152-"), &site.origin);
    assert_eq!(next.status(), 206);
    assert_eq!(
        next.headers()["content-range"],
        "bytes 2097152-4194303/134217729"
    );
}
