use super::*;

#[test]
fn only_sane_web_addresses_open_in_a_tab() {
    assert_eq!(
        accept("HTTP://LocalHost:3000").as_deref(),
        Some("http://localhost:3000/")
    );
    for url in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,x",
        "mailto:a@b.c",
        "about:blank",
        "localhost:3000",
        "https://a.example/\u{1b}[2J",
        "http://tty7page.r1.localhost/a.html",
    ] {
        assert_eq!(accept(url), None, "{url}");
    }
    let long = format!("https://a.example/{}", "x".repeat(MAX_URL));
    assert_eq!(accept(&long), None);
}

#[test]
fn a_web_page_goes_anywhere_on_the_web_and_nowhere_else() {
    use Navigation::*;
    for url in ["http://a.example/", "https://b.example/x", "about:blank"] {
        assert_eq!(navigation(url, false), Stay, "{url}");
    }
    for url in ["mailto:a@b.c", "tel:+15550100"] {
        assert_eq!(navigation(url, true), Browse, "{url}");
        assert_eq!(navigation(url, false), Refuse, "{url} unasked");
    }
    for url in [
        "file:///c:/x",
        "javascript:alert(1)",
        "data:text/html,x",
        "vscode://open",
        "http://tty7page.r1.localhost/a.html",
        "https://TTY7PAGE.r1.localhost/",
        "tty7page://r1.localhost/a.html",
    ] {
        assert_eq!(navigation(url, true), Refuse, "{url}");
    }
}

#[test]
fn a_window_is_given_only_to_a_click() {
    use Navigation::*;
    for url in ["https://a.example/", "about:blank"] {
        assert_eq!(popup(url, true), Stay, "{url}");
        assert_eq!(popup(url, false), Refuse, "{url}");
    }
    assert_eq!(popup("mailto:a@b.c", true), Browse);
    assert_eq!(popup("file:///x", true), Refuse);
}

#[test]
fn an_address_is_shown_without_userinfo_and_marked_when_not_secure() {
    let shown = display("http://admin:secret@example.com:8080/a?b=1#c");
    assert_eq!(
        shown,
        Shown {
            scheme: "http://".into(),
            host: "example.com".into(),
            rest: ":8080/a?b=1#c".into(),
            insecure: true,
        }
    );
    assert_eq!(
        without_userinfo("https://admin:secret@example.com/"),
        "https://example.com/"
    );
    assert_eq!(
        display("https://bücher.example/").host,
        "xn--bcher-kva.example"
    );
    assert!(!display("https://example.com/").insecure);
    for url in [
        "http://localhost:3000/",
        "http://app.localhost/",
        "http://127.4.5.6/",
        "http://[::1]:5173/",
    ] {
        assert!(!display(url).insecure, "{url}");
    }
    assert!(display("http://localhost.example.com/").insecure);
    assert_eq!(display("about:blank").host, "about:blank");
}

#[test]
fn a_fragment_does_not_make_another_page() {
    assert!(same("https://a.example/x#one", "https://a.example/x#two"));
    assert!(same("https://A.example", "https://a.example/"));
    assert!(!same("https://a.example/x?q=1", "https://a.example/x?q=2"));
    assert!(!same("http://a.example/", "https://a.example/"));
}

#[test]
fn a_title_is_bounded_and_carries_no_control_characters() {
    assert_eq!(clean_title("  a\u{202e}b\r\nc\u{7}  "), "abc");
    assert_eq!(clean_title(&"é".repeat(500)).chars().count(), MAX_TITLE);
    assert_eq!(clean_title("\n"), "");
}

#[test]
fn the_browser_keys_are_reload_back_and_forward() {
    use PageCommand::*;
    assert_eq!(page_command(0x74, false, false, false), Some(Reload));
    assert_eq!(page_command(0x52, true, false, false), Some(Reload));
    assert_eq!(page_command(0x25, false, false, true), Some(Back));
    assert_eq!(page_command(0x27, false, false, true), Some(Forward));
    assert_eq!(page_command(0x52, false, false, false), None, "typing");
    assert_eq!(page_command(0x25, false, false, false), None, "the arrows");
    assert_eq!(page_command(0x25, true, false, true), None, "AltGr");
}
