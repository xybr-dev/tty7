//! Audio in a media buffer: a name, a play button, where it is and how loud.
//!
//! The UI thread never decodes or touches a device (see [`player`]). Nothing
//! here starts playing by itself: only [`MediaView::audio_toggle`], and a seek
//! or restart of what is already playing, ever ask for sound. Playing carries
//! on while other files and tabs are looked at, and stops with the buffer.

mod player;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, KeyDownEvent, SharedString, Subscription, Task, Window, div,
    px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::slider::{Slider, SliderEvent, SliderState};
use gpui_component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};

use self::player::{Bytes, Player, Session, Status, Stream};
use super::{Info, Kind, Media, MediaView, Mode, Opened, PictureCache, Sniffed, State};
use crate::ui::i18n::{L10nKey, t};

/// The largest audio file read, and only under its own extension.
const MAX_AUDIO_BYTES: u64 = 128 * 1024 * 1024;
/// How often the time and the seek bar move while playing.
const TICK: Duration = Duration::from_millis(200);
/// What an arrow key skips.
const SKIP: Duration = Duration::from_secs(5);
/// The seek bar's steps: a third of a second in an hour.
const SEEK_STEPS: f32 = 10_000.;

pub(super) fn read_limit(path: &Path) -> Option<u64> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "mp3" | "wav" | "flac" | "ogg" | "oga" | "m4a" | "m4b" | "aac"
    )
    .then_some(MAX_AUDIO_BYTES)
}

/// The kind of audio `bytes` are, by their content, as the extension it
/// usually goes by. Stricter than the decoder's own probe, which hunts for a
/// frame anywhere and would find one in many a file that is not audio.
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    let at = |from: usize, magic: &[u8]| bytes.get(from..from + magic.len()) == Some(magic);
    if at(0, b"RIFF") && at(8, b"WAVE") {
        return Some("wav");
    }
    // The first block is the stream's description, 34 bytes of it.
    if at(0, b"fLaC") && bytes.get(4).is_some_and(|b| b & 0x7f == 0) && at(5, &[0, 0, 34]) {
        return Some("flac");
    }
    if at(0, b"OggS\0") {
        // Only Vorbis: there is no decoder for Opus, and video comes in Ogg
        // too. Each stream starts with a page of its own naming its codec.
        let head = &bytes[..bytes.len().min(512)];
        let names = |magic: &[u8]| head.windows(magic.len()).any(|w| w == magic);
        return (names(b"\x01vorbis") && !names(b"\x80theora")).then_some("ogg");
    }
    if at(4, b"ftyp") {
        return is_sound_only_mp4(bytes).then_some("m4a");
    }
    // Tags come first in many MP3s, and in some AAC and FLAC files.
    let mut start = 0;
    if at(0, b"ID3") {
        let size = bytes.get(6..10)?;
        if size.iter().any(|b| b & 0x80 != 0) {
            return None;
        }
        start = 10 + size.iter().fold(0, |n, b| n << 7 | usize::from(*b));
        start += bytes.get(start..)?.iter().take_while(|b| **b == 0).count();
        if at(start, b"fLaC") {
            return Some("flac");
        }
    }
    let rest = bytes.get(start..)?;
    // Two frames in a row, unless the file ends with the first.
    let framed = |length: fn(&[u8]) -> Option<usize>| {
        length(rest).is_some_and(|n| {
            rest.get(n..).is_none_or(|next| {
                next.len() < 7 || next.starts_with(b"TAG") || length(next).is_some()
            })
        })
    };
    if framed(mp3_frame) {
        Some("mp3")
    } else if framed(adts_frame) {
        Some("aac")
    } else {
        None
    }
}

/// The length of the MPEG layer III frame whose header `bytes` begins with.
fn mp3_frame(bytes: &[u8]) -> Option<usize> {
    let &[0xff, b, c, _] = bytes.first_chunk::<4>()? else {
        return None;
    };
    let (version, layer) = ((b >> 3) & 3, (b >> 1) & 3);
    let (bitrate, rate) = (usize::from(c >> 4), usize::from((c >> 2) & 3));
    if b & 0xe0 != 0xe0 || version == 1 || layer != 1 || bitrate == 0 || bitrate == 15 || rate == 3
    {
        return None;
    }
    let first = version == 3;
    let kbps: [usize; 15] = if first {
        [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ]
    } else {
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
    };
    let hz = [44_100, 48_000, 32_000][rate]
        >> match version {
            3 => 0,
            2 => 1,
            _ => 2,
        };
    let slots = if first { 144 } else { 72 };
    Some(slots * kbps[bitrate] * 1000 / hz + usize::from((c >> 1) & 1))
}

/// The length of the ADTS frame whose header `bytes` begins with.
fn adts_frame(bytes: &[u8]) -> Option<usize> {
    let &[0xff, b, c, d, e, f, _] = bytes.first_chunk::<7>()? else {
        return None;
    };
    if b & 0xf6 != 0xf0 || (c >> 2) & 0xf >= 13 {
        return None;
    }
    let length = usize::from(d & 3) << 11 | usize::from(e) << 3 | usize::from(f >> 5);
    (length >= 7).then_some(length)
}

/// The boxes directly inside `bytes`, as type and body. One cut short keeps
/// what there is of it.
fn boxes(mut bytes: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    std::iter::from_fn(move || {
        let head = bytes.first_chunk::<8>()?;
        let mut size = u64::from(u32::from_be_bytes(head[..4].try_into().ok()?));
        let mut from = 8;
        if size == 1 {
            size = u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?);
            from = 16;
        } else if size == 0 {
            size = bytes.len() as u64;
        }
        let size = usize::try_from(size).unwrap_or(usize::MAX).min(bytes.len());
        if size < from {
            return None;
        }
        let found = (&bytes[4..8], &bytes[from..size]);
        bytes = &bytes[size..];
        Some(found)
    })
}

/// Whether an MP4 has a sound track and no video: one with both is a film, and
/// stays with whatever plays films. So does one whose tables claim more than
/// they hold: the decoder makes room for the claim, and running out of memory
/// is not a panic it could be caught in.
fn is_sound_only_mp4(bytes: &[u8]) -> bool {
    fn inside<'a>(bytes: &'a [u8], name: &'static [u8]) -> impl Iterator<Item = &'a [u8]> {
        boxes(bytes).filter(move |b| b.0 == name).map(|b| b.1)
    }
    let mut sound = false;
    for media in inside(bytes, b"moov")
        .flat_map(|moov| inside(moov, b"trak"))
        .flat_map(|trak| inside(trak, b"mdia"))
    {
        for handler in inside(media, b"hdlr") {
            match handler.get(8..12) {
                Some(b"vide") => return false,
                Some(b"soun") => sound = true,
                _ => {}
            }
        }
        let mut tables = inside(media, b"minf")
            .flat_map(|minf| inside(minf, b"stbl"))
            .flat_map(boxes);
        if !tables.all(|(name, table)| table_fits(name, table)) {
            return false;
        }
    }
    sound
}

/// Whether a sample table is as long as its entry count says.
fn table_fits(name: &[u8], table: &[u8]) -> bool {
    // Where the count is, and how long an entry.
    let (at, entry) = match name {
        // One size for every sample needs no entries.
        b"stsz" if table.len() >= 12 && table[4..8] != [0; 4] => return true,
        b"stsz" => (8, 4),
        b"stco" => (4, 4),
        b"stts" | b"co64" => (4, 8),
        b"stsc" => (4, 12),
        _ => return true,
    };
    table
        .get(at..)
        .and_then(|rest| rest.split_first_chunk::<4>())
        .is_some_and(|(count, entries)| {
            u64::from(u32::from_be_bytes(*count)) * entry <= entries.len() as u64
        })
}

/// An audio file, ready to play: the compressed bytes, decoded as they go.
pub(in crate::ui::code_editor) struct Track {
    data: Bytes,
    extension: &'static str,
    /// `None` where the file does not say.
    duration: Option<Duration>,
}

impl Track {
    pub(super) fn held_bytes(&self) -> u64 {
        self.data.0.len() as u64
    }
}

/// The audio in `bytes`, if it is some. Without `decode` only its kind is
/// looked at. Runs on the host's thread.
pub(super) fn read(bytes: Vec<u8>, decode: bool) -> Sniffed {
    let Some(extension) = sniff(&bytes) else {
        return Sniffed::Other(bytes);
    };
    let info = Info {
        kind: Kind::Audio,
        width: 0,
        height: 0,
        file_len: bytes.len() as u64,
    };
    if !decode {
        return Sniffed::Media(Opened { info, media: None });
    }
    let data = Bytes(Arc::new(bytes));
    let opened = std::panic::catch_unwind(|| {
        Stream::open(data.clone(), extension)?;
        Some(player::duration(data.clone(), extension))
    });
    match opened {
        Ok(Some(duration)) => Sniffed::Media(Opened {
            info,
            media: Some(Media::Audio(Track {
                data,
                extension,
                duration,
            })),
        }),
        Ok(None) | Err(_) => Sniffed::Unreadable,
    }
}

/// Where the listener is in a file. Kept beside the track rather than in it,
/// so it outlasts an eviction or a reload.
#[derive(Default)]
pub(super) struct View {
    name: SharedString,
    /// Where it stopped; while playing the session knows better.
    position: Duration,
    /// Played to the end, so that playing again starts over.
    ended: bool,
    playing: Option<Playing>,
    /// Where the seek bar is being dragged to.
    scrub: Option<Duration>,
    /// Why it stopped, when nobody asked it to.
    problem: Option<L10nKey>,
    /// The file changed while this was playing the old one.
    reload_due: bool,
    bars: Option<Bars>,
}

struct Playing {
    session: Arc<Session>,
    _tick: Task<()>,
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.session.stop();
    }
}

/// The two sliders' state, made when first drawn.
struct Bars {
    seek: Entity<SliderState>,
    volume: Entity<SliderState>,
    _subs: [Subscription; 2],
}

fn audio_player(cx: &mut App) -> &mut Player {
    cx.default_global::<Player>()
}

/// `m:ss`, or `h:mm:ss` from an hour up.
fn clock(at: Duration) -> String {
    let seconds = at.as_secs();
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

impl MediaView {
    fn audio(&self) -> Option<&View> {
        match &self.mode {
            Mode::Audio(view) => Some(view),
            _ => None,
        }
    }

    fn audio_mut(&mut self) -> Option<&mut View> {
        match &mut self.mode {
            Mode::Audio(view) => Some(view),
            _ => None,
        }
    }

    fn track(&self) -> Option<&Track> {
        match &self.state {
            State::Loaded(Media::Audio(track)) => Some(track),
            _ => None,
        }
    }

    pub(in crate::ui::code_editor) fn audio_playing(&self) -> bool {
        self.audio()
            .and_then(|v| v.playing.as_ref())
            .is_some_and(|p| p.session.live())
    }

    fn audio_position(&self) -> Duration {
        self.audio().map_or(Duration::ZERO, |v| {
            v.playing
                .as_ref()
                .map_or(v.position, |p| p.session.position())
        })
    }

    pub(super) fn audio_named(&mut self, name: SharedString, cx: &mut Context<Self>) {
        if let Some(view) = self.audio_mut()
            && view.name != name
        {
            view.name = name;
            cx.notify();
        }
    }

    /// New content: a place that is no longer inside it goes back to the
    /// start.
    pub(super) fn audio_install(&mut self, track: &Track) {
        // One stopped by another file still has its place to hand over.
        self.audio_settle();
        let Some(view) = self.audio_mut() else {
            return;
        };
        if let Some(length) = track.duration {
            if view.position > length {
                view.position = Duration::ZERO;
            }
            view.ended = view.position >= length;
        }
    }

    /// Whether a reload has to wait: what is playing plays on, and the file is
    /// read again once it stops.
    pub(super) fn audio_defer_reload(&mut self) -> bool {
        let playing = self.audio_playing();
        if let Some(view) = self.audio_mut()
            && playing
        {
            view.reload_due = true;
        }
        playing
    }

    /// Whether a reload that waited can go ahead now; asked once.
    pub(super) fn audio_take_reload(&mut self) -> bool {
        if self.audio_playing() {
            return false;
        }
        self.audio_mut()
            .is_some_and(|v| std::mem::take(&mut v.reload_due))
    }

    /// Notes why and where a session that is no longer live left off.
    fn audio_settle(&mut self) -> bool {
        let length = self.track().and_then(|t| t.duration);
        let Some(view) = self.audio_mut() else {
            return false;
        };
        let Some(playing) = view.playing.take_if(|p| !p.session.live()) else {
            return false;
        };
        view.position = playing.session.position();
        match playing.session.status() {
            // By another file starting.
            Status::Stopped | Status::Playing => {}
            Status::Ended => {
                view.ended = true;
                view.position = length.unwrap_or(view.position);
            }
            Status::NoDevice => view.problem = Some(L10nKey::EditorAudioNoDevice),
            Status::Broken => view.problem = Some(L10nKey::EditorAudioFailed),
        }
        true
    }

    /// Plays from `from`, pausing whatever else was playing.
    fn audio_start(&mut self, from: Duration, cx: &mut Context<Self>) {
        let Some((data, extension)) = self.track().map(|t| (t.data.clone(), t.extension)) else {
            return;
        };
        let session = audio_player(cx).play(data, extension, from);
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if !this
                    .update(cx, |this, cx| this.audio_tick(cx))
                    .unwrap_or(false)
                {
                    break;
                }
            }
        });
        if let Some(view) = self.audio_mut() {
            view.playing = Some(Playing {
                session,
                _tick: tick,
            });
            view.ended = false;
            view.problem = None;
        }
        cx.notify();
    }

    /// While playing: repaints a buffer that is on screen, and any buffer once
    /// it stops, so the file strip follows. `false` ends the ticking.
    fn audio_tick(&mut self, cx: &mut Context<Self>) -> bool {
        if self.audio_settle() {
            cx.notify();
            return false;
        }
        let id = cx.entity_id();
        let shown = cx
            .default_global::<PictureCache>()
            .on_screen
            .iter()
            .any(|(_, ids)| ids.contains(&id));
        if shown {
            cx.notify();
        }
        true
    }

    fn audio_toggle(&mut self, cx: &mut Context<Self>) {
        self.audio_settle();
        let position = self.audio_position();
        let Some(view) = self.audio_mut() else {
            return;
        };
        if view.playing.take().is_some() {
            view.position = position;
            cx.notify();
            return;
        }
        let from = if view.ended { Duration::ZERO } else { position };
        self.audio_start(from, cx);
    }

    /// Moves to `to`, playing on from there if it was playing.
    fn audio_seek(&mut self, to: Duration, cx: &mut Context<Self>) {
        self.audio_settle();
        let length = self.track().and_then(|t| t.duration);
        let to = length.map_or(to, |length| to.min(length));
        let ended = length.is_some_and(|length| to >= length);
        let playing = self.audio_playing();
        if playing && !ended {
            self.audio_start(to, cx);
            return;
        }
        if let Some(view) = self.audio_mut() {
            view.playing = None;
            view.position = to;
            view.ended = ended;
            cx.notify();
        }
    }

    pub(super) fn audio_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A chord belongs to the app.
        if self.audio().is_none() || event.keystroke.modifiers.modified() {
            return;
        }
        let at = self.audio_position();
        match event.keystroke.key.as_str() {
            // The play button, tabbed to, answers to space itself.
            "space" if !self.focus.is_focused(window) => return,
            "space" if !event.is_held => self.audio_toggle(cx),
            "space" => {}
            "left" => self.audio_seek(at.saturating_sub(SKIP), cx),
            "right" => self.audio_seek(at + SKIP, cx),
            "home" => self.audio_seek(Duration::ZERO, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn audio_bars(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<SliderState>, Entity<SliderState>)> {
        if self.audio()?.bars.is_none() {
            let seek = cx.new(|_| SliderState::new().max(SEEK_STEPS).step(1.));
            let volume = cx.new(|_| SliderState::new().max(1.).step(0.01));
            let on_seek = cx.subscribe(&seek, |this: &mut Self, _, event, cx| {
                let (value, released) = match event {
                    SliderEvent::Change(value) => (value.end(), false),
                    SliderEvent::Release(value) => (value.end(), true),
                };
                let Some(length) = this.track().and_then(|t| t.duration) else {
                    return;
                };
                let to = length.mul_f32((value / SEEK_STEPS).clamp(0., 1.));
                // Only the release seeks: a drag would start over at every
                // step of the way.
                if released {
                    if let Some(view) = this.audio_mut() {
                        view.scrub = None;
                    }
                    this.audio_seek(to, cx);
                } else if let Some(view) = this.audio_mut() {
                    view.scrub = Some(to);
                    cx.notify();
                }
            });
            let on_volume = cx.subscribe(&volume, |_, _, event, cx| {
                if let SliderEvent::Change(value) = event {
                    audio_player(cx).set_volume(value.end());
                    cx.notify();
                }
            });
            self.audio_mut()?.bars = Some(Bars {
                seek,
                volume,
                _subs: [on_seek, on_volume],
            });
        }
        let bars = self.audio()?.bars.as_ref()?;
        Some((bars.seek.clone(), bars.volume.clone()))
    }

    /// The controls, once there is a track to control.
    pub(super) fn audio_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let length = self.track()?.duration;
        let (seek, volume) = self.audio_bars(cx)?;
        let playing = self.audio_playing();
        let view = self.audio()?;
        let at = view.scrub.unwrap_or_else(|| self.audio_position());
        let (name, problem) = (view.name.clone(), view.problem);
        let time = match length {
            Some(length) => format!("{} / {}", clock(at), clock(length)),
            None => clock(at),
        };
        let done = length.map_or(0., |length| {
            (at.as_secs_f32() / length.as_secs_f32()).min(1.) * SEEK_STEPS
        });
        let loud = audio_player(cx).volume();
        for (bar, value) in [(&seek, done.round()), (&volume, loud)] {
            bar.update(cx, |bar, cx| {
                if bar.value().end() != value {
                    bar.set_value(value, window, cx);
                }
            });
        }
        let (label, icon) = if playing {
            (t(L10nKey::EditorAudioPause), "icons/pause.svg")
        } else {
            (t(L10nKey::EditorAudioPlay), "icons/play.svg")
        };
        let muted = cx.theme().muted_foreground;
        let slider = |id: &'static str, label: L10nKey, bar: Slider| {
            div()
                .id(id)
                .role(gpui::Role::Slider)
                .aria_label(t(label))
                .child(bar)
        };
        Some(
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .px_4()
                .child(div().max_w_full().truncate().child(name))
                .child(
                    h_flex()
                        .w_full()
                        .max_w(px(480.))
                        .items_center()
                        .gap_3()
                        .child(
                            Button::new("editor-audio-play")
                                .ghost()
                                .small()
                                .icon(Icon::empty().path(icon))
                                .accessible_label(label)
                                .tooltip(label)
                                .on_click(cx.listener(|this, _, _, cx| this.audio_toggle(cx))),
                        )
                        .child(
                            slider(
                                "editor-audio-seek",
                                L10nKey::EditorAudioSeek,
                                Slider::new(&seek).disabled(length.is_none()),
                            )
                            .flex_1()
                            .min_w_0(),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_sm()
                                .text_color(muted)
                                .font_features(crate::ui::theme::tabular_figures())
                                .child(time),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_3()
                        .text_sm()
                        .text_color(muted)
                        .child(t(L10nKey::EditorAudioVolume))
                        .child(
                            slider(
                                "editor-audio-volume",
                                L10nKey::EditorAudioVolume,
                                Slider::new(&volume),
                            )
                            .w(px(120.)),
                        ),
                )
                .children(problem.map(|key| div().text_sm().text_color(muted).child(t(key))))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    use gpui::{TestAppContext, VisualTestContext};

    use super::super::gpui_tests::{fixture, never_written, open, png, restore, view_of};
    use super::player::{Output, Voice};
    use super::*;
    use crate::ui::app::Tty7App;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::code_editor::BufferId;
    use crate::ui::code_editor::tests::{settle, test_real_dir, wait};
    use crate::ui::editor_session::TabEditor;

    const RATE: u32 = 8000;

    /// Mono 16-bit PCM.
    fn wav(seconds: u32) -> Vec<u8> {
        let data = RATE * seconds * 2;
        let mut out = b"RIFF".to_vec();
        out.extend((36 + data).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(RATE.to_le_bytes());
        out.extend((RATE * 2).to_le_bytes());
        out.extend(2u16.to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(b"data");
        out.extend(data.to_le_bytes());
        out.extend((0..RATE * seconds).flat_map(|i| ((i % 64) as i16 * 100).to_le_bytes()));
        out
    }

    /// What stands in for the sound card.
    #[derive(Default)]
    struct Room {
        voices: Vec<Voice>,
        opened: usize,
        closed: usize,
        refuses: bool,
        unplugged: bool,
    }

    #[derive(Clone, Default)]
    struct Speaker(Arc<Mutex<Room>>);

    struct Fake(Speaker);

    impl Output for Fake {
        fn play(&mut self, voice: Voice) {
            self.0.0.lock().unwrap().voices.push(voice);
        }
        fn lost(&self) -> bool {
            self.0.0.lock().unwrap().unplugged
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.0.lock().unwrap().closed += 1;
        }
    }

    impl Speaker {
        fn install(vcx: &mut VisualTestContext, idle: Duration) -> Self {
            let speaker = Self::default();
            let room = speaker.clone();
            let player = Player::new(
                Box::new(move || {
                    let mut state = room.0.lock().unwrap();
                    if state.refuses {
                        return None;
                    }
                    state.opened += 1;
                    state.unplugged = false;
                    drop(state);
                    Some(Box::new(Fake(room.clone())))
                }),
                idle,
            );
            vcx.update(|_, cx| cx.set_global(player));
            speaker
        }

        fn room<T>(&self, read: impl FnOnce(&mut Room) -> T) -> T {
            read(&mut self.0.lock().unwrap())
        }

        /// Waits for the `n`th voice to reach the device.
        fn voice(&self, n: usize, vcx: &mut VisualTestContext) {
            wait(vcx, |_| self.room(|r| r.voices.len() >= n));
        }

        /// Takes `seconds` of the `n`th voice, as the device would; how many
        /// samples it had.
        fn pull(&self, n: usize, seconds: f32) -> usize {
            self.room(|r| {
                let want = (seconds * RATE as f32) as usize;
                (0..want)
                    .take_while(|_| r.voices[n - 1].next().is_some())
                    .count()
            })
        }
    }

    type Shown = Entity<MediaView>;

    fn start(
        cx: &mut TestAppContext,
        seconds: u32,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        Entity<Tty7App>,
        VisualTestContext,
        Shown,
        Speaker,
    ) {
        let (dir, file) = fixture("tone.wav", &wav(seconds));
        let (app, mut vcx, streams) = harness_with_tabs(cx, 2);
        std::mem::forget(streams);
        crate::ui::i18n::set_locale("en");
        let speaker = Speaker::install(&mut vcx, Duration::from_secs(60));
        open(&app, &mut vcx, &file);
        let view = view_of(&app, &mut vcx);
        (dir, file, app, vcx, view, speaker)
    }

    fn toggle(view: &Shown, vcx: &mut VisualTestContext) {
        view.update(vcx, |v, cx| v.audio_toggle(cx));
        vcx.run_until_parked();
    }

    fn playing(view: &Shown, vcx: &mut VisualTestContext) -> bool {
        view.read_with(vcx, |v, _| v.audio_playing())
    }

    fn at(view: &Shown, vcx: &mut VisualTestContext) -> f32 {
        view.read_with(vcx, |v, _| v.audio_position().as_secs_f32())
    }

    fn tick(vcx: &mut VisualTestContext) {
        vcx.executor().advance_clock(TICK);
        vcx.run_until_parked();
    }

    fn problem(view: &Shown, vcx: &mut VisualTestContext) -> Option<L10nKey> {
        view.read_with(vcx, |v, _| v.audio().unwrap().problem)
    }

    #[test]
    fn audio_is_known_by_its_content() {
        assert_eq!(sniff(&wav(1)), Some("wav"));
        let mut mp3 = vec![0xff, 0xfb, 0x90, 0x00];
        mp3.resize(417, 0);
        let mp3 = mp3.repeat(3);
        assert_eq!(sniff(&mp3), Some("mp3"));
        let mut tagged = b"ID3\x04\0\0\0\0\0\x0a".to_vec();
        tagged.extend([0; 10]);
        tagged.extend(&mp3);
        assert_eq!(sniff(&tagged), Some("mp3"));
        let mut aac = vec![0xff, 0xf1, 0x50, 0x80, 0x01, 0x1f, 0xfc];
        aac.resize(8, 0);
        assert_eq!(sniff(&aac.repeat(2)), Some("aac"));
        assert_eq!(sniff(b"fLaC\0\0\0\x22rest"), Some("flac"));
        assert_eq!(sniff(b"OggS\0\x02 header \x01vorbis"), Some("ogg"));
    }

    /// An MP4 with one track of each of `handlers`.
    fn mp4(handlers: &[&[u8; 4]]) -> Vec<u8> {
        fn boxed(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = (body.len() as u32 + 8).to_be_bytes().to_vec();
            out.extend(name);
            out.extend(body);
            out
        }
        let tracks: Vec<u8> = handlers
            .iter()
            .flat_map(|handler| {
                let mut hdlr = vec![0; 8];
                hdlr.extend(*handler);
                hdlr.extend([0; 13]);
                boxed(b"trak", &boxed(b"mdia", &boxed(b"hdlr", &hdlr)))
            })
            .collect();
        let mut file = boxed(b"ftyp", b"M4A \0\0\0\0");
        file.extend(boxed(b"moov", &tracks));
        file
    }

    #[test]
    fn a_film_and_opus_and_text_are_left_alone() {
        assert_eq!(sniff(&mp4(&[b"soun"])), Some("m4a"));
        assert_eq!(sniff(&mp4(&[b"soun", b"vide"])), None);
        assert_eq!(sniff(&mp4(&[b"vide"])), None);
        assert_eq!(sniff(b"OggS\0\x02 header OpusHead"), None);
        for text in [
            &b"just some notes saved as x.mp3\n"[..],
            b"ID3 is a tagging format\n",
            b"fLaC is a codec\n",
            b"RIFF and WAVE are chunk names\n",
            b"\xff\xfeh\0i\0\n\0",
        ] {
            assert_eq!(sniff(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_table_claiming_more_than_it_holds_is_refused() {
        let count = |n: u32| n.to_be_bytes();
        for (name, at, entry) in [
            (b"stsz", 8, 4),
            (b"stco", 4, 4),
            (b"stts", 4, 8),
            (b"co64", 4, 8),
            (b"stsc", 4, 12),
        ] {
            let mut table = vec![0; at];
            table.extend(count(2));
            table.resize(at + 4 + 2 * entry, 0);
            assert!(table_fits(name, &table));
            table[at..at + 4].copy_from_slice(&count(u32::MAX));
            assert!(!table_fits(name, &table));
            assert!(!table_fits(name, &table[..at]));
        }
        let mut same_size = count(0).to_vec();
        same_size.extend(count(512));
        same_size.extend(count(u32::MAX));
        assert!(table_fits(b"stsz", &same_size));
        assert!(!table_fits(b"stsz", &same_size[..6]), "cut short");
    }

    #[test]
    fn a_damaged_file_is_not_opened_and_only_a_name_earns_the_larger_limit() {
        let mut cut = wav(1);
        cut.truncate(20);
        assert!(matches!(read(cut, true), Sniffed::Unreadable));
        assert!(matches!(read(mp4(&[b"soun"]), true), Sniffed::Unreadable));
        assert_eq!(read_limit(Path::new("a.M4A")), Some(MAX_AUDIO_BYTES));
        assert_eq!(read_limit(Path::new("a.mp4")), None);
    }

    #[test]
    fn times_past_an_hour_show_the_hours() {
        for (seconds, shown) in [
            (0, "0:00"),
            (65, "1:05"),
            (3599, "59:59"),
            (3723, "1:02:03"),
        ] {
            assert_eq!(clock(Duration::from_secs(seconds)), shown);
        }
    }

    /// Through the mixer the device is fed by, at another rate and channel
    /// count, so the span lengths it goes by are right.
    #[test]
    fn a_voice_plays_to_its_end_through_the_mixer() {
        let mut player = Player::new(
            Box::new(|| {
                let (mixer, mut out) = rodio::mixer::mixer(
                    rodio::ChannelCount::new(2).unwrap(),
                    rodio::SampleRate::new(48_000).unwrap(),
                );
                struct Mixed(rodio::mixer::Mixer);
                impl Output for Mixed {
                    fn play(&mut self, voice: Voice) {
                        self.0.add(voice);
                    }
                    fn lost(&self) -> bool {
                        false
                    }
                }
                std::thread::spawn(move || {
                    // Silence until the voice is added, then all of it.
                    let deadline = std::time::Instant::now() + Duration::from_secs(20);
                    while std::time::Instant::now() < deadline {
                        if out.next().is_some() {
                            while out.next().is_some() {}
                            break;
                        }
                    }
                });
                Some(Box::new(Mixed(mixer)))
            }),
            Duration::from_secs(60),
        );
        let session = player.play(Bytes(Arc::new(wav(2))), "wav", Duration::ZERO);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while session.status() == Status::Playing && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.status(), Status::Ended);
        assert!((session.position().as_secs_f32() - 2.).abs() < 0.01);
    }

    #[gpui::test]
    fn a_damaged_file_restored_says_so(cx: &mut TestAppContext) {
        let mut cut = wav(1);
        cut.truncate(20);
        let (_dir, file) = fixture("cut.wav", &cut);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let tab = app.read_with(&vcx, |app, _| app.tabs[0].tree_id.get());
        let state = TabEditor {
            files: vec![file],
            active: 0,
            visible: true,
            split: None,
            web: Vec::new(),
        };
        vcx.update(|_, cx| crate::ui::editor_session::put(cx, tab, state));
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor.restored.remove(&tab);
            app.editor_restore_active(window, cx);
        });
        wait(&mut vcx, |vcx| {
            settle(vcx);
            app.read_with(vcx, |app, cx| {
                app.active_media()
                    .is_some_and(|v| matches!(v.read(cx).state, State::Failed))
            })
        });
    }

    #[gpui::test]
    fn no_save_command_ever_writes_audio(cx: &mut TestAppContext) {
        never_written(cx, "tone.wav", wav(1));
    }

    #[gpui::test]
    fn text_named_as_audio_stays_text(cx: &mut TestAppContext) {
        let (_dir, file) = fixture("x.mp3", b"not a song\n");
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let id = open(&app, &mut vcx, &file);
        app.read_with(&vcx, |app, cx| {
            let f = app.buffer(id).unwrap();
            assert!(f.media.is_none());
            assert_eq!(f.input.read(cx).text().to_string(), "not a song\n");
        });
    }

    #[gpui::test]
    fn nothing_plays_on_open_restore_reload_or_switching(cx: &mut TestAppContext) {
        let (dir, file, app, mut vcx, view, speaker) = start(cx, 2);
        let other = test_real_dir(dir.path()).join("other.wav");
        std::fs::write(&other, wav(1)).unwrap();
        let state = TabEditor {
            files: vec![file.clone(), other],
            active: 1,
            visible: true,
            split: None,
            web: Vec::new(),
        };
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        drop(view);
        let (_, views) = restore(&app, &mut vcx, state);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_activate(0, window, cx)
        });
        wait(&mut vcx, |vcx| {
            settle(vcx);
            views[0].read_with(vcx, |v, _| v.track().is_some())
        });
        let id = app.read_with(&vcx, |app, _| app.active_buffer().unwrap().id());
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_reload_from_disk(id, window, cx)
        });
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_activate(1, window, cx)
        });
        std::thread::sleep(Duration::from_millis(100));
        settle(&mut vcx);
        assert!(views.iter().all(|v| !playing(v, &mut vcx)));
        assert_eq!(speaker.room(|r| (r.opened, r.voices.len())), (0, 0));
    }

    #[gpui::test]
    fn playing_carries_on_across_tabs_and_stops_when_closed(cx: &mut TestAppContext) {
        let (_dir, _file, app, mut vcx, view, speaker) = start(cx, 10);
        settle(&mut vcx);
        vcx.simulate_keystrokes("space");
        speaker.voice(1, &mut vcx);
        assert_eq!(speaker.pull(1, 1.), RATE as usize);
        assert!(playing(&view, &mut vcx));
        assert!((at(&view, &mut vcx) - 1.).abs() < 0.01);

        // A picture in front, then another terminal tab.
        let (_other_dir, picture) = fixture("shot.png", &png(8));
        open(&app, &mut vcx, &picture);
        app.update_in(&mut vcx, |app, window, cx| app.activate(1, window, cx));
        settle(&mut vcx);
        assert_eq!(speaker.pull(1, 1.), RATE as usize);
        assert!(playing(&view, &mut vcx));

        // Out of sight it is not repainted; in sight it is.
        let repaints = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = repaints.clone();
        let _watch = vcx.update(|_, cx| cx.observe(&view, move |_, _| count.set(count.get() + 1)));
        tick(&mut vcx);
        tick(&mut vcx);
        assert_eq!(repaints.get(), 0);
        app.update_in(&mut vcx, |app, window, cx| {
            app.activate(0, window, cx);
            app.editor_activate(0, window, cx);
        });
        settle(&mut vcx);
        repaints.set(0);
        tick(&mut vcx);
        assert!(repaints.get() > 0);
        toggle(&view, &mut vcx);
        repaints.set(0);
        tick(&mut vcx);
        tick(&mut vcx);
        assert_eq!(repaints.get(), 0, "paused");
        assert_eq!(speaker.pull(1, 1.), 0);

        toggle(&view, &mut vcx);
        speaker.voice(2, &mut vcx);
        assert!(speaker.pull(2, 0.5) > 0);
        assert!(
            (at(&view, &mut vcx) - 2.5).abs() < 0.01,
            "from where it was"
        );
        drop(view);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        settle(&mut vcx);
        assert_eq!(speaker.pull(2, 1.), 0, "closing stops it");
    }

    #[gpui::test]
    fn only_one_file_plays_at_a_time(cx: &mut TestAppContext) {
        let (_dir, _file, app, mut vcx, first, speaker) = start(cx, 10);
        toggle(&first, &mut vcx);
        speaker.voice(1, &mut vcx);
        speaker.pull(1, 2.);
        let (_other_dir, other) = fixture("other.wav", &wav(5));
        open(&app, &mut vcx, &other);
        let second = view_of(&app, &mut vcx);
        toggle(&second, &mut vcx);
        speaker.voice(2, &mut vcx);
        assert_eq!(speaker.pull(1, 1.), 0);
        assert!(!playing(&first, &mut vcx) && playing(&second, &mut vcx));
        tick(&mut vcx);
        assert!(
            (at(&first, &mut vcx) - 2.).abs() < 0.01,
            "paused where it was"
        );
    }

    #[gpui::test]
    fn seeking_moves_and_the_end_starts_over(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view, speaker) = start(cx, 20);
        settle(&mut vcx);
        vcx.simulate_keystrokes("right right left right");
        assert_eq!(at(&view, &mut vcx), 10.);
        assert!(!playing(&view, &mut vcx), "seeking does not start it");
        toggle(&view, &mut vcx);
        speaker.voice(1, &mut vcx);
        assert_eq!(speaker.pull(1, 30.), 10 * RATE as usize, "what was left");
        tick(&mut vcx);
        assert!(!playing(&view, &mut vcx));
        assert_eq!(at(&view, &mut vcx), 20.);

        toggle(&view, &mut vcx);
        speaker.voice(2, &mut vcx);
        speaker.pull(2, 3.);
        assert!((at(&view, &mut vcx) - 3.).abs() < 0.01, "from the start");

        // A seek while playing carries on from there, and what was playing
        // before cannot move it.
        vcx.simulate_keystrokes("right");
        speaker.voice(3, &mut vcx);
        assert_eq!(speaker.pull(2, 1.), 0);
        speaker.pull(3, 1.);
        assert!((at(&view, &mut vcx) - 9.).abs() < 0.01);
        vcx.simulate_keystrokes("home");
        speaker.voice(4, &mut vcx);
        assert_eq!(at(&view, &mut vcx), 0.);
        assert!(playing(&view, &mut vcx));
        view.update(&mut vcx, |v, cx| v.audio_seek(Duration::from_secs(99), cx));
        assert!(!playing(&view, &mut vcx));
        assert_eq!(at(&view, &mut vcx), 20.);
    }

    /// It clicks when space comes up; the pane must not have answered already.
    #[gpui::test]
    fn space_on_the_play_button_is_left_to_the_button(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view, _speaker) = start(cx, 10);
        settle(&mut vcx);
        let space = KeyDownEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
            is_held: false,
            prefer_character_input: false,
        };
        let press = |vcx: &mut VisualTestContext| {
            view.update_in(vcx, |v, window, cx| v.audio_key(&space, window, cx));
            playing(&view, vcx)
        };
        let button = vcx.update(|window, cx| {
            let button = cx.focus_handle();
            button.focus(window, cx);
            button
        });
        assert!(!press(&mut vcx));
        drop(button);
        view.update_in(&mut vcx, |v, window, cx| v.focus.focus(window, cx));
        assert!(press(&mut vcx));
    }

    #[gpui::test]
    fn a_shorter_file_does_not_inherit_the_old_place(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view, speaker) = start(cx, 10);
        toggle(&view, &mut vcx);
        speaker.voice(1, &mut vcx);
        speaker.pull(1, 6.);
        // Another file starts, and the reload lands before the next tick.
        vcx.update(|_, cx| {
            audio_player(cx).play(Bytes(Arc::new(wav(1))), "wav", Duration::ZERO);
        });
        let Sniffed::Media(opened) = read(wav(2), true) else {
            panic!("audio");
        };
        view.update_in(&mut vcx, |v, window, cx| v.take(opened, window, cx));
        tick(&mut vcx);
        assert_eq!(at(&view, &mut vcx), 0.);
    }

    #[gpui::test]
    fn closing_during_a_reload_still_stops_it(cx: &mut TestAppContext) {
        let (_dir, _file, app, mut vcx, view, _speaker) = start(cx, 10);
        let id: BufferId = app.read_with(&vcx, |app, _| app.active_buffer().unwrap().id());
        // The read's answer is left waiting while it is played and closed.
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_reload_from_disk(id, window, cx)
        });
        view.update(&mut vcx, |v, cx| v.audio_toggle(cx));
        let session = view.read_with(&vcx, |v, _| {
            v.audio().unwrap().playing.as_ref().unwrap().session.clone()
        });
        drop(view);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        settle(&mut vcx);
        assert_eq!(session.status(), Status::Stopped);
    }

    #[gpui::test]
    fn the_seek_bar_seeks_on_a_click(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view, speaker) = start(cx, 100);
        settle(&mut vcx);
        let seek = view.read_with(&vcx, |v, _| {
            v.audio().unwrap().bars.as_ref().unwrap().seek.clone()
        });
        seek.update(&mut vcx, |_, cx| {
            cx.emit(SliderEvent::Change((SEEK_STEPS / 2.).into()))
        });
        vcx.run_until_parked();
        assert_eq!(at(&view, &mut vcx), 0., "still being dragged");
        seek.update(&mut vcx, |_, cx| {
            cx.emit(SliderEvent::Release((SEEK_STEPS / 4.).into()))
        });
        vcx.run_until_parked();
        assert_eq!(at(&view, &mut vcx), 25.);
        assert_eq!(speaker.room(|r| r.opened), 0);
    }

    #[gpui::test]
    fn a_missing_or_unplugged_device_pauses_and_says_so(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view, speaker) = start(cx, 10);
        speaker.room(|r| r.refuses = true);
        toggle(&view, &mut vcx);
        wait(&mut vcx, |vcx| {
            tick(vcx);
            problem(&view, vcx) == Some(L10nKey::EditorAudioNoDevice)
        });
        assert!(!playing(&view, &mut vcx));

        speaker.room(|r| r.refuses = false);
        toggle(&view, &mut vcx);
        speaker.voice(1, &mut vcx);
        assert_eq!(problem(&view, &mut vcx), None);
        speaker.pull(1, 4.);
        speaker.room(|r| r.unplugged = true);
        wait(&mut vcx, |vcx| {
            tick(vcx);
            problem(&view, vcx) == Some(L10nKey::EditorAudioNoDevice)
        });
        assert!(!playing(&view, &mut vcx));
        assert!((at(&view, &mut vcx) - 4.).abs() < 0.01);

        // The next play opens a device afresh.
        toggle(&view, &mut vcx);
        speaker.voice(2, &mut vcx);
        assert_eq!(speaker.room(|r| r.opened), 2);
    }

    #[gpui::test]
    fn a_decoder_panic_stops_playing(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view, speaker) = start(cx, 10);
        toggle(&view, &mut vcx);
        speaker.voice(1, &mut vcx);
        view.read_with(&vcx, |v, _| {
            let session = &v.audio().unwrap().playing.as_ref().unwrap().session;
            session.sabotage.store(true, Ordering::SeqCst);
        });
        assert!(speaker.pull(1, 10.) < 10 * RATE as usize);
        tick(&mut vcx);
        assert!(!playing(&view, &mut vcx));
        assert_eq!(problem(&view, &mut vcx), Some(L10nKey::EditorAudioFailed));
    }

    #[gpui::test]
    fn the_device_is_let_go_soon_after_the_sound_stops(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view, _) = start(cx, 10);
        let speaker = Speaker::install(&mut vcx, Duration::from_millis(50));
        toggle(&view, &mut vcx);
        speaker.voice(1, &mut vcx);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(speaker.room(|r| r.closed), 0, "held while playing");
        toggle(&view, &mut vcx);
        wait(&mut vcx, |_| speaker.room(|r| r.closed == 1));
    }

    #[gpui::test]
    fn what_is_playing_is_kept_and_a_paused_one_keeps_its_place(cx: &mut TestAppContext) {
        let (_dir, _file, app, mut vcx, view, speaker) = start(cx, 10);
        vcx.update(|_, cx| cx.default_global::<PictureCache>().budget = 0);
        toggle(&view, &mut vcx);
        speaker.voice(1, &mut vcx);
        speaker.pull(1, 3.);
        let (_other_dir, picture) = fixture("shot.png", &png(8));
        let held = |vcx: &mut VisualTestContext| view.read_with(vcx, |v, _| v.held_bytes());
        open(&app, &mut vcx, &picture);
        assert_eq!(held(&mut vcx), Some(wav(10).len() as u64));

        toggle(&view, &mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_activate(0, window, cx)
        });
        settle(&mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_activate(1, window, cx)
        });
        settle(&mut vcx);
        assert_eq!(held(&mut vcx), None, "paused and hidden");
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_activate(0, window, cx)
        });
        wait(&mut vcx, |vcx| {
            settle(vcx);
            held(vcx).is_some()
        });
        assert!((at(&view, &mut vcx) - 3.).abs() < 0.01);
        assert!(!playing(&view, &mut vcx));
    }

    #[gpui::test]
    fn one_that_ends_out_of_sight_is_let_go_of(cx: &mut TestAppContext) {
        let (_dir, _file, app, mut vcx, view, speaker) = start(cx, 2);
        vcx.update(|_, cx| cx.default_global::<PictureCache>().budget = 0);
        toggle(&view, &mut vcx);
        speaker.voice(1, &mut vcx);
        let (_other_dir, picture) = fixture("shot.png", &png(8));
        open(&app, &mut vcx, &picture);
        settle(&mut vcx);
        speaker.pull(1, 5.);
        tick(&mut vcx);
        assert_eq!(view.read_with(&vcx, |v, _| v.held_bytes()), None);
        assert_eq!(at(&view, &mut vcx), 2.);
    }

    #[gpui::test]
    fn a_reload_waits_for_the_playing_to_stop(cx: &mut TestAppContext) {
        let (_dir, file, app, mut vcx, view, speaker) = start(cx, 10);
        let id: BufferId = app.read_with(&vcx, |app, _| app.active_buffer().unwrap().id());
        let reload = |vcx: &mut VisualTestContext| {
            app.update_in(vcx, |app, window, cx| {
                app.editor_reload_from_disk(id, window, cx)
            });
            vcx.run_until_parked();
        };
        let length = |vcx: &mut VisualTestContext| {
            view.read_with(vcx, |v, _| v.track().and_then(|t| t.duration))
        };
        toggle(&view, &mut vcx);
        speaker.voice(1, &mut vcx);
        speaker.pull(1, 6.);
        std::fs::write(&file, wav(8)).unwrap();
        reload(&mut vcx);
        std::thread::sleep(Duration::from_millis(100));
        vcx.run_until_parked();
        assert_eq!(length(&mut vcx), Some(Duration::from_secs(10)));
        assert!(playing(&view, &mut vcx));

        toggle(&view, &mut vcx);
        wait(&mut vcx, |vcx| length(vcx) == Some(Duration::from_secs(8)));
        assert!((at(&view, &mut vcx) - 6.).abs() < 0.01, "still inside it");
        std::fs::write(&file, wav(2)).unwrap();
        reload(&mut vcx);
        wait(&mut vcx, |vcx| length(vcx) == Some(Duration::from_secs(2)));
        assert_eq!(at(&view, &mut vcx), 0., "no longer inside it");
        assert!(!playing(&view, &mut vcx));
        assert_eq!(speaker.room(|r| r.voices.len()), 1);
    }
}
