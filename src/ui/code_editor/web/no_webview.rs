//! Where there is no WebView2: no page is offered, so none is ever made.

use std::path::Path;

use gpui::Window;
use tty7_core::host::{Host, SharedHost};

use super::{BufferId, Event};

pub(super) fn available() -> bool {
    false
}

pub(super) enum Parent {}

pub(super) enum Site {}

pub(super) enum WebPage {}

pub(super) fn parent(_: &Window) -> Result<Parent, String> {
    Err("pages are not available here".into())
}

pub(super) fn locate(_: &dyn Host, _: &Path) -> Result<Site, String> {
    Err("pages are not available here".into())
}

pub(super) async fn open(
    parent: Parent,
    _: BufferId,
    _: SharedHost,
    _: Site,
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
}
