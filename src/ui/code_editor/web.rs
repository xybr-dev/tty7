//! HTML files shown as pages, in a WebView2 child of the window (`webview2`;
//! a stand-in that offers nothing everywhere else).
//!
//! GPUI's DirectComposition surface is topmost: it covers child windows. So a
//! page is seen only where GPUI paints **nothing**, and whatever GPUI does
//! paint over that gap — a menu, the palette, a dialog — appears above the
//! page. Two things follow. Every background behind a page has to be painted
//! around it ([`bg_around_pages`]); elements all prepaint before any paints, so a
//! background's paint can read the gap the page recorded in its prepaint. And
//! the child window still takes the mouse under anything drawn over it, so it
//! is disabled while something is (`Tty7App::page_input_blocked`).
//!
//! The buffer stays an ordinary text buffer. Nothing here writes a file.

#[cfg_attr(windows, path = "web/webview2.rs")]
#[cfg_attr(not(windows), path = "web/no_webview.rs")]
mod platform;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Background, Bounds, ContentMask, Context, Pixels, SharedString, Window,
    canvas, div, fill, point, px,
};
use gpui_component::button::Button;
use gpui_component::{ActiveTheme as _, v_flex};
use tty7_core::host::HostId;

use super::{BufferId, OpenFile, open_in_browser};
use crate::ui::app::Tty7App;
use crate::ui::i18n::{L10nKey, t, t_fmt};

/// Where the pages on screen are, as of this frame's prepaint.
pub(crate) type Gaps = Rc<RefCell<Vec<Bounds<Pixels>>>>;

fn is_html(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["html", "htm", "xhtml"]
            .iter()
            .any(|html| e.eq_ignore_ascii_case(html))
    })
}

/// Whether "show this as a page" is offered at all: an HTML file on this
/// machine, where pages can be shown.
pub(crate) fn page_offered(host: HostId, path: &Path) -> bool {
    host.is_local() && is_html(path) && platform::available()
}

/// What the webview has to tell the app. Sent through a channel: its callbacks
/// can run in the middle of one of our own calls into it.
#[allow(dead_code)] // made by the webview, never by its stand-in
pub(super) enum Event {
    /// The page took the keyboard.
    Focus(BufferId),
    Blur(BufferId),
    /// The page's window or process is gone.
    Gone(BufferId),
    /// A link the user clicked, to somewhere a browser should go.
    Browse(String),
}

enum State {
    Opening,
    Live(Rc<platform::WebPage>),
    Failed(SharedString),
}

struct Page {
    id: BufferId,
    path: PathBuf,
    state: State,
    /// When it was last on screen.
    seen: u64,
    /// Tells a page still being created from a later one for the same buffer.
    serial: u64,
    #[cfg(test)]
    reloads: u32,
}

pub(super) struct WebPages {
    pages: Vec<Page>,
    /// The buffers this frame's render drew as pages.
    shown: RefCell<Vec<BufferId>>,
    gaps: Gaps,
    /// The diff view is drawn over the editor this frame.
    covered: Cell<bool>,
    /// The page that has the keyboard.
    keyboard: Option<BufferId>,
    clock: u64,
    events: smol::channel::Sender<Event>,
}

impl WebPages {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Tty7App>) -> Self {
        let (tx, rx) = smol::channel::unbounded();
        cx.spawn_in(window, async move |app, cx| {
            while let Ok(event) = rx.recv().await {
                let ok = app.update_in(cx, |app, window, cx| {
                    app.editor_web_event(event, window, cx)
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            pages: Vec::new(),
            shown: Default::default(),
            gaps: Default::default(),
            covered: Cell::new(false),
            keyboard: None,
            clock: 0,
            events: tx,
        }
    }

    fn page(&mut self, id: BufferId) -> Option<&mut Page> {
        self.pages.iter_mut().find(|p| p.id == id)
    }

    fn live(&self, id: BufferId) -> Option<&Rc<platform::WebPage>> {
        self.pages
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| match &p.state {
                State::Live(view) => Some(view),
                _ => None,
            })
    }

    /// Takes the keyboard back from the page, if it has it.
    fn release_keyboard(&mut self, id: BufferId) {
        if self.keyboard == Some(id) {
            self.keyboard = None;
            if let Some(view) = self.live(id) {
                view.focus_parent();
            }
        }
    }

    pub(super) fn remove(&mut self, id: BufferId) {
        self.release_keyboard(id);
        self.pages.retain(|p| p.id != id);
    }

    /// The file on disk changed: show it as it is now.
    pub(super) fn reload(&mut self, id: BufferId) {
        #[cfg(test)]
        if let Some(page) = self.page(id) {
            page.reloads += 1;
        }
        if let Some(view) = self.live(id) {
            view.reload();
        }
    }
}

/// `area` less every one of `holes`, as rectangles that do not overlap.
fn around(area: Bounds<Pixels>, holes: &[Bounds<Pixels>]) -> Vec<Bounds<Pixels>> {
    let rect =
        |left, top, right, bottom| Bounds::from_corners(point(left, top), point(right, bottom));
    let mut rest = vec![area];
    for hole in holes {
        rest = rest
            .into_iter()
            .flat_map(|r| {
                let cut = r.intersect(hole);
                if cut.size.width <= px(0.) || cut.size.height <= px(0.) {
                    return vec![r];
                }
                [
                    rect(r.left(), r.top(), r.right(), cut.top()),
                    rect(r.left(), cut.bottom(), r.right(), r.bottom()),
                    rect(r.left(), cut.top(), cut.left(), cut.bottom()),
                    rect(cut.right(), cut.top(), r.right(), cut.bottom()),
                ]
                .into_iter()
                .filter(|p| p.size.width > px(0.) && p.size.height > px(0.))
                .collect()
            })
            .collect();
    }
    rest
}

/// Gives `el` a background that leaves the pages uncovered, when `gaps` says
/// any are on screen. Each piece is the whole fill clipped, not a fill of its
/// own, so a gradient runs on unbroken.
pub(crate) fn bg_around_pages<E: Styled + ParentElement>(
    el: E,
    background: impl Into<Background>,
    gaps: Option<Gaps>,
) -> E {
    let background = background.into();
    let Some(gaps) = gaps else {
        return el.bg(background);
    };
    let around = canvas(
        |_, _, _| {},
        move |bounds, _, window: &mut Window, _: &mut App| {
            for piece in around(bounds, &gaps.borrow()) {
                window.with_content_mask(Some(ContentMask { bounds: piece }), |window| {
                    window.paint_quad(fill(bounds, background));
                });
            }
        },
    );
    el.child(around.absolute().inset_0())
}

impl OpenFile {
    pub(super) fn offers_page(&self) -> bool {
        self.untitled.is_none() && self.media.is_none() && page_offered(self.host.id(), &self.path)
    }
}

impl Tty7App {
    /// The start of a frame: nothing is drawn yet, so no page is on screen.
    /// `covered` when the diff view will be drawn over the editor.
    pub(crate) fn web_begin_frame(&self, covered: bool) {
        let web = &self.editor.web;
        web.shown.borrow_mut().clear();
        web.gaps.borrow_mut().clear();
        web.covered.set(covered);
        self.strip_picker_begin_frame();
    }

    /// The gaps to paint around, when a page is on screen in what has been
    /// rendered so far.
    pub(crate) fn page_gaps(&self) -> Option<Gaps> {
        let web = &self.editor.web;
        let on_screen = web.shown.borrow().iter().any(|id| web.live(*id).is_some());
        on_screen.then(|| web.gaps.clone())
    }

    /// The end of a frame. The pages are brought into line once it has been
    /// drawn, when what is focused and which menus are open are those of what
    /// is on screen.
    pub(crate) fn web_end_frame(&self, window: &mut Window, cx: &mut Context<Self>) {
        let web = &self.editor.web;
        if web.pages.is_empty() && web.shown.borrow().is_empty() {
            return;
        }
        cx.defer_in(window, |this, window, cx| this.editor_web_sync(window, cx));
    }

    /// The pane of a buffer shown as a page: the gap the page shows through,
    /// or why there is no page.
    pub(super) fn render_editor_page(
        &self,
        f: &OpenFile,
        slot: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = f.id();
        // Tracked, so the buffer's keys — close, save — have somewhere to
        // land while the text is not drawn.
        let pane = div()
            .id(("editor-page", slot))
            .size_full()
            .track_focus(&f.focus_handle(cx));
        let web = &self.editor.web;
        if web.covered.get() {
            return pane.into_any_element();
        }
        web.shown.borrow_mut().push(id);
        let state = web
            .pages
            .iter()
            .find(|p| p.id == id && p.path == f.path)
            .map(|p| &p.state);
        match state {
            Some(State::Live(view)) => {
                let (view, gaps) = (view.clone(), web.gaps.clone());
                pane.child(
                    canvas(
                        move |bounds, window, _| {
                            let bounds = bounds.intersect(&window.content_mask().bounds);
                            // Whole device pixels, so the gap and the child
                            // window have the very same edges.
                            let scale = window.scale_factor();
                            let edge = |v: Pixels| (v.as_f32() * scale).round() as i32;
                            let (left, top) = (edge(bounds.left()), edge(bounds.top()));
                            let (right, bottom) = (edge(bounds.right()), edge(bounds.bottom()));
                            let shown = right > left && bottom > top;
                            if shown {
                                view.set_bounds(left, top, right - left, bottom - top);
                                let at = |v: i32| px(v as f32 / scale);
                                gaps.borrow_mut().push(Bounds::from_corners(
                                    point(at(left), at(top)),
                                    point(at(right), at(bottom)),
                                ));
                            }
                            view.show(shown);
                        },
                        |_, _, _, _| {},
                    )
                    .size_full(),
                )
                .into_any_element()
            }
            Some(State::Failed(why)) => {
                let path = f.path.clone();
                pane.child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .px_4()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(t_fmt(
                            L10nKey::EditorPageFailed,
                            &[("e", why.as_ref())],
                        )))
                        .child(
                            Button::new(("editor-page-browser", slot))
                                .label(t(L10nKey::PanelOpenInBrowser))
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    Self::open_with(&path, open_in_browser, window, cx)
                                })),
                        ),
                )
                .into_any_element()
            }
            _ => pane.into_any_element(),
        }
    }

    /// Creates the pages newly on screen, hides those that left it, drops the
    /// ones no longer wanted, and settles who gets the mouse and the keyboard.
    fn editor_web_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.editor.web.shown.borrow().clone();
        let stale: Vec<BufferId> = self
            .editor
            .web
            .pages
            .iter()
            .filter(|p| {
                !self
                    .buffer(p.id)
                    .is_some_and(|f| f.preview && f.offers_page() && f.path == p.path)
            })
            .map(|p| p.id)
            .collect();
        for id in stale {
            self.editor.web.remove(id);
        }
        for &id in &shown {
            self.editor.web.clock += 1;
            let seen = self.editor.web.clock;
            if let Some(page) = self.editor.web.page(id) {
                page.seen = seen;
                continue;
            }
            let Some((host, path)) = self
                .buffer(id)
                .filter(|f| f.preview && f.offers_page())
                .map(|f| (f.host.clone(), f.path.clone()))
            else {
                continue;
            };
            self.editor.web.pages.push(Page {
                id,
                path: path.clone(),
                state: State::Opening,
                seen,
                serial: seen,
                #[cfg(test)]
                reloads: 0,
            });
            let events = self.editor.web.events.clone();
            let parent = platform::parent(window);
            // Not inside an update: creating a webview runs the message loop,
            // and whatever that dispatches has to be able to reach the app.
            cx.spawn(async move |app, cx| {
                let opened = async {
                    let parent = parent?;
                    let site = {
                        let host = host.clone();
                        cx.background_spawn(async move { platform::locate(&*host, &path) })
                            .await?
                    };
                    // Before the costly part: it may be unwanted by now.
                    let wanted = app.update(cx, |app, _| {
                        app.editor.web.page(id).is_some_and(|p| p.serial == seen)
                    });
                    if !wanted.unwrap_or(false) {
                        return Err("no longer wanted".into());
                    }
                    platform::open(parent, id, host, site, events).await
                }
                .await;
                let _ = app.update(cx, |app, cx| {
                    // Closed, or replaced, while it was being made: dropped.
                    let Some(page) = app.editor.web.page(id).filter(|p| p.serial == seen) else {
                        return;
                    };
                    page.state = match opened {
                        Ok(view) => State::Live(Rc::new(view)),
                        Err(e) => {
                            log::warn!("editor: could not show a page: {e}");
                            State::Failed(e.into())
                        }
                    };
                    cx.notify();
                });
            })
            .detach();
        }

        // One hidden page is kept, so going back and forth between two files
        // costs nothing; older ones load again when next shown.
        let mut hidden: Vec<(u64, BufferId)> = self
            .editor
            .web
            .pages
            .iter()
            .filter(|p| !shown.contains(&p.id))
            .map(|p| (p.seen, p.id))
            .collect();
        hidden.sort_by_key(|&(seen, _)| std::cmp::Reverse(seen));
        for (nth, &(_, id)) in hidden.iter().enumerate() {
            self.editor.web.release_keyboard(id);
            if nth > 0 {
                self.editor.web.remove(id);
            } else if let Some(view) = self.editor.web.live(id) {
                view.show(false);
            }
        }

        let blocked = self.page_input_blocked(window, cx);
        for &id in &shown {
            if let Some(view) = self.editor.web.live(id) {
                view.enable(!blocked);
            }
        }
        // The keyboard comes back when something opens over the page, or the
        // app's own focus has moved elsewhere.
        if let Some(id) = self.editor.web.keyboard
            && (blocked
                || !self
                    .buffer(id)
                    .is_some_and(|f| f.focus_handle(cx).is_focused(window)))
        {
            self.editor.web.release_keyboard(id);
        }
    }

    fn editor_web_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Focus(id) => {
                if self.page_input_blocked(window, cx) {
                    if let Some(view) = self.editor.web.live(id) {
                        view.focus_parent();
                    }
                    return;
                }
                if let Some(handle) = self.buffer(id).map(|f| f.focus_handle(cx)) {
                    handle.focus(window, cx);
                    self.editor.web.keyboard = Some(id);
                    cx.notify();
                }
            }
            Event::Blur(id) => {
                if self.editor.web.keyboard == Some(id) {
                    self.editor.web.keyboard = None;
                }
            }
            Event::Gone(id) => {
                if self.editor.web.live(id).is_none() {
                    return;
                }
                if self.editor.web.keyboard == Some(id) {
                    self.editor.web.keyboard = None;
                }
                // Its gap must close, or the desktop would show through.
                if let Some(page) = self.editor.web.page(id) {
                    page.state = State::Failed(t(L10nKey::EditorPageClosed).into());
                }
                cx.notify();
            }
            Event::Browse(url) => cx.open_url(&url),
        }
    }

    /// Shows the file in `id` as its page.
    pub(super) fn editor_show_page(&mut self, id: BufferId, cx: &mut Context<Self>) {
        if let Some(f) = self.buffer_mut(id).filter(|f| f.offers_page()) {
            f.preview = true;
            cx.notify();
        }
    }

    /// The file tree's "Open as Page": open the file, and show its page.
    pub(crate) fn open_page_in_editor(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(host) = self.active_host(cx) {
            self.editor_open_as(host, path, true, window, cx);
        }
    }
}

#[cfg(test)]
#[path = "web/tests.rs"]
mod tests;
