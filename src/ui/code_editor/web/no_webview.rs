//! Where there is no WebView2: no page is offered, so none is ever made.

use std::path::Path;

use gpui::Window;
use tty7_core::host::Host;

use super::address::PageCommand;
use super::{BufferId, Event, Show};

pub(super) fn available() -> bool {
    false
}

pub(super) enum Parent {}

pub(super) enum Site {}

pub(super) enum WebPage {}

pub(in crate::ui::code_editor) enum Popup {}

pub(super) fn parent(_: &Window) -> Result<Parent, String> {
    Err("pages are not available here".into())
}

pub(super) fn video_site(_: &dyn Host, _: &Path, _: &'static str) -> Result<Site, String> {
    Err("pages are not available here".into())
}

pub(super) fn locate(_: &dyn Host, _: &Path) -> Result<Site, String> {
    Err("pages are not available here".into())
}

pub(super) async fn open(
    parent: Parent,
    _: BufferId,
    _: Show,
    _: smol::channel::Sender<Event>,
) -> Result<WebPage, String> {
    match parent {}
}

impl WebPage {
    pub(super) fn set_bounds(&self, _: i32, _: i32, _: i32, _: i32) {
        match *self {}
    }

    pub(super) fn show(&self, _: bool) {
        match *self {}
    }

    pub(super) fn enable(&self, _: bool) {
        match *self {}
    }

    pub(super) fn focus_parent(&self) {
        match *self {}
    }

    pub(super) fn reload(&self) {
        match *self {}
    }

    pub(super) fn command(&self, _: PageCommand) {
        match *self {}
    }

    pub(super) fn clear_data(&self, _: smol::channel::Sender<Event>) -> bool {
        match *self {}
    }
}
