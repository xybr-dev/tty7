//! HTML files, local videos and web tabs, in a WebView2 child of the window
//! (`webview2`; a stand-in that offers nothing everywhere else).
//!
//! GPUI's DirectComposition surface is topmost: it covers child windows. So a
//! page is seen only where GPUI paints **nothing**, and whatever GPUI does
//! paint over that gap â€” a menu, the palette, a dialog â€” appears above the
//! page. Two things follow. Every background behind a page has to be painted
//! around it ([`bg_around_pages`]); elements all prepaint before any paints, so a
//! background's paint can read the gap the page recorded in its prepaint. And
//! the child window still takes the mouse under anything drawn over it, so it
//! is disabled while something is (`Tty7App::page_input_blocked`).
//!
//! HTML stays an ordinary text buffer. Video is read-only. A web
//! tab is a buffer with no file and an empty, undrawn text (`WebTab`).

pub(crate) mod address;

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
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex,
    v_flex,
};
use tty7_core::host::local::LocalHost;
use tty7_core::host::{HostId, SharedHost};

use super::{BufferId, OpenFile, open_in_browser};
use crate::core::config::{Config, LinkUrlOpen};
use crate::ui::app::Tty7App;
use crate::ui::i18n::{L10nKey, t, t_fmt};

/// Where the pages on screen are, as of this frame's prepaint.
pub(crate) type Gaps = Rc<RefCell<Vec<Bounds<Pixels>>>>;

/// A name alone is not enough: keep text files with misleading names editable.
pub(super) fn video_type(
    host: &dyn tty7_core::host::Host,
    path: &Path,
    size: u64,
) -> Option<&'static str> {
    if !host.id().is_local() || !available() {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" | "mov" => {
            let head = host.read_range(path, 0, 16).ok()?;
            if head.get(4..8)? != b"ftyp" {
                return None;
            }
            let (len, min) = match u32::from_be_bytes(head[..4].try_into().ok()?) {
                1 => (u64::from_be_bytes(head.get(8..16)?.try_into().ok()?), 24),
                n => (u64::from(n), 16),
            };
            (len >= min && len <= size && len % 4 == 0).then_some("video/mp4")
        }
        "webm" => {
            let head = host.read_range(path, 0, 4).ok()?;
            (head == [0x1a, 0x45, 0xdf, 0xa3]).then_some("video/webm")
        }
        _ => None,
    }
}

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

/// Whether web tabs can be had at all.
pub(crate) fn available() -> bool {
    platform::available()
}

/// One web tab: what its page last said of itself.
#[derive(Clone, Debug, Default)]
pub(crate) struct WebTab {
    /// The address the page is at, or until it has one, the one asked for.
    pub(crate) url: String,
    title: String,
    /// Whether `url` came from the page; nothing else is shown as its address.
    committed: bool,
    /// A forward can expire even if the page redirects before shutdown.
    forwarded: bool,
    /// Opened by another page, and so may close itself.
    by_page: bool,
    opener: Option<BufferId>,
    loading: bool,
    back: bool,
    forward: bool,
}

impl WebTab {
    pub(super) fn new(url: String) -> Self {
        Self {
            url,
            ..Default::default()
        }
    }

    fn reset_view(&mut self) {
        self.committed = false;
        self.loading = false;
        self.back = false;
        self.forward = false;
        self.title.clear();
    }

    pub(super) fn label(&self) -> SharedString {
        if !self.title.is_empty() {
            return self.title.clone().into();
        }
        let shown = address::display(&self.url);
        address::clean_title(&shown.host).into()
    }

    /// The address to reopen after a restart, if it is worth keeping.
    pub(super) fn recorded(&self) -> Option<String> {
        (!self.by_page && !self.forwarded && address::accept(&self.url).is_some())
            .then(|| address::without_userinfo(&self.url))
    }
}

/// What a page is made to show.
#[cfg_attr(not(windows), allow(dead_code))]
enum Show {
    File {
        host: SharedHost,
        site: platform::Site,
    },
    Web {
        url: String,
        /// The window a page is waiting for, when it was one that asked.
        popup: Option<platform::Popup>,
    },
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
    /// A web page's committed address, title, history and loading.
    Source(BufferId, String),
    Title(BufferId, String),
    History(BufferId, bool, bool),
    Loading(BufferId, bool),
    /// A web page asked for a window.
    Popup(BufferId, String, platform::Popup),
    /// A web page called `window.close()`.
    Close(BufferId),
    /// A download was refused.
    Download,
    /// Browsing data was cleared, or could not be.
    Cleared(bool),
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
    /// Windows that pages asked for, until their tab is first drawn.
    popups: Vec<(BufferId, platform::Popup)>,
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
            popups: Vec::new(),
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
        self.popups.retain(|(for_id, _)| *for_id != id);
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
        self.is_file() && self.has_text() && page_offered(self.host.id(), &self.path)
    }

    /// Whether a page is what the pane shows: a web tab, or a file previewed.
    pub(super) fn is_page(&self) -> bool {
        self.web.is_some() || self.video.is_some() || (self.preview && self.offers_page())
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
        // Tracked, so the buffer's keys â€” close, save â€” have somewhere to
        // land while the text is not drawn.
        let pane = div()
            .id(("editor-page", slot))
            .size_full()
            .track_focus(&f.focus_handle(cx))
            .when(f.web.is_some(), |pane| {
                pane.on_key_down(cx.listener(move |this, ev: &gpui::KeyDownEvent, _, cx| {
                    let keys = &ev.keystroke;
                    let key = match keys.key.as_str() {
                        "f5" => 0x74,
                        "r" => 0x52,
                        _ => return,
                    };
                    let held = keys.modifiers;
                    let command = address::page_command(key, held.control, held.shift, held.alt);
                    if let Some(command) = command {
                        cx.stop_propagation();
                        this.editor_web_command(id, command, cx);
                    }
                }))
            });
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
                let video = f.video.is_some();
                let host = f.host.id();
                let path = f.path.clone();
                let url = f.web.as_ref().map(|w| address::without_userinfo(&w.url));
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
                                .label(t(if video {
                                    L10nKey::AppMenuOpenLinkWithDefaultApp
                                } else {
                                    L10nKey::PanelOpenInBrowser
                                }))
                                .on_click(cx.listener(move |app, _, window, cx| match &url {
                                    Some(url) => cx.open_url(url),
                                    None if video => {
                                        app.open_outside_the_editor(host, &path, window, cx)
                                    }
                                    None => Self::open_with(&path, open_in_browser, window, cx),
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
                    .is_some_and(|f| f.is_page() && f.path == p.path)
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
            let Some((host, path, url, video)) = self.buffer(id).filter(|f| f.is_page()).map(|f| {
                let url = f.web.as_ref().map(|w| w.url.clone());
                (f.host.clone(), f.path.clone(), url, f.video)
            }) else {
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
            let popups = &mut self.editor.web.popups;
            let popup = popups
                .iter()
                .position(|(for_id, _)| *for_id == id)
                .map(|at| popups.swap_remove(at).1);
            let events = self.editor.web.events.clone();
            let parent = platform::parent(window);
            // Not inside an update: creating a webview runs the message loop,
            // and whatever that dispatches has to be able to reach the app.
            cx.spawn(async move |app, cx| {
                let opened = async {
                    let parent = parent?;
                    let show = match url {
                        Some(url) => Show::Web { url, popup },
                        None => {
                            let site = {
                                let host = host.clone();
                                cx.background_spawn(async move {
                                    match video {
                                        Some(kind) => platform::video_site(&*host, &path, kind),
                                        None => platform::locate(&*host, &path),
                                    }
                                })
                                .await?
                            };
                            Show::File { host, site }
                        }
                    };
                    // Before the costly part: it may be unwanted by now.
                    let wanted = app.update(cx, |app, _| {
                        app.editor.web.page(id).is_some_and(|p| p.serial == seen)
                    });
                    if !wanted.unwrap_or(false) {
                        return Err("no longer wanted".into());
                    }
                    platform::open(parent, id, show, events).await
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
                self.editor_web_update(id, cx, WebTab::reset_view);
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
                self.editor_web_update(id, cx, WebTab::reset_view);
                // Its gap must close, or the desktop would show through.
                if let Some(page) = self.editor.web.page(id) {
                    page.state = State::Failed(t(L10nKey::EditorPageClosed).into());
                }
                cx.notify();
            }
            Event::Browse(url) => cx.open_url(&url),
            Event::Source(id, url) => self.editor_web_update(id, cx, |tab| {
                tab.url = url;
                tab.committed = true;
            }),
            Event::Title(id, title) => self.editor_web_update(id, cx, |tab| {
                tab.title = address::clean_title(&title);
            }),
            Event::History(id, back, forward) => self.editor_web_update(id, cx, |tab| {
                (tab.back, tab.forward) = (back, forward);
            }),
            Event::Loading(id, loading) => self.editor_web_update(id, cx, |tab| {
                tab.loading = loading;
            }),
            Event::Popup(opener, url, popup) => {
                self.editor_web_popup(opener, url, popup, window, cx)
            }
            Event::Close(id) => self.editor_web_close(id, window, cx),
            Event::Download => {
                window.push_notification(t(L10nKey::WebDownloadRefused), cx);
            }
            Event::Cleared(done) => {
                let key = match done {
                    true => L10nKey::WebDataCleared,
                    false => L10nKey::WebDataNotCleared,
                };
                window.push_notification(t(key), cx);
            }
        }
    }

    fn editor_web_update(
        &mut self,
        id: BufferId,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut WebTab),
    ) {
        if let Some(tab) = self.buffer_mut(id).and_then(|f| f.web.as_mut()) {
            change(tab);
            cx.notify();
        }
    }

    /// A buffer for a web page: no file, and a text that is never drawn.
    pub(super) fn editor_new_web_buffer(
        &mut self,
        tab: WebTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> BufferId {
        let id = self.editor_new_buffer(
            LocalHost::shared(),
            PathBuf::new(),
            None,
            String::new(),
            Default::default(),
            Default::default(),
            super::editor_text::detect_indent("", "text"),
            None,
            window,
            cx,
        );
        if let Some(f) = self.buffer_mut(id) {
            f.web = Some(tab);
        }
        id
    }

    /// Opens a link that was clicked: in a web tab, or in the default browser
    /// where the setting or the platform says so. `forwarded` for a loopback
    /// port that is reached through a forward.
    pub(crate) fn open_web_link(
        &mut self,
        url: &str,
        forwarded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // What a terminal prints is not to be trusted.
        let Some(url) = address::accept(url) else {
            log::warn!("editor: not opening an address that is too long or malformed");
            return;
        };
        if cx.global::<Config>().link_url_open == LinkUrlOpen::Browser || !available() {
            cx.open_url(&url);
            return;
        }
        let Some(tab) = self.tabs.get(self.active).map(|t| t.tree_id.get()) else {
            return;
        };
        self.raise_code_overlay();
        let open = self.tab_code().and_then(|code| {
            code.all_files().into_iter().find(|id| {
                self.buffer(*id)
                    .and_then(|f| f.web.as_ref())
                    .is_some_and(|w| address::same(&w.url, &url))
            })
        });
        let id = match open {
            Some(id) => {
                if forwarded {
                    self.editor_web_update(id, cx, |tab| tab.forwarded = true);
                }
                // Where it is, if that is the other group of a split.
                if let Some(code) = self.tab_code_mut()
                    && !code.files.contains(&id)
                {
                    code.swap_focus();
                }
                id
            }
            None => {
                let mut web = WebTab::new(url);
                web.forwarded = forwarded;
                self.editor_new_web_buffer(web, window, cx)
            }
        };
        self.editor_show_in_tab(tab, id, true, window, cx);
    }

    fn editor_web_popup(
        &mut self,
        opener: BufferId,
        url: String,
        popup: platform::Popup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shows = |code: Option<&super::TabCode>| code.is_some_and(|c| c.shows(opener));
        let tab = match shows(self.tab_code()) {
            true => self.tabs.get(self.active),
            false => self.tabs.iter().find(|t| shows(t.code.as_deref())),
        };
        // Dropping the popup tells the page it gets no window.
        let Some(tab) = tab.map(|t| t.tree_id.get()) else {
            return;
        };
        let mut web = WebTab::new(url);
        web.by_page = true;
        web.opener = Some(opener);
        let id = self.editor_new_web_buffer(web, window, cx);
        self.editor.web.popups.push((id, popup));
        self.editor_show_in_tab(tab, id, true, window, cx);
    }

    /// `window.close()`: a window a page opened closes with its tab, and the
    /// page that opened it comes back.
    fn editor_web_close(&mut self, id: BufferId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.buffer(id).and_then(|f| f.web.as_ref()) else {
            return;
        };
        if !tab.by_page {
            return;
        }
        let opener = tab.opener;
        let was_front = self.tab_code().and_then(super::TabCode::active_id) == Some(id);
        self.editor_drop_buffer(id, cx);
        if let Some(code) = self.tab_code_mut()
            && was_front
            && let Some(at) = code.files.iter().position(|f| Some(*f) == opener)
        {
            code.active = at;
            self.focus_editor(window, cx);
        }
    }

    pub(super) fn editor_web_command(
        &mut self,
        id: BufferId,
        command: address::PageCommand,
        cx: &mut Context<Self>,
    ) {
        match self.editor.web.live(id) {
            Some(view) => view.command(command),
            // A page that failed is made again.
            None if command == address::PageCommand::Reload => {
                self.editor.web.remove(id);
                cx.notify();
            }
            None => {}
        }
    }

    /// "Clear Web Tab Data". It takes a page of that profile to clear it.
    pub(crate) fn clear_web_data(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let web = self
            .editor
            .buffers
            .iter()
            .filter(|f| f.web.is_some())
            .find_map(|f| self.editor.web.live(f.id()));
        let events = self.editor.web.events.clone();
        if !web.is_some_and(|view| view.clear_data(events)) {
            window.push_notification(t(L10nKey::WebDataNeedsTab), cx);
        }
    }

    /// The row over a web page: where it is, and the ways around it.
    pub(super) fn render_web_header(
        &self,
        f: &OpenFile,
        slot: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use address::PageCommand;
        let id = f.id();
        let tab = f.web.clone().unwrap_or_default();
        let theme = cx.theme();
        let (fg, muted, warning) = (theme.foreground, theme.muted_foreground, theme.warning);
        let shown = tab.committed.then(|| address::display(&tab.url));
        let button = |name: &'static str, icon: IconName, tip: L10nKey| {
            Button::new((name, slot))
                .ghost()
                .xsmall()
                .icon(Icon::new(icon))
                .tooltip(t(tip))
        };
        let command = |button: Button, command: PageCommand, cx: &mut Context<Self>| {
            button.on_click(cx.listener(move |this, _, _, cx| {
                this.editor_web_command(id, command, cx);
            }))
        };
        let back = button("web-back", IconName::ArrowLeft, L10nKey::WebBack).disabled(!tab.back);
        let forward =
            button("web-forward", IconName::ArrowRight, L10nKey::WebForward).disabled(!tab.forward);
        let reload = match tab.loading {
            true => command(
                button("web-stop", IconName::Close, L10nKey::WebStop),
                PageCommand::Stop,
                cx,
            ),
            false => command(
                button("web-reload", IconName::Redo, L10nKey::Reload),
                PageCommand::Reload,
                cx,
            ),
        };
        let url = address::without_userinfo(&tab.url);
        let (copied, opened) = (url.clone(), url);
        h_flex()
            .id(("web-header", slot))
            .flex_none()
            .w_full()
            .items_center()
            .gap_1()
            .px(px(crate::ui::app::CONTENT_INSET))
            .py(px(2.))
            .text_size(gpui::rems(12. / 16.))
            .child(command(back, PageCommand::Back, cx))
            .child(command(forward, PageCommand::Forward, cx))
            .child(reload)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .px_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(muted)
                    .when_some(shown, |row, shown| {
                        row.when(shown.insecure, |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .mr_2()
                                    .text_color(warning)
                                    .child(t(L10nKey::WebNotSecure)),
                            )
                        })
                        .child(div().flex_none().child(shown.scheme))
                        .child(div().flex_none().text_color(fg).child(shown.host))
                        .child(div().min_w_0().truncate().child(shown.rest))
                    }),
            )
            .child(
                button("web-copy", IconName::Copy, L10nKey::WebCopyAddress).on_click(
                    move |_, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copied.clone()))
                    },
                ),
            )
            .child(
                button(
                    "web-browser",
                    IconName::ExternalLink,
                    L10nKey::PanelOpenInBrowser,
                )
                .on_click(move |_, _, cx| cx.open_url(&opened)),
            )
            .into_any_element()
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
