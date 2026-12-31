//! A page: a WebView2 in a child window of ours. A file's page serves its own
//! files (see `rules`) and is held to showing them; a web tab's goes about the
//! web and no further (see `address`).

#[path = "webview2/rules.rs"]
mod rules;

use std::cell::Cell;
use std::num::NonZeroIsize;

use gpui::Window;
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AcceleratorKeyPressedEventHandler, ClearBrowsingDataCompletedHandler,
    DocumentTitleChangedEventHandler, DownloadStartingEventHandler, FocusChangedEventHandler,
    HistoryChangedEventHandler, LaunchingExternalUriSchemeEventHandler,
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, PermissionRequestedEventHandler, ProcessFailedEventHandler,
    ScreenCaptureStartingEventHandler, SourceChangedEventHandler, WindowCloseRequestedEventHandler,
    take_pwstr,
};
use windows061::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows061::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, VIRTUAL_KEY, VK_CONTROL, VK_MENU, VK_RMENU, VK_SHIFT,
};
use windows061::Win32::UI::WindowsAndMessaging::{
    PostMessageW, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};
use windows061::core::{BOOL, HSTRING, Interface as _, PWSTR};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{WebViewBuilder, WebViewBuilderExtWindows as _, WebViewExtWindows as _};

use super::address::{self, Navigation, PageCommand};
use super::{BufferId, Event, Show};
pub(super) use rules::{Site, locate, video_site};

/// Without DirectComposition, GPUI's surface does not let a child window show
/// through it. Read the way GPUI reads it.
pub(super) fn available() -> bool {
    !std::env::var("GPUI_DISABLE_DIRECT_COMPOSITION")
        .is_ok_and(|value| value == "true" || value == "1")
}

/// Our own window, as the webview wants to be told of it.
#[derive(Clone, Copy)]
pub(super) struct Parent(NonZeroIsize);

impl HasWindowHandle for Parent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let handle = RawWindowHandle::Win32(Win32WindowHandle::new(self.0));
        // SAFETY: our window outlives the pages in it; a handle gone stale
        // only makes creating the page fail.
        Ok(unsafe { WindowHandle::borrow_raw(handle) })
    }
}

/// The one way to a page, and refused under test: no test creates a webview.
pub(super) fn parent(window: &Window) -> Result<Parent, String> {
    if cfg!(test) {
        return Err("no webview under test".into());
    }
    match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => Ok(Parent(handle.hwnd)),
        _ => Err("no window handle".into()),
    }
}

/// A window a page is waiting for. Dropped unanswered, the page gets none.
pub(in crate::ui::code_editor) struct Popup {
    args: ICoreWebView2NewWindowRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
    /// The opener's, which the window has to share.
    environment: ICoreWebView2Environment,
}

impl Drop for Popup {
    fn drop(&mut self) {
        // SAFETY: a COM call on the thread that made the webview.
        unsafe {
            let _ = self.deferral.Complete();
        }
    }
}

pub(super) struct WebPage {
    view: wry::WebView,
    /// The file's own address; the page may have followed a link since. None
    /// for a web tab.
    file: Option<String>,
    bounds: Cell<(i32, i32, i32, i32)>,
    visible: Cell<bool>,
    enabled: Cell<bool>,
}

pub(super) async fn open(
    parent: Parent,
    id: BufferId,
    show: Show,
    events: smol::channel::Sender<Event>,
) -> Result<WebPage, String> {
    let web = matches!(show, Show::Web { .. });
    // Never the user's Edge profile, and never the folder beside the
    // executable that WebView2 would fall back to. Web tabs keep theirs; files
    // keep nothing, in a folder of their own.
    let data = tty7_core::core::config::config_dir_path()
        .ok_or("no data folder")?
        .join(if web { "web" } else { "webview" });
    let mut context = wry::WebContext::new(Some(data));
    let mut builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_visible(false)
        .with_focused(false)
        .with_incognito(!web)
        .with_devtools(false)
        .with_clipboard(false)
        .with_browser_accelerator_keys(false)
        .with_default_context_menus(false);
    let (mut file, mut origin, mut popup) = (None, None, None);
    let url;
    match show {
        Show::File { host, site } => {
            (url, origin) = (site.url.clone(), Some(site.origin.clone()));
            file = Some(site.url.clone());
            builder = builder.with_asynchronous_custom_protocol(
                rules::SCHEME.into(),
                move |_, request, responder| {
                    let (host, site) = (host.clone(), site.clone());
                    smol::unblock(move || {
                        responder.respond(rules::respond(&*host, &site, &request))
                    })
                    .detach();
                },
            );
        }
        Show::Web {
            url: asked,
            popup: waiting,
        } => {
            url = asked;
            if let Some(waiting) = &waiting {
                builder = builder.with_environment(waiting.environment.clone());
            }
            popup = waiting;
        }
    }
    let view = builder
        .build_as_child_async(&parent)
        .await
        .map_err(|e| e.to_string())?;
    // Asked for above, and quietly left out by a runtime too old to have it.
    // Checked both ways: a web tab must not be private, nor a file anything else.
    if in_private(&view).ok() != Some(!web) {
        return Err("the installed WebView2 is too old".into());
    }
    // Everything is locked down before the page is asked for.
    restrict(&view, parent, id, origin, events).map_err(|e| e.to_string())?;
    match popup {
        // The window goes to the page that asked, which then loads it.
        Some(popup) => {
            // SAFETY: COM calls on the thread that made both webviews.
            unsafe { popup.args.SetNewWindow(&view.webview()) }.map_err(|e| e.to_string())?;
        }
        None => view.load_url(&url).map_err(|e| e.to_string())?,
    }
    Ok(WebPage {
        view,
        file,
        bounds: Default::default(),
        visible: Cell::new(false),
        enabled: Cell::new(true),
    })
}

fn in_private(view: &wry::WebView) -> windows061::core::Result<bool> {
    let mut on = BOOL::default();
    // SAFETY: COM calls on the thread that made the webview.
    unsafe {
        let profile = view.webview().cast::<ICoreWebView2_13>()?.Profile()?;
        profile.IsInPrivateModeEnabled(&mut on)?;
    }
    Ok(on.as_bool())
}

fn pwstr(read: impl FnOnce(*mut PWSTR) -> windows061::core::Result<()>) -> String {
    let mut out = PWSTR::null();
    match read(&mut out) {
        Ok(()) => take_pwstr(out),
        Err(_) => String::new(),
    }
}

fn down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: reads this thread's key state.
    unsafe { GetKeyState(key.0 as i32) < 0 }
}

fn restrict(
    view: &wry::WebView,
    parent: Parent,
    id: BufferId,
    // A file page's own; None for a web tab.
    origin: Option<String>,
    events: smol::channel::Sender<Event>,
) -> windows061::core::Result<()> {
    let web = origin.is_none();
    let core = view.webview();
    let controller = view.controller();
    let mut token = 0;
    // SAFETY: COM calls on the thread that made the webview.
    unsafe {
        let settings = core.Settings()?;
        // wry injects its `window.ipc` shim whether or not anything listens;
        // with messages off it reaches nothing.
        settings.SetIsWebMessageEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetAreDevToolsEnabled(false)?;
        if let Ok(settings) = settings.cast::<ICoreWebView2Settings4>() {
            settings.SetIsPasswordAutosaveEnabled(false)?;
            settings.SetIsGeneralAutofillEnabled(false)?;
        }
        // A file dropped on the page would be opened by it.
        controller
            .cast::<ICoreWebView2Controller4>()?
            .SetAllowExternalDrop(false)?;

        core.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| match args {
                Some(args) => args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY),
                None => Ok(()),
            })),
            &mut token,
        )?;
        let tx = events.clone();
        core.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    args.SetCancel(true)?;
                    args.SetHandled(true)?;
                    if web {
                        let _ = tx.try_send(Event::Download);
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        if let Ok(core) = core.cast::<ICoreWebView2_18>() {
            core.add_LaunchingExternalUriScheme(
                &LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| match args {
                    Some(args) => args.SetCancel(true),
                    None => Ok(()),
                })),
                &mut token,
            )?;
        }
        if let Ok(core) = core.cast::<ICoreWebView2_27>() {
            core.add_ScreenCaptureStarting(
                &ScreenCaptureStartingEventHandler::create(Box::new(|_, args| match args {
                    Some(args) => args.SetCancel(true),
                    None => Ok(()),
                })),
                &mut token,
            )?;
        }

        let (home, tx) = (origin.clone(), events.clone());
        core.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let url = pwstr(|out| args.Uri(out));
                let mut clicked = BOOL::default();
                args.IsUserInitiated(&mut clicked)?;
                let verdict = match &home {
                    Some(home) => rules::navigation(&url, home, clicked.as_bool()),
                    None => address::navigation(&url, clicked.as_bool()),
                };
                match verdict {
                    Navigation::Stay if web => {
                        let _ = tx.try_send(Event::Loading(id, true));
                    }
                    Navigation::Stay => {}
                    other => {
                        args.SetCancel(true)?;
                        if other == Navigation::Browse {
                            let _ = tx.try_send(Event::Browse(url));
                        }
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        let tx = events.clone();
        core.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |core, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                args.SetHandled(true)?;
                let url = pwstr(|out| args.Uri(out));
                let mut clicked = BOOL::default();
                args.IsUserInitiated(&mut clicked)?;
                let verdict = match &origin {
                    Some(origin) => rules::navigation(&url, origin, clicked.as_bool()),
                    None => address::popup(&url, clicked.as_bool()),
                };
                match verdict {
                    // A web page's window is another web tab, which answers
                    // for it once it has a webview.
                    Navigation::Stay if web => {
                        if let Some(core) = core {
                            let popup = Popup {
                                environment: core.cast::<ICoreWebView2_2>()?.Environment()?,
                                deferral: args.GetDeferral()?,
                                args,
                            };
                            let _ = tx.try_send(Event::Popup(id, url, popup));
                        }
                    }
                    // A file's page has no other windows: a link of its own
                    // that asks for one opens here.
                    Navigation::Stay if clicked.as_bool() => {
                        if let Some(core) = core {
                            core.Navigate(&HSTRING::from(url))?;
                        }
                    }
                    Navigation::Browse => {
                        let _ = tx.try_send(Event::Browse(url));
                    }
                    _ => {}
                }
                Ok(())
            })),
            &mut token,
        )?;

        let on_focus = |event: fn(BufferId) -> Event| {
            let tx = events.clone();
            FocusChangedEventHandler::create(Box::new(move |_, _| {
                let _ = tx.try_send(event(id));
                Ok(())
            }))
        };
        controller.add_GotFocus(&on_focus(Event::Focus), &mut token)?;
        controller.add_LostFocus(&on_focus(Event::Blur), &mut token)?;
        let tx = events.clone();
        core.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                args.ProcessFailedKind(&mut kind)?;
                // Others, such as the GPU process, restart by themselves.
                if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                    || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                {
                    let _ = tx.try_send(Event::Gone(id));
                }
                Ok(())
            })),
            &mut token,
        )?;

        if web {
            report(&core, id, events.clone())?;
        }

        let app = parent.0.get();
        let pages = web.then(|| core.clone());
        controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                args.KeyEventKind(&mut kind)?;
                let (mut key, mut lparam) = (0, 0);
                args.VirtualKey(&mut key)?;
                args.KeyEventLParam(&mut lparam)?;
                let post = |message| {
                    PostMessageW(
                        Some(HWND(app as _)),
                        message,
                        WPARAM(key as usize),
                        LPARAM(lparam as isize),
                    )
                };
                let message = match kind {
                    COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN => WM_KEYDOWN,
                    COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN => WM_SYSKEYDOWN,
                    // A modifier may have gone down while the app had the
                    // keyboard, so the app hears of its release as well.
                    COREWEBVIEW2_KEY_EVENT_KIND_KEY_UP if rules::modifier(key) => {
                        return post(WM_KEYUP);
                    }
                    COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_UP if rules::modifier(key) => {
                        return post(WM_SYSKEYUP);
                    }
                    _ => return Ok(()),
                };
                let control = down(VK_CONTROL);
                let held = rules::Held {
                    control,
                    shift: down(VK_SHIFT),
                    alt: down(VK_MENU),
                    alt_graph: control && down(VK_RMENU),
                };
                if let Some(core) = &pages
                    && !held.alt_graph
                    && let Some(command) =
                        address::page_command(key, held.control, held.shift, held.alt)
                {
                    args.SetHandled(true)?;
                    run(core, command)?;
                } else if !rules::page_keeps(key, held) {
                    args.SetHandled(true)?;
                    post(message)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// What only a web tab tells the app: where it is, and how it is getting on.
///
/// # Safety
/// COM calls, on the thread that made the webview.
unsafe fn report(
    core: &ICoreWebView2,
    id: BufferId,
    events: smol::channel::Sender<Event>,
) -> windows061::core::Result<()> {
    let mut token = 0;
    unsafe {
        let tx = events.clone();
        core.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |core, _| {
                if let Some(core) = core {
                    let _ = tx.try_send(Event::Source(id, pwstr(|out| core.Source(out))));
                }
                Ok(())
            })),
            &mut token,
        )?;
        let tx = events.clone();
        core.add_DocumentTitleChanged(
            &DocumentTitleChangedEventHandler::create(Box::new(move |core, _| {
                if let Some(core) = core {
                    let _ = tx.try_send(Event::Title(id, pwstr(|out| core.DocumentTitle(out))));
                }
                Ok(())
            })),
            &mut token,
        )?;
        let tx = events.clone();
        core.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |core, _| {
                if let Some(core) = core {
                    let (mut back, mut forward) = (BOOL::default(), BOOL::default());
                    core.CanGoBack(&mut back)?;
                    core.CanGoForward(&mut forward)?;
                    let _ = tx.try_send(Event::History(id, back.as_bool(), forward.as_bool()));
                }
                Ok(())
            })),
            &mut token,
        )?;
        let tx = events.clone();
        core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |_, _| {
                let _ = tx.try_send(Event::Loading(id, false));
                Ok(())
            })),
            &mut token,
        )?;
        core.add_WindowCloseRequested(
            &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                let _ = events.try_send(Event::Close(id));
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// # Safety
/// COM calls, on the thread that made the webview.
unsafe fn run(core: &ICoreWebView2, command: PageCommand) -> windows061::core::Result<()> {
    unsafe {
        match command {
            PageCommand::Reload => core.Reload(),
            PageCommand::Stop => core.Stop(),
            PageCommand::Back => core.GoBack(),
            PageCommand::Forward => core.GoForward(),
        }
    }
}

impl WebPage {
    pub(super) fn command(&self, command: PageCommand) {
        // SAFETY: on the thread that made the webview.
        unsafe {
            let _ = run(&self.view.webview(), command);
        }
    }

    /// Clears the whole of this page's profile; `false` when it cannot.
    pub(super) fn clear_data(&self, events: smol::channel::Sender<Event>) -> bool {
        let done = ClearBrowsingDataCompletedHandler::create(Box::new(move |result| {
            let _ = events.try_send(Event::Cleared(result.is_ok()));
            Ok(())
        }));
        let clear = || -> windows061::core::Result<()> {
            // SAFETY: COM calls on the thread that made the webview.
            unsafe {
                let core = self.view.webview().cast::<ICoreWebView2_13>()?;
                core.Profile()?
                    .cast::<ICoreWebView2Profile2>()?
                    .ClearBrowsingDataAll(&done)
            }
        };
        clear().is_ok()
    }

    /// In device pixels, from the window's top left.
    pub(super) fn set_bounds(&self, x: i32, y: i32, width: i32, height: i32) {
        if self.bounds.replace((x, y, width, height)) == (x, y, width, height) {
            return;
        }
        let _ = self.view.set_bounds(wry::Rect {
            position: PhysicalPosition::new(x, y).into(),
            size: PhysicalSize::new(width as u32, height as u32).into(),
        });
    }

    pub(super) fn show(&self, visible: bool) {
        if self.visible.replace(visible) != visible {
            let _ = self.view.set_visible(visible);
        }
    }

    /// Whether the page takes the mouse.
    pub(super) fn enable(&self, enabled: bool) {
        if self.enabled.replace(enabled) == enabled {
            return;
        }
        let mut child = HWND::default();
        // SAFETY: the webview's own window, on the thread that made it.
        unsafe {
            if self.view.controller().ParentWindow(&mut child).is_ok() {
                let _ = EnableWindow(child, enabled);
            }
        }
    }

    pub(super) fn focus_parent(&self) {
        let _ = self.view.focus_parent();
    }

    /// Shows the file as it is now, from wherever its links have led.
    pub(super) fn reload(&self) {
        let Some(url) = &self.file else {
            return;
        };
        let core = self.view.webview();
        // SAFETY: on the thread that made the webview.
        unsafe {
            // Reloading keeps the scroll position; going there anew does not.
            if rules::same_file(&pwstr(|out| core.Source(out)), url) {
                let _ = core.Reload();
            } else {
                let _ = self.view.load_url(url);
            }
        }
    }
}
