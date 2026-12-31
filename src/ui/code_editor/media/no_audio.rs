//! Where audio is not played in the editor: nothing is recognised as audio, so
//! it goes to the desktop. Linux, for now: playing there needs ALSA to build
//! and to run, which tty7's builds and packages do not bring.

use std::path::Path;

use gpui::{AnyElement, Context, KeyDownEvent, SharedString, Window};

use super::{MediaView, Sniffed};

/// Never made.
pub(in crate::ui::code_editor) enum Track {}

impl Track {
    pub(super) fn held_bytes(&self) -> u64 {
        match *self {}
    }
}

#[derive(Default)]
pub(super) struct View;

pub(super) fn read_limit(_: &Path) -> Option<u64> {
    None
}

pub(super) fn read(bytes: Vec<u8>, _: bool) -> Sniffed {
    Sniffed::Other(bytes)
}

impl MediaView {
    pub(in crate::ui::code_editor) fn audio_playing(&self) -> bool {
        false
    }
    pub(super) fn audio_named(&mut self, _: SharedString, _: &mut Context<Self>) {}
    pub(super) fn audio_install(&mut self, track: &Track) {
        match *track {}
    }
    pub(super) fn audio_defer_reload(&mut self) -> bool {
        false
    }
    pub(super) fn audio_take_reload(&mut self) -> bool {
        false
    }
    pub(super) fn audio_key(&mut self, _: &KeyDownEvent, _: &mut Window, _: &mut Context<Self>) {}
    pub(super) fn audio_render(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<AnyElement> {
        None
    }
}
