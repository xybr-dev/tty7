//! No test creates a webview: `platform::parent` refuses under test, so a page
//! here gets as far as being wanted and then failing.

use gpui::{Bounds, Pixels, point, px, size};

use super::*;

fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
}

#[test]
fn a_background_covers_everything_but_the_gaps() {
    let area = rect(0., 0., 100., 100.);
    assert_eq!(around(area, &[]), [area], "no page, one fill as before");
    assert_eq!(around(area, &[rect(200., 0., 10., 10.)]), [area]);
    assert_eq!(around(area, &[rect(100., 0., 10., 100.)]), [area]);
    assert_eq!(
        around(area, &[rect(20., 30., 50., 40.)]),
        [
            rect(0., 0., 100., 30.),
            rect(0., 70., 100., 30.),
            rect(0., 30., 20., 40.),
            rect(70., 30., 30., 40.),
        ]
    );
    // A gap on an edge leaves no empty slivers, and one over it all nothing.
    assert_eq!(
        around(area, &[rect(0., 50., 100., 50.)]),
        [rect(0., 0., 100., 50.)]
    );
    assert!(around(area, &[rect(-5., -5., 200., 200.)]).is_empty());
    // Two pages side by side, as in a split editor.
    let gaps = [rect(0., 10., 40., 80.), rect(60., 10., 40., 80.)];
    let left = around(area, &gaps);
    let covered: f32 = left
        .iter()
        .map(|r| r.size.width.as_f32() * r.size.height.as_f32())
        .sum();
    assert_eq!(covered, 10_000. - 2. * 3_200.);
    for piece in &left {
        for gap in &gaps {
            let cut = piece.intersect(gap);
            assert!(cut.size.width <= px(0.) || cut.size.height <= px(0.));
        }
    }
}

#[cfg(windows)]
mod app {
    use std::path::PathBuf;

    use gpui::{Entity, TestAppContext, VisualTestContext};
    use tty7_core::host::HostId;

    use super::super::super::media::SaveBytes;
    use super::super::super::{Observed, TabCode};
    use super::super::*;
    use crate::core::config::Config;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::code_editor::tests::{settle, wait};

    /// Before the harness: it marks its thread as the UI's, which may not
    /// touch files.
    fn folder(names: &[&str]) -> (tempfile::TempDir, Vec<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::ui::code_editor::tests::test_real_dir(dir.path());
        let files = names.iter().map(|name| root.join(name)).collect::<Vec<_>>();
        for file in &files {
            std::fs::write(file, "<p>page</p>\n").unwrap();
        }
        (dir, files)
    }

    fn open(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, path: &Path) -> BufferId {
        app.update_in(vcx, |app, window, cx| {
            app.open_file_in_editor(path, window, cx)
        });
        front(app, vcx, path)
    }

    fn front(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, path: &Path) -> BufferId {
        wait(vcx, |vcx| {
            app.read_with(vcx, |app, _| {
                app.active_buffer().is_some_and(|f| f.path == path)
            })
        });
        app.read_with(vcx, |app, _| app.active_buffer().unwrap().id())
    }

    fn toggle(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) {
        app.update(vcx, |app, cx| app.toggle_document_preview(cx));
        settle(vcx);
    }

    fn previewing(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, id: BufferId) -> bool {
        app.read_with(vcx, |app, _| app.buffer(id).unwrap().preview)
    }

    fn pages(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> Vec<BufferId> {
        app.read_with(vcx, |app, _| {
            app.editor.web.pages.iter().map(|p| p.id).collect()
        })
    }

    fn reloads(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> u32 {
        app.read_with(vcx, |app, _| app.editor.web.pages[0].reloads)
    }

    use super::super::WebTab;
    use super::super::address::PageCommand;
    use crate::core::config::LinkUrlOpen;
    use crate::terminal::view::{OpenFileRequested, TerminalView};
    use crate::ui::editor_session;
    use crate::ui::pane::PaneSlot;

    /// The tab's pane, wired to the app the way a spawned one is.
    fn pane(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> Entity<TerminalView> {
        app.update_in(vcx, |app, window, cx| {
            let Some(PaneSlot::Ready(view)) = app.tabs[0].pane.leaves().into_iter().next() else {
                panic!("a ready pane");
            };
            crate::ui::app::watch_open_file_requests(&view, window, cx);
            view
        })
    }

    fn click(view: &Entity<TerminalView>, vcx: &mut VisualTestContext, url: &str) {
        view.update_in(vcx, |view, window, cx| view.open_url(url, window, cx));
        settle(vcx);
    }

    /// The addresses in the front group's strip, and which is in front.
    fn strip(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> (Vec<String>, usize) {
        app.read_with(vcx, |app, _| {
            let Some(code) = app.tab_code() else {
                return (Vec::new(), 0);
            };
            let urls = code
                .files
                .iter()
                .filter_map(|id| app.buffer(*id))
                .map(|f| match &f.web {
                    Some(web) => web.url.clone(),
                    None => f.path.file_name().unwrap().to_string_lossy().into_owned(),
                })
                .collect();
            (urls, code.active)
        })
    }

    fn front_id(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> BufferId {
        app.read_with(vcx, |app, _| app.active_buffer().unwrap().id())
    }

    #[gpui::test]
    fn a_web_link_opens_a_tab_and_the_same_address_is_not_opened_twice(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let view = pane(&app, &mut vcx);
        click(&view, &mut vcx, "https://a.example/x#one");
        click(&view, &mut vcx, "http://b.example/");
        click(&view, &mut vcx, "https://a.example/x#two");
        assert_eq!(
            strip(&app, &mut vcx),
            (
                vec![
                    "https://a.example/x#one".to_string(),
                    "http://b.example/".to_string()
                ],
                0
            )
        );
        let id = front_id(&app, &mut vcx);
        assert!(pages(&app, &mut vcx).contains(&id), "a page is wanted");
        assert!(vcx.opened_url().is_none(), "no browser");
        click(&view, &mut vcx, "mailto:a@b.example");
        assert_eq!(vcx.opened_url().as_deref(), Some("mailto:a@b.example"));
        assert_eq!(strip(&app, &mut vcx).0.len(), 2);
    }

    #[gpui::test]
    fn the_browser_setting_sends_web_links_to_the_browser(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        vcx.update(|_, cx| cx.global_mut::<Config>().link_url_open = LinkUrlOpen::Browser);
        let view = pane(&app, &mut vcx);
        click(&view, &mut vcx, "https://a.example/");
        assert_eq!(vcx.opened_url().as_deref(), Some("https://a.example/"));
        assert!(strip(&app, &mut vcx).0.is_empty());
    }

    #[gpui::test]
    fn a_web_tab_has_no_file_to_save_or_edit_and_closes_with_its_page(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let view = pane(&app, &mut vcx);
        click(&view, &mut vcx, "https://a.example/");
        let id = front_id(&app, &mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_save_active(window, cx);
            app.editor_save_as_active(window, cx);
            app.editor_save_file(id, false, true, window, cx);
        });
        settle(&mut vcx);
        app.read_with(&vcx, |app, cx| {
            let f = app.buffer(id).unwrap();
            assert!(!f.dirty && !f.saving);
            assert_eq!(f.label().as_ref(), "a.example");
            assert!(SaveBytes::of(f, "text", &Default::default()).is_none());
            assert!(app.editor.bar.is_none(), "no Save As");
            assert!(app.editor_active_location().is_none());
            assert!(app.editor_local_file(id).is_none());
            assert!(!app.editor_can_dispatch(), "no find, no line commands");
            assert!(app.editor_unsaved().is_empty());
            assert!(cx.has_global::<Config>());
        });
        assert_eq!(pages(&app, &mut vcx), [id]);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_buffer(id, window, cx)
        });
        settle(&mut vcx);
        assert!(pages(&app, &mut vcx).is_empty());
        assert!(app.read_with(&vcx, |app, _| app.buffer(id).is_none()));
    }

    #[gpui::test]
    fn web_tabs_and_file_pages_share_the_one_hidden_page(cx: &mut TestAppContext) {
        let (_dir, files) = folder(&["a.html"]);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let view = pane(&app, &mut vcx);
        let file = open(&app, &mut vcx, &files[0]);
        toggle(&app, &mut vcx);
        click(&view, &mut vcx, "https://a.example/");
        let first = front_id(&app, &mut vcx);
        assert_eq!(pages(&app, &mut vcx), [file, first]);
        click(&view, &mut vcx, "https://b.example/");
        let second = front_id(&app, &mut vcx);
        assert_eq!(pages(&app, &mut vcx), [first, second]);
        // A reload of a page that failed makes it again.
        app.update(&mut vcx, |app, cx| {
            app.editor_web_command(second, PageCommand::Reload, cx)
        });
        settle(&mut vcx);
        assert_eq!(pages(&app, &mut vcx), [first, second]);
    }

    #[gpui::test]
    fn a_split_keeps_web_tabs_and_an_open_address_is_found_in_the_other_group(
        cx: &mut TestAppContext,
    ) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let view = pane(&app, &mut vcx);
        click(&view, &mut vcx, "https://a.example/");
        let a = front_id(&app, &mut vcx);
        assert!(app.update_in(&mut vcx, |app, window, cx| app.editor_split(window, cx)));
        click(&view, &mut vcx, "https://b.example/");
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_focus_group(true, window, cx)
        });
        settle(&mut vcx);
        assert_eq!(front_id(&app, &mut vcx), a);
        click(&view, &mut vcx, "https://b.example/");
        assert_eq!(strip(&app, &mut vcx).0.len(), 2, "over in the right group");
        assert_eq!(app.read_with(&vcx, |app, _| app.editor.buffers.len()), 2);
    }

    #[gpui::test]
    fn a_window_a_page_opened_closes_itself_and_returns_to_its_opener(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let view = pane(&app, &mut vcx);
        click(&view, &mut vcx, "https://a.example/");
        let opener = front_id(&app, &mut vcx);
        click(&view, &mut vcx, "https://b.example/");
        let other = front_id(&app, &mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_activate(0, window, cx);
            let mut tab = WebTab::new("https://login.example/".into());
            (tab.by_page, tab.opener) = (true, Some(opener));
            let popup = app.editor_new_web_buffer(tab, window, cx);
            let id = app.tabs[0].tree_id.get();
            app.editor_show_in_tab(id, popup, true, window, cx);
            app.editor_web_event(Event::Close(popup), window, cx);
            assert!(app.buffer(popup).is_none());
            app.editor_web_event(Event::Close(other), window, cx);
        });
        settle(&mut vcx);
        assert_eq!(front_id(&app, &mut vcx), opener);
        assert!(
            app.read_with(&vcx, |app, _| app.buffer(other).is_some()),
            "a tab the user opened stays"
        );
    }

    #[gpui::test]
    fn a_split_web_tab_still_shares_one_buffer_after_restore(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let view = pane(&app, &mut vcx);
        click(&view, &mut vcx, "https://a.example/");
        app.update_in(&mut vcx, |app, window, cx| {
            assert!(app.editor_split(window, cx));
        });
        settle(&mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            let tab = app.tabs[0].tree_id.get();
            app.tabs[0].code = None;
            app.editor_sync(window, cx);
            app.editor.restored.remove(&tab);
            app.editor_restore_active(window, cx);
        });
        wait(&mut vcx, |vcx| {
            app.read_with(vcx, |app, _| {
                app.tab_code()
                    .is_some_and(|code| code.other_active_id().is_some())
            })
        });
        app.read_with(&vcx, |app, _| {
            let code = app.tab_code().unwrap();
            assert_eq!(code.active_id(), code.other_active_id());
        });
    }

    #[gpui::test]
    fn web_tabs_are_recorded_and_put_back_but_not_forwarded_or_popup_ones(cx: &mut TestAppContext) {
        let (_dir, files) = folder(&["a.html"]);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let view = pane(&app, &mut vcx);
        click(&view, &mut vcx, "https://me:secret@a.example/");
        open(&app, &mut vcx, &files[0]);
        app.update_in(&mut vcx, |app, window, cx| {
            let url = "http://127.0.0.1:5000/";
            app.open_web_link(url, false, window, cx);
            app.open_web_link(url, true, window, cx);
            let id = app.active_buffer().unwrap().id();
            app.editor_web_update(id, cx, |tab| tab.url = "https://localhost:5000/".into());
            let mut popup = WebTab::new("https://login.example/".into());
            popup.by_page = true;
            let popup = app.editor_new_web_buffer(popup, window, cx);
            let tab = app.tabs[0].tree_id.get();
            app.editor_show_in_tab(tab, popup, false, window, cx);
            app.editor_activate(0, window, cx);
        });
        settle(&mut vcx);
        let tab = app.read_with(&vcx, |app, _| app.tabs[0].tree_id.get());
        let state = vcx.update(|_, cx| editor_session::get(cx, tab)).unwrap();
        assert_eq!(state.files, [files[0].clone()]);
        assert_eq!(
            state.web,
            [editor_session::WebRecord {
                url: "https://a.example/".into(),
                shared: None,
                at: 0,
                right: false,
                front: true,
            }]
        );

        app.update_in(&mut vcx, |app, window, cx| {
            app.tabs[0].code = None;
            app.editor_sync(window, cx);
            app.editor.restored.remove(&tab);
            app.editor_restore_active(window, cx);
        });
        wait(&mut vcx, |vcx| strip(&app, vcx).0.len() == 2);
        assert_eq!(
            strip(&app, &mut vcx),
            (
                vec!["https://a.example/".to_string(), "a.html".to_string()],
                0
            )
        );
    }

    #[gpui::test]
    fn file_links_still_open_in_the_editor_with_html_as_source(cx: &mut TestAppContext) {
        let (dir, files) = folder(&["a.html", "b.pdf", "c.png", "d.mp3"]);
        // Enough for each to be taken for what its name says.
        let pdf = b"%PDF-1.7\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
            2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n\
            3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 9 9]>>endobj\n\
            trailer<</Root 1 0 R>>\n%%EOF\n";
        std::fs::write(&files[1], pdf).unwrap();
        image::RgbImage::new(4, 4).save(&files[2]).unwrap();
        let mut frame = [0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        std::fs::write(&files[3], frame.repeat(8)).unwrap();
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let view = pane(&app, &mut vcx);
        for file in &files {
            view.update(&mut vcx, |_, cx| {
                cx.emit(OpenFileRequested {
                    path: file.clone(),
                    line: None,
                    column: None,
                    is_dir: false,
                })
            });
            let id = front(&app, &mut vcx, file);
            assert!(!previewing(&app, &mut vcx, id), "html as source");
            let media = app.read_with(&vcx, |app, _| app.buffer(id).unwrap().media.is_some());
            assert_eq!(media, *file != files[0], "{}", file.display());
        }
        assert_eq!(
            strip(&app, &mut vcx).0,
            ["a.html", "b.pdf", "c.png", "d.mp3"]
        );
        drop(dir);
    }

    #[gpui::test]
    fn a_video_is_a_file_but_never_an_editable_buffer(cx: &mut TestAppContext) {
        let (_dir, files) = folder(&["clip.MP4", "notes.mp4", "movie.webm"]);
        std::fs::write(&files[0], b"\0\0\0\x10ftypisom\0\0\0\0").unwrap();
        std::fs::write(&files[1], "xxxxftyp this is text").unwrap();
        std::fs::write(&files[2], [0x1a, 0x45, 0xdf, 0xa3]).unwrap();
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        for i in [0, 2] {
            let id = open(&app, &mut vcx, &files[i]);
            app.update_in(&mut vcx, |app, window, cx| {
                app.editor_save_active(window, cx);
                app.editor_save_as_active(window, cx);
                app.editor_save_file(id, false, true, window, cx);
            });
            app.read_with(&vcx, |app, _| {
                let f = app.buffer(id).unwrap();
                assert!(f.is_file() && f.is_page() && !f.offers_page());
                assert!(!f.dirty && !f.saving);
                assert!(SaveBytes::of(f, "text", &Default::default()).is_none());
                assert!(app.editor.bar.is_none());
                assert!(app.editor_local_file(id).is_none());
                assert!(!app.editor_can_dispatch());
            });
        }
        let id = open(&app, &mut vcx, &files[1]);
        app.read_with(&vcx, |app, _| assert!(app.buffer(id).unwrap().has_text()));
    }

    #[gpui::test]
    fn an_html_file_opens_as_source_and_leaves_the_markdown_setting_alone(cx: &mut TestAppContext) {
        let (_dir, files) = folder(&["a.html"]);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        for remembered in [true, false] {
            vcx.update(|_, cx| cx.global_mut::<Config>().editor_markdown_preview = remembered);
            let id = open(&app, &mut vcx, &files[0]);
            assert!(!previewing(&app, &mut vcx, id), "source, whatever was kept");
            toggle(&app, &mut vcx);
            assert!(previewing(&app, &mut vcx, id));
            assert_eq!(pages(&app, &mut vcx), [id]);
            assert!(
                app.read_with(&vcx, |app, _| app.buffer(id).unwrap().preview_doc.is_none()),
                "a page is not rendered Markdown"
            );
            toggle(&app, &mut vcx);
            assert!(!previewing(&app, &mut vcx, id));
            assert!(pages(&app, &mut vcx).is_empty(), "dropped with the source");
            vcx.update(|_, cx| {
                assert_eq!(cx.global::<Config>().editor_markdown_preview, remembered)
            });
            app.update_in(&mut vcx, |app, window, cx| {
                app.editor_close_file(0, window, cx)
            });
        }
    }

    #[gpui::test]
    fn open_as_page_shows_the_page_and_no_webview_is_made_under_test(cx: &mut TestAppContext) {
        let (_dir, files) = folder(&["a.html", "b.html"]);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        for _ in 0..2 {
            // Once loading the file, once with it already open.
            app.update_in(&mut vcx, |app, window, cx| {
                app.open_page_in_editor(&files[0], window, cx)
            });
            let id = front(&app, &mut vcx, &files[0]);
            assert!(previewing(&app, &mut vcx, id));
            wait(&mut vcx, |vcx| {
                app.read_with(vcx, |app, _| {
                    matches!(
                        app.editor.web.pages.first(),
                        Some(Page {
                            state: State::Failed(_),
                            ..
                        })
                    )
                })
            });
            assert!(
                app.read_with(&vcx, |app, _| app.page_gaps().is_none()),
                "no page, so nothing is cut"
            );
            toggle(&app, &mut vcx);
            open(&app, &mut vcx, &files[1]);
        }
    }

    #[gpui::test]
    fn one_hidden_page_is_kept_and_closing_a_file_drops_its_page(cx: &mut TestAppContext) {
        let (_dir, files) = folder(&["a.html", "b.html", "c.html"]);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let ids: Vec<BufferId> = files
            .iter()
            .map(|file| {
                let id = open(&app, &mut vcx, file);
                toggle(&app, &mut vcx);
                id
            })
            .collect();
        assert_eq!(
            pages(&app, &mut vcx),
            [ids[1], ids[2]],
            "the third drops one"
        );
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_buffer(ids[2], window, cx)
        });
        settle(&mut vcx);
        assert_eq!(pages(&app, &mut vcx), [ids[1]]);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_buffer(ids[1], window, cx)
        });
        settle(&mut vcx);
        // What is left in front was dropped while hidden, and comes again.
        assert_eq!(pages(&app, &mut vcx), [ids[0]]);
        assert_eq!(
            app.read_with(&vcx, |app, _| app.tab_code().and_then(TabCode::active_id)),
            Some(ids[0])
        );
    }

    #[gpui::test]
    fn a_page_reloads_when_its_file_is_saved_or_changes_on_disk(cx: &mut TestAppContext) {
        let (_dir, files) = folder(&["a.html"]);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let id = open(&app, &mut vcx, &files[0]);
        toggle(&app, &mut vcx);
        assert_eq!(reloads(&app, &mut vcx), 0);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_save_file(id, false, true, window, cx)
        });
        wait(&mut vcx, |vcx| reloads(&app, vcx) == 1);
        app.update_in(&mut vcx, |app, window, cx| {
            let host = app.buffer(id).unwrap().host.id();
            app.editor_apply_external_change(host, &files[0], Observed::Present(None), window, cx)
        });
        assert_eq!(reloads(&app, &mut vcx), 2);
    }

    #[test]
    fn a_page_is_offered_only_for_html_on_this_machine() {
        for name in ["a.html", "a.HTM", "a.xhtml"] {
            assert!(page_offered(HostId::LOCAL, Path::new(name)), "{name}");
            let remote = HostId::from_connection_key("me@elsewhere");
            assert!(!page_offered(remote, Path::new(name)), "remote {name}");
        }
        for name in ["a.svg", "a.md", "html"] {
            assert!(!page_offered(HostId::LOCAL, Path::new(name)), "{name}");
        }
    }

    #[test]
    fn a_menu_or_a_question_anywhere_down_to_the_focus_blocks_the_page() {
        let context = |name: &str| gpui::KeyContext::parse(name).unwrap();
        let open = crate::ui::app::menu_or_prompt_open;
        assert!(!open(&[context("Root"), context("Input")]));
        assert!(open(&[context("Root"), context("PopupMenu")]));
        assert!(open(&[context(crate::ui::prompt::KEY_CONTEXT)]));
    }

    #[gpui::test]
    fn the_file_list_blocks_the_page_only_while_it_is_drawn(cx: &mut TestAppContext) {
        let names: Vec<String> = (0..12).map(|n| format!("{n}.html")).collect();
        let (_dir, files) = folder(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let ids: Vec<BufferId> = files.iter().map(|f| open(&app, &mut vcx, f)).collect();
        app.update_in(&mut vcx, Tty7App::editor_toggle_strip_picker);
        let blocked = |vcx: &mut VisualTestContext| {
            settle(vcx);
            app.update_in(vcx, |app, window, cx| app.page_input_blocked(window, cx))
        };
        assert!(blocked(&mut vcx), "the list is over the page");
        // With one file left there is no list to draw, though it is open.
        for id in &ids[1..] {
            app.update_in(&mut vcx, |app, window, cx| {
                app.editor_close_buffer(*id, window, cx)
            });
        }
        app.update(&mut vcx, |_, cx| cx.notify());
        assert!(!blocked(&mut vcx), "nothing is over the page");
        assert!(app.read_with(&vcx, |app, _| app.editor.strip_picker.is_some()));
    }

    #[gpui::test]
    fn everything_that_can_be_over_a_page_blocks_it(cx: &mut TestAppContext) {
        let (_dir, files) = folder(&["a.html"]);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        vcx.update(|_, cx| crate::ui::prompt::install(cx));
        open(&app, &mut vcx, &files[0]);
        let blocked = |vcx: &mut VisualTestContext| {
            settle(vcx);
            app.update_in(vcx, |app, window, cx| app.page_input_blocked(window, cx))
        };
        assert!(!blocked(&mut vcx), "nothing open");

        type Toggle = fn(&mut Tty7App, &mut Window, &mut Context<Tty7App>);
        let overlays: [(&str, Toggle); 3] = [
            ("the palette", Tty7App::toggle_search),
            ("the switcher", Tty7App::toggle_switcher),
            ("a column drag", |app, _, _| {
                app.document_dragging.set(!app.document_dragging.get())
            }),
        ];
        for (what, toggle) in overlays {
            app.update_in(&mut vcx, toggle);
            assert!(blocked(&mut vcx), "{what}");
            app.update_in(&mut vcx, toggle);
            assert!(!blocked(&mut vcx), "{what} gone");
        }

        vcx.dispatch_action(crate::core::actions::OpenSettings);
        assert!(blocked(&mut vcx), "settings in this window");
        vcx.dispatch_action(crate::core::actions::OpenSettings);
        assert!(!blocked(&mut vcx), "settings gone");

        let answer = vcx.update(|window, cx| {
            window.prompt(gpui::PromptLevel::Info, "Sure?", None, &["OK"], cx)
        });
        assert!(blocked(&mut vcx), "a question");
        drop(answer);

        vcx.update(|window, cx| window.push_notification("Saved", cx));
        assert!(blocked(&mut vcx), "a notification");
    }
}
