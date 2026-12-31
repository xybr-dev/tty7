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
    use gpui_component::WindowExt as _;
    use tty7_core::host::HostId;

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
