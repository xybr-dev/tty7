//! Files the editor shows rather than edits: pictures, PDFs (see [`pdf`]) and
//! audio (see `audio`).
//!
//! A media file is an ordinary buffer in the strip — it dedupes, splits,
//! restores and watches like one — with [`OpenFile::media`] set and an empty
//! input nobody sees. There is no text behind it, so nothing may ever write it
//! back: see [`SaveBytes`].
//!
//! Pixels are held only for what is on screen and a few recently shown files
//! (see [`PictureCache`]); the rest are decoded again when next drawn.

/// Playing needs ALSA on Linux, which tty7's builds and packages do not have,
/// so there a stand-in leaves audio to the desktop.
#[cfg_attr(not(any(windows, target_os = "macos")), path = "media/no_audio.rs")]
mod audio;
mod pdf;

use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, EntityId, FocusHandle, Global, MouseButton, Pixels, Point,
    RenderImage, ScrollDelta, ScrollWheelEvent, SharedString, Size, WeakEntity, Window, canvas,
    div, fill, img, point, px, size,
};
use gpui_component::ActiveTheme as _;
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use image::metadata::Orientation;
use image::{AnimationDecoder as _, DynamicImage, ImageDecoder, ImageFormat};

pub(super) use pdf::MAX_PDF_BYTES;

use super::{BufferId, OpenFile};
use crate::ui::app::Tty7App;
use crate::ui::editor_text::{self, TextFormat};
use crate::ui::i18n::{L10nKey, t};

/// The largest picture file read. Its own limit: a photograph is routinely
/// bigger than any source file worth editing.
pub(super) const MAX_MEDIA_BYTES: u64 = 32 * 1024 * 1024;

/// The most pixels decoded, checked from the header before any are: 50 MP is
/// past a phone camera's largest photo and about 200 MB of RGBA.
const MAX_PIXELS: u64 = 50_000_000;

/// The longest side a texture may have; anything longer is scaled down. The
/// smallest limit among the GPU backends' usual devices.
const MAX_TEXTURE_SIDE: u32 = 8192;

/// How much all of an animation's frames may come to, and how many there may
/// be. Past either only the first frame is shown.
const MAX_ANIMATION_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ANIMATION_FRAMES: usize = 2000;

/// How much decoded picture, PDF and audio the app keeps, what is on screen or
/// playing included.
const CACHE_BYTES: u64 = 256 * 1024 * 1024;

const ZOOM_STEP: f32 = 1.25;
const MAX_ZOOM: f32 = 32.;
const MIN_ZOOM: f32 = 0.1;

/// A decoded file, ready to show.
pub(super) enum Media {
    Image(Picture),
    Pdf(pdf::Document),
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    Audio(audio::Track),
}

impl Media {
    /// Textures live in each window's atlas until told otherwise.
    fn drop_textures(&mut self, window: Option<&mut Window>, cx: &mut App) {
        match self {
            Self::Image(picture) => cx.drop_image(picture.frames.clone(), window),
            Self::Pdf(document) => document.drop_textures(window, cx),
            Self::Audio(_) => {}
        }
    }
}

pub(super) struct Picture {
    /// BGRA, as gpui wants it; more than one frame for an animation.
    frames: Arc<RenderImage>,
    /// Whether anything shows through, and so wants a backdrop.
    transparent: bool,
}

impl Picture {
    fn decoded_bytes(&self) -> u64 {
        (0..self.frames.frame_count())
            .filter_map(|i| self.frames.as_bytes(i))
            .map(|bytes| bytes.len() as u64)
            .sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Image,
    Pdf,
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    Audio,
}

/// What a file's header says about it, known without decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Info {
    /// The file's own size, upright — not the texture's, which may be smaller.
    width: u32,
    height: u32,
    file_len: u64,
    /// Only a picture has one size: `width` and `height` are zero for the rest.
    kind: Kind,
}

/// A media file as read: what it is, and its content if that was asked for.
pub(super) struct Opened {
    info: Info,
    media: Option<Media>,
}

fn is_supported(format: ImageFormat) -> bool {
    matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
            | ImageFormat::Ico
            | ImageFormat::Tiff
    )
}

/// Whether a name promises a picture, which is what earns a file the larger
/// read limit. What it *is* is decided by its content, in [`read`].
pub(super) fn has_image_extension(path: &Path) -> bool {
    ImageFormat::from_path(path).is_ok_and(is_supported)
}

/// What a read of a media file may come to. Only the name is known before it,
/// and a PDF's or an audio file's earns more than a picture's.
pub(super) fn read_limit(path: &Path) -> Option<u64> {
    if pdf::has_pdf_extension(path) {
        Some(MAX_PDF_BYTES)
    } else {
        audio::read_limit(path).or_else(|| has_image_extension(path).then_some(MAX_MEDIA_BYTES))
    }
}

/// What a read found in a file's bytes.
pub(super) enum Sniffed {
    Media(Opened),
    /// A PDF or audio by its header, but damaged, or a PDF locked with a
    /// password.
    Unreadable,
    /// None of those: the bytes, to try as text.
    Other(Vec<u8>),
}

/// Looks for a picture, audio or a PDF. Runs on the host's thread.
pub(super) fn read_file(path: &Path, bytes: Vec<u8>, decode: bool) -> Sniffed {
    match read(&bytes, decode) {
        Some(opened) => Sniffed::Media(opened),
        None => match audio::read(bytes, decode) {
            Sniffed::Other(bytes) => pdf::read(path, bytes, decode),
            found => found,
        },
    }
}

/// The picture in `bytes`, or `None` for anything else: not an image, a
/// damaged one, or one too large to hold. Without `decode` only the header is
/// looked at. Runs on the host's thread.
///
/// A decoder that panics on a file is one more that cannot be shown. Let past
/// here, it would take the read's answer with it, and the picture would say it
/// is loading for good.
pub(super) fn read(bytes: &[u8], decode: bool) -> Option<Opened> {
    std::panic::catch_unwind(|| read_unguarded(bytes, decode)).unwrap_or_else(|_| {
        log::warn!("editor: an image decoder panicked");
        None
    })
}

fn read_unguarded(bytes: &[u8], decode: bool) -> Option<Opened> {
    if decode {
        let (info, picture) =
            decode_picture(bytes, MAX_PIXELS, MAX_TEXTURE_SIDE, MAX_ANIMATION_BYTES)?;
        return Some(Opened {
            info,
            media: Some(Media::Image(picture)),
        });
    }
    let (.., info) = header(bytes, MAX_PIXELS)?;
    Some(Opened { info, media: None })
}

/// The decoder for `bytes`, with what its header says.
fn header(
    bytes: &[u8],
    max_pixels: u64,
) -> Option<(ImageFormat, impl ImageDecoder + '_, Orientation, Info)> {
    let format = image::guess_format(bytes)
        .ok()
        .filter(|f| is_supported(*f))?;
    let mut decoder = image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_decoder()
        .ok()?;
    let (w, h) = decoder.dimensions();
    let pixels = u64::from(w) * u64::from(h);
    if pixels == 0 || pixels > max_pixels {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let quarter_turned = matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    );
    let (width, height) = if quarter_turned { (h, w) } else { (w, h) };
    let info = Info {
        width,
        height,
        file_len: bytes.len() as u64,
        kind: Kind::Image,
    };
    Some((format, decoder, orientation, info))
}

fn decode_picture(
    bytes: &[u8],
    max_pixels: u64,
    max_side: u32,
    max_animation: u64,
) -> Option<(Info, Picture)> {
    // One at a time: each can be a couple of hundred megabytes while it is at
    // it, and a restore or a split would otherwise start several together.
    static DECODING: Mutex<()> = Mutex::new(());
    let _one = DECODING.lock().unwrap_or_else(PoisonError::into_inner);

    let (format, mut decoder, orientation, info) = header(bytes, max_pixels)?;
    let frame_bytes = u64::from(info.width) * u64::from(info.height) * 4;
    if format == ImageFormat::Gif {
        // A GIF frame may claim to be larger than the picture it is part of,
        // and is allocated at the size it claims.
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(frame_bytes);
        decoder.set_limits(limits).ok()?;
    }
    let animation = (info.width <= max_side && info.height <= max_side)
        .then(|| decode_animation(bytes, format, frame_bytes, max_animation))
        .flatten();
    let frames = match animation {
        Some(frames) => frames,
        None => {
            let still = DynamicImage::from_decoder(decoder).ok()?;
            vec![image::Frame::new(still.into_rgba8())]
        }
    };

    let mut transparent = false;
    let frames: Vec<image::Frame> = frames
        .into_iter()
        .map(|frame| {
            let delay = frame.delay();
            let mut picture = DynamicImage::ImageRgba8(frame.into_buffer());
            picture.apply_orientation(orientation);
            if picture.width() > max_side || picture.height() > max_side {
                picture = picture.thumbnail(max_side, max_side);
            }
            let mut rgba = picture.into_rgba8();
            for pixel in rgba.pixels_mut() {
                transparent |= pixel.0[3] < u8::MAX;
                // gpui wants BGRA.
                pixel.0.swap(0, 2);
            }
            image::Frame::from_parts(rgba, 0, 0, delay)
        })
        .collect();
    let picture = Picture {
        frames: Arc::new(RenderImage::new(frames)),
        transparent,
    };
    Some((info, picture))
}

/// Every frame of an animated GIF or WebP, or `None` to show the file as a
/// still: not animated, or too many frames to keep.
fn decode_animation(
    bytes: &[u8],
    format: ImageFormat,
    frame_bytes: u64,
    max_bytes: u64,
) -> Option<Vec<image::Frame>> {
    let mut frames = match format {
        ImageFormat::Gif => {
            let mut decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).ok()?;
            let (width, height) = decoder.dimensions();
            // This decoder starts with no limits at all. A frame takes up to
            // three canvases: the one kept between frames, its own, and the
            // two composed.
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(width);
            limits.max_image_height = Some(height);
            limits.max_alloc = Some(frame_bytes * 3);
            decoder.set_limits(limits).ok()?;
            decoder.into_frames()
        }
        ImageFormat::WebP => {
            let mut decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            decoder.set_limits(image::Limits::default()).ok()?;
            decoder.into_frames()
        }
        _ => return None,
    };
    let mut kept = Vec::new();
    loop {
        // Asked before the next frame is decoded, not after.
        if (kept.len() as u64 + 1) * frame_bytes > max_bytes {
            return None;
        }
        // A file cut short keeps the frames it has.
        let Some(Ok(frame)) = frames.next() else {
            break;
        };
        if kept.len() == MAX_ANIMATION_FRAMES {
            return None;
        }
        kept.push(frame);
    }
    (kept.len() > 1).then_some(kept)
}

/// The bytes a buffer may be written to disk as. [`SaveBytes::of`] is the only
/// way to make one and never does for a media buffer, and the editor's write
/// takes nothing else — so whatever asks for a save, a picture's file is not
/// overwritten with the empty text standing in for it.
pub(super) struct SaveBytes(Vec<u8>);

impl SaveBytes {
    /// `None` for media; otherwise the text encoded the file's way.
    pub(super) fn of(
        file: &OpenFile,
        text: &str,
        format: &TextFormat,
    ) -> Option<Result<Self, editor_text::EncodeError>> {
        if !file.has_text() {
            return None;
        }
        Some(editor_text::encode(text, format).map(Self))
    }

    pub(super) fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

/// Where a picture of `natural` size sits in a `viewport`, and how large.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Placement {
    /// Screen pixels per file pixel.
    scale: f32,
    origin: Point<Pixels>,
    size: Size<Pixels>,
    /// The pan actually applied, held to the picture's edges.
    pan: Point<Pixels>,
}

/// The scale that shows the whole picture, never enlarging it.
fn fit_scale(natural: (u32, u32), viewport: Size<Pixels>) -> f32 {
    let (w, h) = (f32::from(viewport.width), f32::from(viewport.height));
    if w <= 0. || h <= 0. {
        return 1.;
    }
    (w / natural.0 as f32).min(h / natural.1 as f32).min(1.)
}

fn place(
    natural: (u32, u32),
    viewport: Size<Pixels>,
    zoom: Option<f32>,
    pan: Point<Pixels>,
) -> Placement {
    let scale = zoom.unwrap_or_else(|| fit_scale(natural, viewport));
    let shown = size(px(natural.0 as f32 * scale), px(natural.1 as f32 * scale));
    let held = |pan: Pixels, shown: Pixels, room: Pixels| {
        let reach = ((shown - room) / 2.).max(px(0.));
        pan.max(-reach).min(reach)
    };
    let pan = point(
        held(pan.x, shown.width, viewport.width),
        held(pan.y, shown.height, viewport.height),
    );
    Placement {
        scale,
        origin: point(
            (viewport.width - shown.width) / 2. + pan.x,
            (viewport.height - shown.height) / 2. + pan.y,
        ),
        size: shown,
        pan,
    }
}

/// Which media buffers hold pixels, across every window.
struct PictureCache {
    /// Most recently shown first.
    recent: Vec<WeakEntity<MediaView>>,
    /// What each window has on screen.
    on_screen: Vec<(WeakEntity<Tty7App>, Vec<EntityId>)>,
    budget: u64,
}

impl Default for PictureCache {
    fn default() -> Self {
        Self {
            recent: Vec::new(),
            on_screen: Vec::new(),
            budget: CACHE_BYTES,
        }
    }
}

impl Global for PictureCache {}

/// Which pictures to let go of. `loaded` is most recently shown first, as
/// decoded size and whether it is on screen or playing. That much stays
/// whatever it comes to; the others are kept, newest first, while they fit beside it.
fn over_budget(loaded: &[(u64, bool)], budget: u64) -> Vec<usize> {
    let mut held: u64 = loaded.iter().filter(|(_, on)| *on).map(|(b, _)| b).sum();
    let mut full = false;
    let mut drop = Vec::new();
    for (ix, &(bytes, on_screen)) in loaded.iter().enumerate() {
        if on_screen {
            continue;
        }
        full |= held + bytes > budget;
        if full {
            drop.push(ix);
        } else {
            held += bytes;
        }
    }
    drop
}

fn enforce_budget(mut window: Option<&mut Window>, cx: &mut App) {
    let cache = cx.default_global::<PictureCache>();
    cache.recent.retain(|v| v.upgrade().is_some());
    cache.on_screen.retain(|(app, _)| app.upgrade().is_some());
    let budget = cache.budget;
    let views: Vec<Entity<MediaView>> = cache.recent.iter().filter_map(|v| v.upgrade()).collect();
    let on_screen: Vec<EntityId> = cache
        .on_screen
        .iter()
        .flat_map(|(_, ids)| ids.iter().copied())
        .collect();
    let loaded: Vec<(Entity<MediaView>, u64, bool)> = views
        .into_iter()
        .filter_map(|view| {
            let bytes = view.read(cx).held_bytes()?;
            // What is playing counts as on screen: it must not be let go of.
            let shown = on_screen.contains(&view.entity_id()) || view.read(cx).audio_playing();
            Some((view, bytes, shown))
        })
        .collect();
    let mut sizes: Vec<(u64, bool)> = loaded.iter().map(|(_, b, on)| (*b, *on)).collect();
    // Pages scrolled far from go before any file does.
    let mut excess = sizes
        .iter()
        .map(|(b, _)| b)
        .sum::<u64>()
        .saturating_sub(budget);
    for (ix, (view, ..)) in loaded.iter().enumerate().rev() {
        if excess == 0 {
            break;
        }
        let freed = view.update(cx, |view, cx| {
            view.pdf_trim(excess, window.as_deref_mut(), cx)
        });
        sizes[ix].0 -= freed;
        excess = excess.saturating_sub(freed);
    }
    for ix in over_budget(&sizes, budget) {
        loaded[ix]
            .0
            .update(cx, |view, cx| view.unload(window.as_deref_mut(), cx));
    }
}

/// Where a media buffer's content has got to.
enum State {
    /// Known from its header only; decoded when next drawn.
    Unloaded,
    Loading,
    Loaded(Media),
    Failed,
}

/// One of the zoom buttons, as the status bar and the menu both offer them.
pub(super) type ZoomCommand = fn(&mut MediaView, &mut Context<MediaView>);

/// What differs between the kinds in where the reader has got to.
enum Mode {
    /// How far the picture's centre is from the pane's.
    Image { pan: Point<Pixels> },
    /// A PDF's pages and the place in them.
    Pdf(pdf::View),
    /// The place in an audio file, and whether it is playing.
    Audio(audio::View),
}

impl Mode {
    fn of(info: Info) -> Self {
        match info.kind {
            Kind::Pdf => Self::Pdf(Default::default()),
            Kind::Audio => Self::Audio(Default::default()),
            Kind::Image => Self::Image {
                pan: Point::default(),
            },
        }
    }
}

/// One media buffer on screen, with where the reader has got to in it. Held by
/// the buffer, so zoom and pan survive switching away.
pub(super) struct MediaView {
    info: Info,
    state: State,
    /// `None` follows the pane: fit.
    zoom: Option<f32>,
    mode: Mode,
    /// Where the pane was last laid out, in window coordinates.
    bounds: Bounds<Pixels>,
    drag: Option<Point<Pixels>>,
    pub(super) focus: FocusHandle,
}

impl MediaView {
    fn new(opened: Opened, cx: &mut Context<Self>) -> Self {
        // Textures go when the last handle to the buffer does, however that
        // came about.
        cx.on_release(|this: &mut Self, cx| {
            if let State::Loaded(media) = &mut this.state {
                media.drop_textures(None, cx);
            }
        })
        .detach();
        let mut this = Self {
            info: opened.info,
            state: State::Unloaded,
            zoom: None,
            mode: Mode::of(opened.info),
            bounds: Bounds::default(),
            drag: None,
            focus: cx.focus_handle(),
        };
        if let Some(media) = opened.media {
            this.install(media, cx);
        }
        this
    }

    fn install(&mut self, mut media: Media, cx: &mut Context<Self>) {
        if let Media::Pdf(document) = &mut media {
            self.pdf_adopt(document, cx);
        }
        if let Media::Audio(track) = &media {
            self.audio_install(track);
        }
        self.state = State::Loaded(media);
    }

    /// What the loaded content weighs against the budget.
    fn held_bytes(&self) -> Option<u64> {
        match &self.state {
            State::Loaded(Media::Image(picture)) => Some(picture.decoded_bytes()),
            State::Loaded(Media::Pdf(document)) => Some(document.held_bytes()),
            State::Loaded(Media::Audio(track)) => Some(track.held_bytes()),
            _ => None,
        }
    }

    /// Takes what a read found, keeping the zoom and pan. A read of the
    /// header alone leaves the content as it was.
    fn take(&mut self, opened: Opened, window: &mut Window, cx: &mut Context<Self>) {
        // One that started playing while the read was on its way.
        if self.audio_defer_reload() {
            return;
        }
        let kind = std::mem::replace(&mut self.info, opened.info).kind;
        if opened.info.kind != kind {
            self.mode = Mode::of(opened.info);
            self.zoom = None;
        }
        if let Some(mut media) = opened.media {
            if let (State::Loaded(Media::Pdf(old)), Media::Pdf(new)) = (&mut self.state, &mut media)
            {
                new.inherit(old);
            }
            self.unload(Some(window), cx);
            self.install(media, cx);
        }
        cx.notify();
    }

    /// A read came back with nothing. A picture already up stays up.
    fn fail(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state, State::Loading) {
            self.state = State::Failed;
            cx.notify();
        }
    }

    fn unload(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if let State::Loaded(mut media) = std::mem::replace(&mut self.state, State::Unloaded) {
            media.drop_textures(window, cx);
            cx.notify();
        }
    }

    /// Whatever read was on its way is no longer wanted; the next draw asks
    /// again.
    pub(super) fn abandon_read(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state, State::Loading) {
            self.state = State::Unloaded;
            cx.notify();
        }
    }

    fn placement(&self) -> Placement {
        let pan = match self.mode {
            Mode::Image { pan } => pan,
            Mode::Pdf(_) | Mode::Audio(_) => Point::default(),
        };
        place(
            (self.info.width, self.info.height),
            self.bounds.size,
            self.zoom,
            pan,
        )
    }

    /// Moves a picture's pan to `pan`, held to its edges.
    fn pan_picture(&mut self, pan: Point<Pixels>) {
        self.mode = Mode::Image { pan };
        let pan = self.placement().pan;
        self.mode = Mode::Image { pan };
    }

    fn scale(&self) -> f32 {
        match self.mode {
            Mode::Pdf(_) => self.pdf_scale(),
            Mode::Image { .. } => self.placement().scale,
            Mode::Audio(_) => 1.,
        }
    }

    /// Audio has no size on screen: nothing to zoom or pan, and no extent.
    pub(super) fn is_audio(&self) -> bool {
        matches!(self.mode, Mode::Audio(_))
    }

    /// What the status bar says: dimensions (for a PDF, the page), file size
    /// and zoom.
    pub(super) fn readout(&self) -> (SharedString, SharedString, SharedString) {
        let extent = match (&self.mode, self.page_position()) {
            (Mode::Image { .. }, _) => format!("{} × {}", self.info.width, self.info.height),
            (Mode::Pdf(_), Some((page, pages))) => format!("{page} / {pages}"),
            (Mode::Pdf(_), None) => "–".into(),
            (Mode::Audio(_), _) => String::new(),
        };
        (
            extent.into(),
            crate::ui::remote_connect::human_bytes(self.info.file_len).into(),
            format!("{}%", (self.scale() * 100.).round()).into(),
        )
    }

    /// Zooms to `scale`, keeping what is under `anchor` (from the pane's
    /// centre) where it is.
    fn zoom_to(&mut self, scale: f32, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        if matches!(self.mode, Mode::Pdf(_)) {
            self.pdf_zoom_to(scale, anchor, cx);
            return;
        }
        if self.is_audio() {
            return;
        }
        let now = self.placement();
        let floor = fit_scale((self.info.width, self.info.height), self.bounds.size).min(MIN_ZOOM);
        let scale = scale.clamp(floor, MAX_ZOOM);
        let ratio = scale / now.scale;
        self.zoom = Some(scale);
        self.pan_picture(point(
            anchor.x - (anchor.x - now.pan.x) * ratio,
            anchor.y - (anchor.y - now.pan.y) * ratio,
        ));
        cx.notify();
    }

    pub(super) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        self.zoom_to(self.scale() * ZOOM_STEP, Point::default(), cx);
    }

    pub(super) fn zoom_out(&mut self, cx: &mut Context<Self>) {
        self.zoom_to(self.scale() / ZOOM_STEP, Point::default(), cx);
    }

    /// Fit: the whole picture, or a PDF's width.
    pub(super) fn zoom_fit(&mut self, cx: &mut Context<Self>) {
        self.zoom = None;
        match &mut self.mode {
            Mode::Image { pan } => *pan = Point::default(),
            Mode::Pdf(view) => view.centre(),
            Mode::Audio(_) => {}
        }
        self.pdf_settle(cx);
        cx.notify();
    }

    pub(super) fn zoom_actual(&mut self, cx: &mut Context<Self>) {
        self.zoom_to(1., Point::default(), cx);
    }

    fn pan_by(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        if matches!(self.mode, Mode::Pdf(_)) {
            self.pdf_move(delta, cx);
            return;
        }
        if self.is_audio() {
            return;
        }
        let pan = self.placement().pan;
        self.pan_picture(point(pan.x + delta.x, pan.y + delta.y));
        cx.notify();
    }

    fn on_scroll(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if !(event.modifiers.control || event.modifiers.platform) {
            let delta = event.delta.pixel_delta(window.line_height());
            self.pan_by(delta, cx);
            return;
        }
        // A wheel notch is one step; a touchpad's trickle of pixels adds up
        // to one.
        let steps = match event.delta {
            ScrollDelta::Lines(lines) if lines.y != 0. => lines.y.signum(),
            ScrollDelta::Lines(_) => 0.,
            ScrollDelta::Pixels(pixels) => (f32::from(pixels.y) / 100.).clamp(-1., 1.),
        };
        if steps == 0. {
            return;
        }
        let centre = self.bounds.center();
        let anchor = point(event.position.x - centre.x, event.position.y - centre.y);
        self.zoom_to(self.scale() * ZOOM_STEP.powf(steps), anchor, cx);
    }
}

/// Squares behind a transparent picture, in two mid greys so that both black
/// and white artwork show on either kind of theme.
fn checkerboard(image: Bounds<Pixels>, pane: Bounds<Pixels>, window: &mut Window) {
    const CELL: f32 = 10.;
    let shown = image.intersect(&pane);
    if shown.size.width <= px(0.) || shown.size.height <= px(0.) {
        return;
    }
    window.paint_quad(fill(shown, gpui::rgb(0x808080)));
    let cell = |at: Pixels, from: Pixels| (f32::from(at - from) / CELL).floor() as i64;
    for row in cell(shown.top(), image.top())..=cell(shown.bottom(), image.top()) {
        for column in cell(shown.left(), image.left())..=cell(shown.right(), image.left()) {
            if (row + column) % 2 != 0 {
                continue;
            }
            let square = Bounds::new(
                point(
                    image.left() + px(column as f32 * CELL),
                    image.top() + px(row as f32 * CELL),
                ),
                size(px(CELL), px(CELL)),
            )
            .intersect(&shown);
            if square.size.width > px(0.) && square.size.height > px(0.) {
                window.paint_quad(fill(square, gpui::rgb(0xa8a8a8)));
            }
        }
    }
}

impl Render for MediaView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let placement = self.placement();
        if let Mode::Image { pan } = &mut self.mode {
            *pan = placement.pan;
        }
        let scrollbar = self.pdf_scrollbar(cx);
        let pages = self.render_pages(window, cx);
        let controls = self.audio_render(window, cx);
        let (content, transparent, message) = match &self.state {
            State::Loaded(Media::Image(picture)) => {
                (Some(picture.frames.clone()), picture.transparent, None)
            }
            State::Loaded(Media::Pdf(document)) if document.is_blank() => {
                (None, false, Some(L10nKey::EditorPdfFailed))
            }
            State::Loaded(Media::Pdf(_) | Media::Audio(_)) => (None, false, None),
            State::Failed if matches!(self.mode, Mode::Pdf(_)) => {
                (None, false, Some(L10nKey::EditorPdfFailed))
            }
            State::Failed if self.is_audio() => (None, false, Some(L10nKey::EditorAudioFailed)),
            State::Failed => (None, false, Some(L10nKey::EditorImageFailed)),
            State::Unloaded | State::Loading => (None, false, Some(L10nKey::PanelLoading)),
        };
        let view = cx.entity().downgrade();
        // The pane's size is only known once laid out; a change asks for
        // another frame.
        let measure = canvas(
            move |bounds, _window, cx| {
                let view = view.clone();
                cx.defer(move |cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.bounds != bounds {
                            // A new width is a new fit, and so a new scale.
                            if this.bounds.size != bounds.size {
                                this.pdf_settle(cx);
                            }
                            this.bounds = bounds;
                            cx.notify();
                        }
                    });
                });
            },
            move |pane, _, window, _cx| {
                if transparent {
                    let image = Bounds::new(
                        point(
                            pane.left() + placement.origin.x,
                            pane.top() + placement.origin.y,
                        ),
                        placement.size,
                    );
                    checkerboard(image, pane, window);
                }
            },
        )
        .absolute()
        .size_full();

        div()
            .id("editor-media")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .overflow_hidden()
            .child(measure)
            .children(pages)
            .children(controls)
            .children(content.map(|frames| {
                // The id is what lets gpui keep an animation's place.
                img(frames)
                    .id("editor-media-image")
                    .absolute()
                    .left(placement.origin.x)
                    .top(placement.origin.y)
                    .w(placement.size.width)
                    .h(placement.size.height)
            }))
            .children(message.map(|key| {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(key))
            }))
            .children(scrollbar)
            .on_key_down(cx.listener(Self::pdf_key))
            .on_key_down(cx.listener(Self::audio_key))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    this.drag = Some(event.position);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                let Some(from) = this.drag else {
                    return;
                };
                if event.pressed_button != Some(MouseButton::Left) {
                    this.drag = None;
                    return;
                }
                this.drag = Some(event.position);
                this.pan_by(
                    point(event.position.x - from.x, event.position.y - from.y),
                    cx,
                );
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag = None),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag = None),
            )
    }
}

/// The zoom rows of a media buffer's context menu.
pub(super) fn zoom_menu_items(menu: PopupMenu, view: &Entity<MediaView>) -> PopupMenu {
    let zoom = |label: L10nKey, apply: ZoomCommand| {
        let view = view.clone();
        PopupMenuItem::new(t(label)).on_click(move |_, _, cx| view.update(cx, apply))
    };
    menu.item(zoom(L10nKey::EditorImageZoomIn, MediaView::zoom_in))
        .item(zoom(L10nKey::EditorImageZoomOut, MediaView::zoom_out))
        .item(zoom(L10nKey::EditorImageFit, MediaView::zoom_fit))
        .item(zoom(L10nKey::EditorImageActualSize, MediaView::zoom_actual))
}

impl Tty7App {
    /// Turns a freshly made, empty buffer into a view of `opened`.
    pub(super) fn editor_attach_media(
        &mut self,
        id: BufferId,
        opened: Opened,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| MediaView::new(opened, cx));
        cx.default_global::<PictureCache>()
            .recent
            .insert(0, view.downgrade());
        // The status bar reads the zoom and the file strip what is playing, so
        // they have to follow. The input this replaces never changes.
        let observe = cx.observe_in(&view, window, move |this, view, window, cx| {
            // The file changed while it was playing, and it has stopped.
            if view.update(cx, |view, _| view.audio_take_reload()) {
                this.editor_media_read(id, window, cx);
            }
            // Playing kept it from being evicted, wherever it was.
            if view.read(cx).is_audio() && !view.read(cx).audio_playing() {
                enforce_budget(Some(window), cx);
            }
            cx.notify();
        });
        if let Some(f) = self.buffer_mut(id) {
            // `photo.md` may hold a picture; there is nothing to render as
            // Markdown.
            f.preview = false;
            f.media = Some(view);
            f._observe = observe;
        }
    }

    /// A picture has just been opened, decoded, in some tab — perhaps one left
    /// while it was loading, where nothing on screen changes to have it counted.
    pub(super) fn editor_media_opened(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // What is on screen is brought up to date first, or a picture opened in
        // front would pass for a hidden one.
        self.editor_media_sync(window, cx);
        enforce_budget(Some(window), cx);
    }

    /// The active buffer's media, when it is one.
    pub(super) fn active_media(&self) -> Option<Entity<MediaView>> {
        self.active_buffer()?.media.clone()
    }

    /// Once per frame: notes what this window has on screen, loads what of it
    /// is not loaded, and lets go of what no longer fits the budget.
    pub(super) fn editor_media_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut shown: Vec<(BufferId, Entity<MediaView>)> = self
            .tab_code()
            .filter(|c| c.visible)
            .into_iter()
            .flat_map(|c| [c.active_id(), c.other_active_id()])
            .flatten()
            .filter_map(|id| Some((id, self.buffer(id)?.media.clone()?)))
            .collect();
        // Both sides of a split may show the one picture.
        shown.dedup_by_key(|(id, _)| *id);
        let ids: Vec<EntityId> = shown.iter().map(|(_, v)| v.entity_id()).collect();
        let app = cx.entity().downgrade();
        let cache = cx.default_global::<PictureCache>();
        let before = cache
            .on_screen
            .iter()
            .find(|(a, _)| *a == app)
            .map(|(_, ids)| ids.clone())
            .unwrap_or_default();
        if before != ids {
            cache.on_screen.retain(|(a, _)| *a != app);
            cache.on_screen.push((app, ids.clone()));
            cache
                .recent
                .retain(|v| !ids.contains(&v.entity_id()) && v.upgrade().is_some());
            for (_, view) in shown.iter().rev() {
                cache.recent.insert(0, view.downgrade());
            }
            // Coming back to a picture that would not load is worth a try.
            for (_, view) in shown
                .iter()
                .filter(|(_, v)| !before.contains(&v.entity_id()))
            {
                view.update(cx, |view, _| {
                    if matches!(view.state, State::Failed) {
                        view.state = State::Unloaded;
                    }
                });
            }
            enforce_budget(Some(window), cx);
        }
        for (id, view) in shown {
            // A rename moves the buffer's path under the view.
            if view.read(cx).is_audio()
                && let Some(name) = self.buffer(id).map(OpenFile::label)
            {
                view.update(cx, |view, cx| view.audio_named(name, cx));
            }
            if matches!(view.read(cx).state, State::Unloaded) {
                view.update(cx, |view, _| view.state = State::Loading);
                self.editor_media_read(id, window, cx);
            }
        }
    }

    /// Reads a media file again: its content if that is loaded, wanted or
    /// last failed, otherwise only its header.
    pub(super) fn editor_media_read(
        &mut self,
        id: BufferId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.buffer(id).and_then(|f| f.media.clone()) else {
            return;
        };
        if view.update(cx, |view, _| view.audio_defer_reload()) {
            return;
        }
        let state = &view.read(cx).state;
        let decode = !matches!(state, State::Unloaded);
        // A PDF on screen is replaced only by a finished one.
        let replacing = matches!(state, State::Loaded(Media::Pdf(_)));
        self.editor_read_again(
            id,
            window,
            cx,
            move |h, path| {
                let unreadable = |why| std::io::Error::new(std::io::ErrorKind::InvalidData, why);
                let bytes = h.read_file(path, read_limit(path).unwrap_or(MAX_MEDIA_BYTES))?;
                if replacing && !pdf::is_complete(&bytes) {
                    return Err(unreadable("an unfinished PDF"));
                }
                match read_file(path, bytes, decode) {
                    Sniffed::Media(opened) => Ok(opened),
                    _ => Err(unreadable("not a readable media file")),
                }
            },
            move |app, result, window, cx| {
                let Some(f) = app.buffer_mut(id) else {
                    return;
                };
                // Not held while reading: closing the file has to be the end
                // of the view, which is what stops its audio.
                let Some(view) = f.media.clone() else {
                    return;
                };
                match result {
                    Ok((opened, mtime)) => {
                        f.disk_mtime = mtime;
                        f.conflict = None;
                        view.update(cx, |view, cx| view.take(opened, window, cx));
                        enforce_budget(Some(window), cx);
                    }
                    Err(_) => view.update(cx, |view, cx| view.fail(cx)),
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage, Rgba, RgbaImage};

    pub(super) fn encoded(picture: DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        picture.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    fn solid(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, Rgb([200, 10, 30])))
    }

    fn decode(bytes: &[u8]) -> Option<(Info, Picture)> {
        decode_picture(bytes, MAX_PIXELS, MAX_TEXTURE_SIDE, MAX_ANIMATION_BYTES)
    }

    fn picture(bytes: &[u8]) -> (Info, Picture) {
        decode(bytes).expect("decoded as a picture")
    }

    fn gif(width: u32, height: u32, frames: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
        for i in 0..frames {
            let shade = (i % 250) as u8;
            let frame = RgbaImage::from_pixel(width, height, Rgba([shade, 0, 0, 255]));
            encoder.encode_frame(image::Frame::new(frame)).unwrap();
        }
        drop(encoder);
        bytes
    }

    /// An EXIF block holding one tag: orientation 6, a quarter turn clockwise.
    const QUARTER_TURN: &[u8] = &[
        b'M', b'M', 0, 42, 0, 0, 0, 8, // header, first directory at 8
        0, 1, // one entry
        0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, // orientation, SHORT, 6
        0, 0, 0, 0, // no next directory
    ];

    const RED: [u8; 3] = [220, 20, 20];
    const GREEN: [u8; 3] = [20, 220, 20];
    const BLUE: [u8; 3] = [20, 20, 220];
    const WHITE: [u8; 3] = [230, 230, 230];

    /// 32 × 16 with its corners red, green, blue and white, clockwise from the
    /// top left.
    fn corners() -> RgbImage {
        RgbImage::from_fn(32, 16, |x, y| {
            Rgb(match (x < 16, y < 8) {
                (true, true) => RED,
                (false, true) => GREEN,
                (false, false) => BLUE,
                (true, false) => WHITE,
            })
        })
    }

    /// Checks `corners` after a quarter turn clockwise, in BGRA.
    fn assert_turned(shown: &Picture, frame: usize) {
        let pixels = shown.frames.as_bytes(frame).unwrap();
        let size = shown.frames.size(frame);
        assert_eq!((size.width.0, size.height.0), (16, 32));
        for (x, y, [r, g, b]) in [(2, 2, WHITE), (13, 2, RED), (13, 29, GREEN), (2, 29, BLUE)] {
            let at = (y * 16 + x) * 4;
            for (got, want) in pixels[at..at + 3].iter().zip([b, g, r]) {
                assert!(got.abs_diff(want) < 40, "at {x},{y}: {got} for {want}");
            }
        }
    }

    #[test]
    fn every_supported_format_is_known_by_its_content() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::Gif,
            ImageFormat::WebP,
            ImageFormat::Bmp,
            ImageFormat::Ico,
            ImageFormat::Tiff,
        ] {
            let source = match format {
                ImageFormat::Ico | ImageFormat::WebP | ImageFormat::Gif => {
                    DynamicImage::ImageRgba8(solid(8, 4).into_rgba8())
                }
                _ => solid(8, 4),
            };
            let bytes = encoded(source, format);
            let (info, _) = picture(&bytes);
            assert_eq!((info.width, info.height), (8, 4), "{format:?}");
            let probed = read(&bytes, false).unwrap();
            assert!(probed.media.is_none());
            assert_eq!(probed.info, info);
        }
    }

    #[test]
    fn a_name_promises_a_picture_by_its_extension() {
        for name in ["a.png", "a.JPG", "a.jpeg", "a.gif", "a.webp", "a.tif"] {
            assert!(has_image_extension(Path::new(name)), "{name}");
        }
        for name in ["a.svg", "a.rs", "a", "a.avif"] {
            assert!(!has_image_extension(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn text_and_damaged_files_are_not_pictures() {
        assert!(decode(b"just some notes saved as x.png\n").is_none());
        assert!(decode(b"BM stands for bitmap, and this is prose\n").is_none());
        assert!(decode(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>").is_none());
        let whole = encoded(solid(64, 64), ImageFormat::Png);
        assert!(decode(&whole[..whole.len() / 2]).is_none());
        assert!(decode(b"\x89PNG\r\n\x1a\n").is_none());
    }

    #[test]
    fn a_picture_over_the_dimension_bound_is_refused_and_a_long_one_scaled() {
        let bytes = encoded(solid(40, 10), ImageFormat::Png);
        assert!(decode_picture(&bytes, 399, 8192, 0).is_none());
        let (info, shown) = decode_picture(&bytes, 400, 20, 0).expect("within the bound");
        assert_eq!((info.width, info.height), (40, 10), "the file's own size");
        let texture = shown.frames.size(0);
        assert_eq!((texture.width.0, texture.height.0), (20, 5));
    }

    #[test]
    fn a_photo_is_turned_the_way_its_exif_says() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode_image(&corners())
            .unwrap();
        let mut turned = jpeg[..2].to_vec();
        turned.extend([0xff, 0xe1]);
        turned.extend(((2 + 6 + QUARTER_TURN.len()) as u16).to_be_bytes());
        turned.extend(b"Exif\0\0");
        turned.extend(QUARTER_TURN);
        turned.extend(&jpeg[2..]);
        let (info, shown) = picture(&turned);
        assert_eq!((info.width, info.height), (16, 32));
        assert_turned(&shown, 0);
    }

    /// The image crate writes no animations in WebP, so one is put together
    /// from two stills.
    #[test]
    fn an_animated_webp_is_turned_frame_by_frame() {
        fn chunk(out: &mut Vec<u8>, name: &[u8; 4], body: &[u8]) {
            out.extend(name);
            out.extend((body.len() as u32).to_le_bytes());
            out.extend(body);
            if body.len() % 2 == 1 {
                out.push(0);
            }
        }
        fn u24(out: &mut Vec<u8>, n: u32) {
            out.extend(&n.to_le_bytes()[..3]);
        }
        let still = encoded(DynamicImage::ImageRgb8(corners()), ImageFormat::WebP);
        let mut body = b"WEBP".to_vec();
        // Animation and EXIF.
        let mut header = vec![0x0a, 0, 0, 0];
        u24(&mut header, 31);
        u24(&mut header, 15);
        chunk(&mut body, b"VP8X", &header);
        chunk(&mut body, b"ANIM", &[0; 6]);
        for delay in [40, 70] {
            let mut frame = Vec::new();
            for n in [0, 0, 31, 15, delay] {
                u24(&mut frame, n);
            }
            frame.push(0);
            frame.extend(&still[12..]);
            chunk(&mut body, b"ANMF", &frame);
        }
        chunk(&mut body, b"EXIF", QUARTER_TURN);
        let mut bytes = b"RIFF".to_vec();
        bytes.extend((body.len() as u32).to_le_bytes());
        bytes.extend(body);

        let (info, shown) = picture(&bytes);
        assert_eq!((info.width, info.height), (16, 32));
        assert_eq!(shown.frames.frame_count(), 2);
        assert_turned(&shown, 0);
        assert_turned(&shown, 1);
        let delay = std::time::Duration::from(shown.frames.delay(1));
        assert_eq!(delay.as_millis(), 70);
    }

    #[test]
    fn an_animated_gif_keeps_its_frames_unless_they_are_too_many() {
        let bytes = gif(4, 4, 3);
        assert_eq!(picture(&bytes).1.frames.frame_count(), 3);
        let (_, still) = decode_picture(&bytes, 16, 8192, 4 * 4 * 4 * 2).unwrap();
        assert_eq!(still.frames.frame_count(), 1);

        let at_the_cap = picture(&gif(1, 1, MAX_ANIMATION_FRAMES)).1;
        assert_eq!(at_the_cap.frames.frame_count(), MAX_ANIMATION_FRAMES);
        let past_it = picture(&gif(1, 1, MAX_ANIMATION_FRAMES + 1)).1;
        assert_eq!(past_it.frames.frame_count(), 1);
    }

    #[test]
    fn a_gif_frame_larger_than_its_canvas_is_refused() {
        for frames in [1, 2] {
            let mut bytes = gif(64, 64, frames);
            assert!(decode(&bytes).is_some());
            // The logical screen's width and height, after "GIF89a".
            bytes[6..10].copy_from_slice(&[4, 0, 4, 0]);
            assert!(read(&bytes, false).is_some(), "the header looks fine");
            assert!(decode(&bytes).is_none(), "{frames} frames");
        }
    }

    #[test]
    fn transparency_is_noticed_and_colours_reach_gpui_as_bgra() {
        let clear = RgbaImage::from_pixel(2, 2, Rgba([1, 2, 3, 0]));
        let (_, shown) = picture(&encoded(DynamicImage::ImageRgba8(clear), ImageFormat::Png));
        assert!(shown.transparent);
        assert_eq!(&shown.frames.as_bytes(0).unwrap()[..4], [3, 2, 1, 0]);
        assert!(
            !picture(&encoded(solid(2, 2), ImageFormat::Png))
                .1
                .transparent
        );
    }

    #[test]
    fn the_budget_keeps_what_is_on_screen_and_then_the_most_recent() {
        let loaded = [(40, false), (90, true), (20, false), (5, false)];
        assert_eq!(over_budget(&loaded, 135), [2, 3]);
        assert_eq!(over_budget(&loaded, 50), [0, 2, 3]);
        assert!(over_budget(&loaded, 155).is_empty());
    }

    #[test]
    fn a_picture_fits_the_pane_without_being_enlarged_and_pans_only_to_its_edges() {
        let pane = size(px(100.), px(100.));
        let small = place((20, 10), pane, None, point(px(30.), px(30.)));
        assert_eq!(small.scale, 1.);
        assert_eq!(small.pan, Point::default());
        assert_eq!(small.origin, point(px(40.), px(45.)));
        assert_eq!(place((400, 200), pane, None, Point::default()).scale, 0.25);
        let zoomed = place((400, 100), pane, Some(1.), point(px(999.), px(999.)));
        assert_eq!(zoomed.pan, point(px(150.), px(0.)));
        assert_eq!(zoomed.origin, point(px(0.), px(0.)));
    }
}

#[cfg(test)]
mod gpui_tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    use gpui::{Entity, TestAppContext, VisualTestContext};
    use image::{Rgb, RgbImage};
    use tty7_core::host::local::LocalHost;
    use tty7_core::host::{ContentLimits, ContentQuery, ContentResults, ShellInventory};

    use super::super::DiskConflict;
    use super::super::tests::{settle, wait};
    use super::tests::encoded;
    use super::*;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::editor_session::{self, TabEditor};
    use crate::ui::host_ops::{
        Entry, Host, HostId, MTime, Meta, Output, SearchHit, SharedHost, WatchSub,
    };

    /// This machine, counting writes, and able to touch a file as soon as it
    /// has been read.
    struct RecordingHost {
        inner: SharedHost,
        writes: AtomicUsize,
        touch_after_read: AtomicBool,
    }

    impl Host for RecordingHost {
        fn id(&self) -> HostId {
            self.inner.id()
        }
        fn separator(&self) -> char {
            self.inner.separator()
        }
        fn is_absolute(&self, p: &Path) -> bool {
            self.inner.is_absolute(p)
        }
        fn read_dir(&self, dir: &Path, root: Option<&Path>) -> io::Result<Vec<Entry>> {
            self.inner.read_dir(dir, root)
        }
        fn stat(&self, p: &Path) -> io::Result<Meta> {
            self.inner.stat(p)
        }
        fn read_file(&self, p: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
            let bytes = self.inner.read_file(p, max_bytes);
            if self.touch_after_read.load(Ordering::SeqCst) {
                age(p, 60);
            }
            bytes
        }
        fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
            self.inner.canonicalize(p)
        }
        fn search(
            &self,
            roots: &[PathBuf],
            query: &str,
            limit: usize,
            max_dirs: usize,
            show_hidden: bool,
        ) -> io::Result<Vec<SearchHit>> {
            self.inner
                .search(roots, query, limit, max_dirs, show_hidden)
        }
        fn search_content(
            &self,
            roots: &[PathBuf],
            query: &ContentQuery,
            limits: &ContentLimits,
        ) -> io::Result<ContentResults> {
            self.inner.search_content(roots, query, limits)
        }
        fn write_file(&self, p: &Path, bytes: &[u8]) -> io::Result<Meta> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.write_file(p, bytes)
        }
        fn create_file_new(&self, p: &Path) -> io::Result<()> {
            self.inner.create_file_new(p)
        }
        fn create_dir(&self, p: &Path, recursive: bool) -> io::Result<()> {
            self.inner.create_dir(p, recursive)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.inner.rename(from, to)
        }
        fn remove(&self, p: &Path, recursive: bool) -> io::Result<()> {
            self.inner.remove(p, recursive)
        }
        fn repo_root(&self, p: &Path) -> io::Result<Option<PathBuf>> {
            self.inner.repo_root(p)
        }
        fn git(&self, cwd: &Path, args: &[&str]) -> io::Result<Output> {
            self.inner.git(cwd, args)
        }
        fn shells(&self) -> io::Result<ShellInventory> {
            self.inner.shells()
        }
        fn watch(&self, dirs: &[PathBuf]) -> io::Result<WatchSub> {
            self.inner.watch(dirs)
        }
    }

    /// Sets a file's modification time to `seconds` after a fixed past one, so
    /// any write is visible in it.
    fn age(file: &Path, seconds: u64) {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + seconds);
        let file = std::fs::File::options().write(true).open(file).unwrap();
        file.set_modified(at).unwrap();
    }

    fn mtime(file: &Path) -> SystemTime {
        std::fs::metadata(file).unwrap().modified().unwrap()
    }

    pub(super) fn png(width: u32) -> Vec<u8> {
        let red = RgbImage::from_pixel(width, 6, Rgb([200, 10, 30]));
        encoded(DynamicImage::ImageRgb8(red), ImageFormat::Png)
    }

    pub(super) fn fixture(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = crate::ui::code_editor::tests::test_real_dir(dir.path()).join(name);
        std::fs::write(&file, bytes).unwrap();
        (dir, file)
    }

    pub(super) fn view_of(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> Entity<MediaView> {
        app.read_with(vcx, |app, _| app.active_media().expect("media"))
    }

    fn loaded(view: &Entity<MediaView>, vcx: &mut VisualTestContext) -> bool {
        view.read_with(vcx, |v, _| v.held_bytes().is_some())
    }

    fn open_on(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        host: Option<SharedHost>,
        path: &Path,
    ) -> BufferId {
        app.update_in(vcx, |app, window, cx| match host {
            Some(host) => app.editor_open_on_host(host, path, window, cx),
            None => app.open_file_in_editor(path, window, cx),
        });
        wait(vcx, |vcx| {
            app.read_with(vcx, |app, _| {
                app.active_buffer().is_some_and(|f| f.path == path)
            })
        });
        settle(vcx);
        app.read_with(vcx, |app, _| app.active_buffer().unwrap().id())
    }

    pub(super) fn open(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        path: &Path,
    ) -> BufferId {
        open_on(app, vcx, None, path)
    }

    /// Lets a read on the host's thread land, when there is nothing on screen
    /// to wait for.
    fn linger(vcx: &mut VisualTestContext) {
        for _ in 0..20 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        settle(vcx);
    }

    fn recording() -> Arc<RecordingHost> {
        Arc::new(RecordingHost {
            inner: LocalHost::new(),
            writes: AtomicUsize::new(0),
            touch_after_read: AtomicBool::new(false),
        })
    }

    #[gpui::test]
    fn no_save_command_ever_writes_a_picture(cx: &mut TestAppContext) {
        never_written(cx, "shot.png", png(8));
    }

    /// Asks for every kind of save on a media file and checks nothing moved.
    pub(super) fn never_written(cx: &mut TestAppContext, name: &str, bytes: Vec<u8>) {
        let (_dir, file) = fixture(name, &bytes);
        age(&file, 0);
        let written = mtime(&file);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let host = recording();
        let id = open_on(&app, &mut vcx, Some(host.clone()), &file);

        let unchanged = |what: &str, vcx: &mut VisualTestContext| {
            linger(vcx);
            assert_eq!(host.writes.load(Ordering::SeqCst), 0, "{what}");
            assert_eq!(std::fs::read(&file).unwrap(), bytes, "{what}");
            assert_eq!(mtime(&file), written, "{what}");
            assert!(!vcx.did_prompt_for_new_path(), "{what}");
            assert!(!vcx.has_pending_prompt(), "{what}");
            app.read_with(vcx, |app, _| {
                let f = app.buffer(id).unwrap();
                assert!(!f.dirty && !f.saving && f.path == file, "{what}");
                assert!(app.editor.bar.is_none(), "{what}");
            });
        };
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_save_active(window, cx)
        });
        unchanged("save", &mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_save_as_active(window, cx)
        });
        unchanged("save as", &mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_save_to(id, file.clone(), false, window, cx)
        });
        unchanged("save to", &mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.toggle_line_ending(cx);
            app.editor_save_file(id, true, true, window, cx);
        });
        unchanged("line ending, then a forced save and close", &mut vcx);
        assert!(app.read_with(&vcx, |app, _| {
            app.editor_unsaved().is_empty() && !app.editor_can_dispatch()
        }));
        app.read_with(&vcx, |app, _| {
            let f = app.buffer(id).unwrap();
            let text = SaveBytes::of(f, "text", &TextFormat::default());
            assert!(text.is_none(), "the write function has nothing to take");
        });
    }

    #[gpui::test]
    fn a_picture_is_opened_once_and_keeps_its_zoom(cx: &mut TestAppContext) {
        let (dir, file) = fixture("shot.png", &png(8));
        let text = crate::ui::code_editor::tests::test_real_dir(dir.path()).join("notes.png");
        std::fs::write(&text, "not a picture\n").unwrap();
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let id = open(&app, &mut vcx, &file);
        let view = view_of(&app, &mut vcx);
        view.update(&mut vcx, |view, cx| view.zoom_in(cx));

        // A text file is text whatever it is called.
        let other = open(&app, &mut vcx, &text);
        app.read_with(&vcx, |app, cx| {
            let f = app.buffer(other).unwrap();
            assert!(f.media.is_none());
            assert_eq!(f.input.read(cx).text().to_string(), "not a picture\n");
        });

        assert_eq!(open(&app, &mut vcx, &file), id);
        assert_eq!(app.read_with(&vcx, |app, _| app.editor.buffers.len()), 2);
        assert_eq!(view.read_with(&vcx, |v, _| v.readout().2), "125%");
    }

    #[gpui::test]
    fn a_picture_wins_over_the_remembered_markdown_preview(cx: &mut TestAppContext) {
        let (_dir, file) = fixture("photo.md", &png(8));
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        vcx.update(|_, cx| {
            let mut cfg = cx.global::<crate::core::config::Config>().clone();
            cfg.editor_markdown_preview = true;
            cx.set_global(cfg);
        });
        let id = open(&app, &mut vcx, &file);
        app.read_with(&vcx, |app, _| {
            let f = app.buffer(id).unwrap();
            assert!(f.media.is_some() && !f.preview);
        });
    }

    #[gpui::test]
    fn ctrl_wheel_zooms_and_dragging_pans(cx: &mut TestAppContext) {
        let (_dir, file) = fixture("wide.png", &png(4000));
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        open(&app, &mut vcx, &file);
        settle(&mut vcx);
        let view = view_of(&app, &mut vcx);
        let (bounds, fitted) = view.read_with(&vcx, |v, _| (v.bounds, v.placement().scale));
        assert!(
            bounds.size.width > px(0.) && fitted < 1.,
            "fitted to the pane"
        );

        vcx.simulate_event(ScrollWheelEvent {
            position: bounds.center(),
            delta: ScrollDelta::Lines(point(0., 3.)),
            modifiers: gpui::Modifiers::control(),
            ..Default::default()
        });
        settle(&mut vcx);
        let zoomed = view.read_with(&vcx, |v, _| v.placement().scale);
        assert_eq!(zoomed, fitted * ZOOM_STEP);

        view.update(&mut vcx, |v, cx| v.zoom_actual(cx));
        settle(&mut vcx);
        let from = bounds.center();
        let to = point(from.x - px(40.), from.y);
        let none = gpui::Modifiers::none();
        vcx.simulate_mouse_down(from, MouseButton::Left, none);
        vcx.simulate_mouse_move(to, MouseButton::Left, none);
        vcx.simulate_mouse_up(to, MouseButton::Left, none);
        assert_eq!(
            view.read_with(&vcx, |v, _| v.placement().pan),
            point(px(-40.), px(0.))
        );
        assert!(app.update_in(&mut vcx, |app, window, cx| {
            app.editor_panel_has_focus(window, cx)
        }));

        // Let go outside the pane: the drag is over.
        let outside = point(bounds.left() - px(20.), from.y);
        vcx.simulate_mouse_down(from, MouseButton::Left, none);
        vcx.simulate_mouse_up(outside, MouseButton::Left, none);
        assert!(view.read_with(&vcx, |v, _| v.drag.is_none()));
    }

    #[gpui::test]
    fn a_picture_follows_the_disk_and_goes_when_closed(cx: &mut TestAppContext) {
        let (_dir, file) = fixture("shot.png", &png(8));
        age(&file, 0);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let host = recording();
        let id = open_on(&app, &mut vcx, Some(host.clone()), &file);
        let view = view_of(&app, &mut vcx);
        let reload = |app: &Entity<Tty7App>, vcx: &mut VisualTestContext| {
            app.update_in(vcx, |app, window, cx| {
                app.editor_reload_from_disk(id, window, cx)
            });
        };

        std::fs::write(&file, png(12)).unwrap();
        age(&file, 10);
        // Written to again while the new version is being read.
        host.touch_after_read.store(true, Ordering::SeqCst);
        reload(&app, &mut vcx);
        wait(&mut vcx, |vcx| {
            view.read_with(vcx, |v, _| v.info.width == 12)
        });
        host.touch_after_read.store(false, Ordering::SeqCst);
        let recorded = app.read_with(&vcx, |app, _| app.buffer(id).unwrap().disk_mtime);
        let before_read = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_010);
        assert_eq!(
            recorded,
            Some(MTime::from_system_time(before_read)),
            "the version read, not the one that followed"
        );

        // Deleted, as far as the tree knows, with a reload on its way.
        reload(&app, &mut vcx);
        app.update(&mut vcx, |app, cx| {
            app.editor_path_removed(host.id(), &file, cx)
        });
        linger(&mut vcx);
        let conflict = app.read_with(&vcx, |app, _| app.buffer(id).unwrap().conflict);
        assert_eq!(conflict, Some(DiskConflict::Deleted));

        std::fs::remove_file(&file).unwrap();
        reload(&app, &mut vcx);
        linger(&mut vcx);
        assert!(loaded(&view, &mut vcx), "the picture stays up");

        let weak = view.downgrade();
        drop(view);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        settle(&mut vcx);
        assert!(weak.upgrade().is_none(), "nothing holds the picture");
        assert!(!file.exists(), "closing does not bring it back");
    }

    /// Puts `state` back into the first tab as a relaunch would, waits for the
    /// file in front, and gives the views in strip order.
    pub(super) fn restore(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        state: TabEditor,
    ) -> (tty7_core::core::machine::TabId, Vec<Entity<MediaView>>) {
        let tab = app.read_with(vcx, |app, _| app.tabs[0].tree_id.get());
        vcx.update(|_, cx| editor_session::put(cx, tab, state));
        app.update_in(vcx, |app, window, cx| {
            app.editor.restored.remove(&tab);
            app.editor_restore_active(window, cx);
        });
        wait(vcx, |vcx| {
            settle(vcx);
            app.read_with(vcx, |app, cx| {
                app.active_media()
                    .is_some_and(|v| v.read(cx).held_bytes().is_some())
            })
        });
        let views = app.read_with(vcx, |app, _| {
            app.tab_code()
                .unwrap()
                .files
                .iter()
                .map(|id| app.buffer(*id).unwrap().media.clone().unwrap())
                .collect()
        });
        (tab, views)
    }

    #[gpui::test]
    fn only_what_is_shown_is_decoded_and_only_so_much_is_kept(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::ui::code_editor::tests::test_real_dir(dir.path());
        let files: Vec<PathBuf> = ["a.png", "b.png", "c.png"]
            .iter()
            .map(|name| root.join(name))
            .collect();
        for file in &files {
            std::fs::write(file, png(8)).unwrap();
        }
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let state = TabEditor {
            files: files.clone(),
            active: 1,
            visible: true,
            split: None,
            web: Vec::new(),
        };
        let (tab, views) = restore(&app, &mut vcx, state.clone());
        let held = |vcx: &mut VisualTestContext| -> Vec<bool> {
            views.iter().map(|v| loaded(v, vcx)).collect()
        };
        assert_eq!(held(&mut vcx), [false, true, false]);
        app.update(&mut vcx, |app, cx| app.editor_record_sessions(cx));
        let recorded = vcx.update(|_, cx| editor_session::get(cx, tab)).unwrap();
        assert_eq!(recorded, state);

        // Room for two of these: 8 × 6 RGBA each.
        vcx.update(|_, cx| cx.default_global::<PictureCache>().budget = 2 * 8 * 6 * 4);
        views[1].update(&mut vcx, |view, cx| view.zoom_in(cx));
        let show = |pos: usize, vcx: &mut VisualTestContext| {
            app.update_in(vcx, |app, window, cx| app.editor_activate(pos, window, cx));
            wait(vcx, |vcx| {
                settle(vcx);
                loaded(&views[pos], vcx)
            });
        };
        show(0, &mut vcx);
        assert_eq!(held(&mut vcx), [true, true, false]);
        show(2, &mut vcx);
        assert_eq!(
            held(&mut vcx),
            [true, false, true],
            "b was shown longest ago"
        );
        show(1, &mut vcx);
        assert_eq!(held(&mut vcx), [false, true, true]);
        assert_eq!(views[1].read_with(&vcx, |v, _| v.readout().2), "125%");
    }

    #[gpui::test]
    fn a_picture_opened_into_a_tab_left_behind_still_counts(cx: &mut TestAppContext) {
        let (_dir, file) = fixture("late.png", &png(8));
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
        crate::ui::i18n::set_locale("en");
        vcx.update(|_, cx| cx.default_global::<PictureCache>().budget = 0);
        app.update_in(&mut vcx, |app, window, cx| {
            app.open_file_in_editor(&file, window, cx);
            // Left before the read lands.
            app.active = 1 - app.active;
        });
        wait(&mut vcx, |vcx| {
            app.read_with(vcx, |app, _| !app.editor.buffers.is_empty())
        });
        let view = app.read_with(&vcx, |app, _| app.editor.buffers[0].media.clone().unwrap());
        assert!(!loaded(&view, &mut vcx), "nobody is looking at it");
    }
}
