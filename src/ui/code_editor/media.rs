//! Files the editor shows rather than edits: today, pictures.
//!
//! A media file is an ordinary buffer in the strip — it dedupes, splits,
//! restores and watches like one — with [`OpenFile::media`] set and an empty
//! input nobody sees. There is no text behind it, so nothing may ever write it
//! back: see [`SaveBytes`].

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, FocusHandle, MouseButton, Pixels, Point, RenderImage,
    ScrollDelta, ScrollWheelEvent, SharedString, Size, Window, canvas, div, fill, img, point, px,
    size,
};
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use image::{AnimationDecoder as _, DynamicImage, ImageDecoder as _, ImageFormat};

use super::{BufferId, DiskConflict, OpenFile};
use crate::ui::app::Tty7App;
use crate::ui::editor_text::{self, TextFormat};
use crate::ui::host_ops::{HostOps, MTime};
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

/// How much all of an animation's frames may come to. Past it only the first
/// frame is shown.
const MAX_ANIMATION_BYTES: u64 = 256 * 1024 * 1024;

const ZOOM_STEP: f32 = 1.25;
const MAX_ZOOM: f32 = 32.;
const MIN_ZOOM: f32 = 0.1;

/// A decoded file, ready to show.
pub(super) enum Media {
    Image(Picture),
}

pub(super) struct Picture {
    /// BGRA, as gpui wants it; more than one frame for an animation.
    frames: Arc<RenderImage>,
    /// The file's own size, upright — not the texture's, which may be smaller.
    width: u32,
    height: u32,
    file_len: u64,
    /// Whether anything shows through, and so wants a backdrop.
    transparent: bool,
}

/// Whether a name promises a picture, which is what earns a file the larger
/// read limit. What it *is* is decided by its content, in [`decode`].
pub(super) fn has_image_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff"
        )
    })
}

/// The picture in `bytes`, or `None` for anything else: not an image, a
/// damaged one, or one too large to hold. Runs on the host's thread.
pub(super) fn decode(bytes: &[u8]) -> Option<Media> {
    decode_picture(bytes, MAX_PIXELS, MAX_TEXTURE_SIDE, MAX_ANIMATION_BYTES).map(Media::Image)
}

fn decode_picture(
    bytes: &[u8],
    max_pixels: u64,
    max_side: u32,
    max_animation: u64,
) -> Option<Picture> {
    let format = image::guess_format(bytes).ok()?;
    if !matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
            | ImageFormat::Ico
            | ImageFormat::Tiff
    ) {
        return None;
    }
    let mut decoder = image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_decoder()
        .ok()?;
    let (w, h) = decoder.dimensions();
    let pixels = u64::from(w) * u64::from(h);
    if pixels == 0 || pixels > max_pixels {
        return None;
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);

    let animation = (w <= max_side && h <= max_side)
        .then(|| decode_animation(bytes, format, pixels * 4, max_animation))
        .flatten();
    let (frames, width, height, transparent) = match animation {
        Some(mut frames) => {
            let transparent = frames.iter().any(|f| has_alpha(f.buffer()));
            for frame in &mut frames {
                swap_red_and_blue(frame.buffer_mut());
            }
            (frames, w, h, transparent)
        }
        None => {
            let mut picture = DynamicImage::from_decoder(decoder).ok()?;
            picture.apply_orientation(orientation);
            let (width, height) = (picture.width(), picture.height());
            if width > max_side || height > max_side {
                picture = picture.thumbnail(max_side, max_side);
            }
            let mut rgba = picture.into_rgba8();
            let transparent = has_alpha(&rgba);
            swap_red_and_blue(&mut rgba);
            (vec![image::Frame::new(rgba)], width, height, transparent)
        }
    };
    Some(Picture {
        frames: Arc::new(RenderImage::new(frames)),
        width,
        height,
        file_len: bytes.len() as u64,
        transparent,
    })
}

/// Every frame of an animated GIF or WebP, or `None` to show the file as a
/// still: not animated, or too many frames to keep.
fn decode_animation(
    bytes: &[u8],
    format: ImageFormat,
    frame_bytes: u64,
    max_bytes: u64,
) -> Option<Vec<image::Frame>> {
    let frames = match format {
        ImageFormat::Gif => image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
            .ok()?
            .into_frames(),
        ImageFormat::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            decoder.into_frames()
        }
        _ => return None,
    };
    let mut kept = Vec::new();
    for frame in frames {
        // A file cut short keeps the frames it has.
        let Ok(frame) = frame else { break };
        if (kept.len() as u64 + 1) * frame_bytes > max_bytes {
            return None;
        }
        kept.push(frame);
    }
    (kept.len() > 1).then_some(kept)
}

fn has_alpha(rgba: &image::RgbaImage) -> bool {
    rgba.pixels().any(|p| p.0[3] < u8::MAX)
}

fn swap_red_and_blue(rgba: &mut image::RgbaImage) {
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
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
        if file.media.is_some() {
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

/// One of the zoom buttons, as the status bar and the menu both offer them.
pub(super) type ZoomCommand = fn(&mut MediaView, &mut Context<MediaView>);

/// One media buffer on screen, with where the reader has got to in it. Held by
/// the buffer, so zoom and pan survive switching away.
pub(super) struct MediaView {
    media: Media,
    /// `None` follows the pane: fit.
    zoom: Option<f32>,
    /// How far the picture's centre is from the pane's.
    pan: Point<Pixels>,
    /// Where the pane was last laid out, in window coordinates.
    bounds: Bounds<Pixels>,
    drag: Option<Point<Pixels>>,
    pub(super) focus: FocusHandle,
}

impl MediaView {
    fn new(media: Media, cx: &mut Context<Self>) -> Self {
        // The texture lives in each window's atlas until told otherwise, so
        // it goes when the last handle to the buffer does, however that came
        // about.
        cx.on_release(|this: &mut Self, cx| {
            let Media::Image(picture) = &this.media;
            cx.drop_image(picture.frames.clone(), None);
        })
        .detach();
        Self {
            media,
            zoom: None,
            pan: Point::default(),
            bounds: Bounds::default(),
            drag: None,
            focus: cx.focus_handle(),
        }
    }

    /// Takes a newer version of the file, keeping the zoom and pan.
    fn replace(&mut self, media: Media, window: &mut Window, cx: &mut Context<Self>) {
        let Media::Image(old) = std::mem::replace(&mut self.media, media);
        cx.drop_image(old.frames, Some(window));
        cx.notify();
    }

    fn picture(&self) -> &Picture {
        let Media::Image(picture) = &self.media;
        picture
    }

    fn placement(&self) -> Placement {
        let picture = self.picture();
        place(
            (picture.width, picture.height),
            self.bounds.size,
            self.zoom,
            self.pan,
        )
    }

    /// What the status bar says: dimensions, file size and zoom.
    pub(super) fn readout(&self) -> (SharedString, SharedString, SharedString) {
        let picture = self.picture();
        (
            format!("{} × {}", picture.width, picture.height).into(),
            crate::ui::remote_connect::human_bytes(picture.file_len).into(),
            format!("{}%", (self.placement().scale * 100.).round()).into(),
        )
    }

    /// Zooms to `scale`, keeping what is under `anchor` (from the pane's
    /// centre) where it is.
    fn zoom_to(&mut self, scale: f32, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        let now = self.placement();
        let picture = self.picture();
        let floor = fit_scale((picture.width, picture.height), self.bounds.size).min(MIN_ZOOM);
        let scale = scale.clamp(floor, MAX_ZOOM);
        let ratio = scale / now.scale;
        self.pan = point(
            anchor.x - (anchor.x - now.pan.x) * ratio,
            anchor.y - (anchor.y - now.pan.y) * ratio,
        );
        self.zoom = Some(scale);
        self.pan = self.placement().pan;
        cx.notify();
    }

    pub(super) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        self.zoom_to(self.placement().scale * ZOOM_STEP, Point::default(), cx);
    }

    pub(super) fn zoom_out(&mut self, cx: &mut Context<Self>) {
        self.zoom_to(self.placement().scale / ZOOM_STEP, Point::default(), cx);
    }

    pub(super) fn zoom_fit(&mut self, cx: &mut Context<Self>) {
        self.zoom = None;
        self.pan = Point::default();
        cx.notify();
    }

    pub(super) fn zoom_actual(&mut self, cx: &mut Context<Self>) {
        self.zoom_to(1., Point::default(), cx);
    }

    fn pan_by(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        self.pan = point(self.pan.x + delta.x, self.pan.y + delta.y);
        self.pan = self.placement().pan;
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
        self.zoom_to(self.placement().scale * ZOOM_STEP.powf(steps), anchor, cx);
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let placement = self.placement();
        self.pan = placement.pan;
        let picture = self.picture();
        let frames = picture.frames.clone();
        let transparent = picture.transparent;
        let view = cx.entity().downgrade();
        // The pane's size is only known once laid out; a change asks for
        // another frame.
        let measure = canvas(
            move |bounds, _window, cx| {
                let view = view.clone();
                cx.defer(move |cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.bounds != bounds {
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
            .child(
                // The id is what lets gpui keep an animation's place.
                img(frames)
                    .id("editor-media-image")
                    .absolute()
                    .left(placement.origin.x)
                    .top(placement.origin.y)
                    .w(placement.size.width)
                    .h(placement.size.height),
            )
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
    }
}

impl Tty7App {
    /// Turns a freshly made, empty buffer into a view of `media`.
    pub(super) fn editor_attach_media(
        &mut self,
        id: BufferId,
        media: Media,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| MediaView::new(media, cx));
        // The status bar reads the zoom, so it has to follow it. The input
        // this replaces never changes.
        let observe = cx.observe(&view, |_, _, cx| cx.notify());
        if let Some(f) = self.buffer_mut(id) {
            f.media = Some(view);
            f._observe = observe;
        }
    }

    /// The active buffer's media, when it is one.
    pub(super) fn active_media(&self) -> Option<Entity<MediaView>> {
        self.active_buffer()?.media.clone()
    }

    /// [`Self::editor_reload_from_disk`] for a picture.
    pub(super) fn editor_reload_media(
        &mut self,
        id: BufferId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        let target = f.path.clone();
        let host = f.host.clone();
        f.reload_seq = f.reload_seq.wrapping_add(1);
        let seq = f.reload_seq;
        HostOps::run_in(
            host,
            window,
            cx,
            move |h| {
                let bytes = h.read_file(&target, MAX_MEDIA_BYTES)?;
                let media = decode(&bytes).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "not a readable picture")
                })?;
                let mtime = h.stat(&target).ok().and_then(|m| m.mtime);
                Ok((media, mtime))
            },
            move |app, result: std::io::Result<(Media, Option<MTime>)>, window, cx| {
                let Some(f) = app.buffer_mut(id) else {
                    return;
                };
                if f.reload_seq != seq {
                    return;
                }
                match result {
                    Ok((media, mtime)) => {
                        f.disk_mtime = mtime;
                        f.conflict = None;
                        if let Some(view) = f.media.clone() {
                            view.update(cx, |view, cx| view.replace(media, window, cx));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        f.conflict = Some(DiskConflict::Deleted);
                        f.disk_mtime = None;
                    }
                    // Half written, say: the picture on screen stays, and the
                    // next change event tries again.
                    Err(e) => log::warn!("editor: reload of {} failed: {e}", f.path.display()),
                }
                cx.notify();
            },
        );
    }

    /// Right-click on a picture: what [`Self::editor_body_menu`] offers that
    /// means something without text.
    pub(super) fn editor_media_menu(
        menu: PopupMenu,
        app: &gpui::WeakEntity<Self>,
        id: BufferId,
        cx: &App,
    ) -> PopupMenu {
        let Some(this) = app.upgrade() else {
            return menu;
        };
        let this = this.read(cx);
        let Some(view) = this.buffer(id).and_then(|f| f.media.clone()) else {
            return menu;
        };
        let zoom = |label: L10nKey, apply: ZoomCommand| {
            let view = view.clone();
            PopupMenuItem::new(t(label)).on_click(move |_, _, cx| view.update(cx, apply))
        };
        let menu = menu
            .min_w(px(220.))
            .item(
                PopupMenuItem::new(t(L10nKey::FileTreeContextAttachAgent)).on_click({
                    let app = app.clone();
                    move |_, _window, cx| {
                        let _ = app.update(cx, |this, cx| this.editor_attach_to_agent(id, cx));
                    }
                }),
            )
            .separator()
            .item(zoom(L10nKey::EditorImageZoomIn, MediaView::zoom_in))
            .item(zoom(L10nKey::EditorImageZoomOut, MediaView::zoom_out))
            .item(zoom(L10nKey::EditorImageFit, MediaView::zoom_fit))
            .item(zoom(L10nKey::EditorImageActualSize, MediaView::zoom_actual));
        this.editor_file_menu_items(menu, id, app, cx)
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

    fn picture(bytes: &[u8]) -> Picture {
        let Some(Media::Image(picture)) = decode(bytes) else {
            panic!("not decoded as a picture");
        };
        picture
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
            let shown = picture(&encoded(source, format));
            assert_eq!((shown.width, shown.height), (8, 4), "{format:?}");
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
        let shown = decode_picture(&bytes, 400, 20, 0).expect("within the bound");
        assert_eq!((shown.width, shown.height), (40, 10), "the file's own size");
        let texture = shown.frames.size(0);
        assert_eq!((texture.width.0, texture.height.0), (20, 5));
    }

    #[test]
    fn a_photo_is_turned_the_way_its_exif_says() {
        let jpeg = encoded(solid(16, 8), ImageFormat::Jpeg);
        // An APP1 segment holding one tag: Orientation = 6, a quarter turn.
        let tiff: &[u8] = &[
            b'M', b'M', 0, 42, 0, 0, 0, 8, // header, first directory at 8
            0, 1, // one entry
            0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, // orientation, SHORT, 6
            0, 0, 0, 0, // no next directory
        ];
        let mut turned = jpeg[..2].to_vec();
        turned.extend([0xff, 0xe1]);
        turned.extend(((2 + 6 + tiff.len()) as u16).to_be_bytes());
        turned.extend(b"Exif\0\0");
        turned.extend(tiff);
        turned.extend(&jpeg[2..]);
        let shown = picture(&turned);
        assert_eq!((shown.width, shown.height), (8, 16));
        assert_eq!(shown.frames.size(0).width.0, 8);
    }

    #[test]
    fn an_animated_gif_keeps_its_frames_unless_they_are_too_many() {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            for shade in [0, 120, 240] {
                let frame = RgbaImage::from_pixel(4, 4, Rgba([shade, 0, 0, 255]));
                encoder.encode_frame(image::Frame::new(frame)).unwrap();
            }
        }
        assert_eq!(picture(&bytes).frames.frame_count(), 3);
        let still = decode_picture(&bytes, 16, 8192, 4 * 4 * 4 * 2).unwrap();
        assert_eq!(still.frames.frame_count(), 1);
    }

    #[test]
    fn transparency_is_noticed_and_colours_reach_gpui_as_bgra() {
        let clear = RgbaImage::from_pixel(2, 2, Rgba([1, 2, 3, 0]));
        let shown = picture(&encoded(DynamicImage::ImageRgba8(clear), ImageFormat::Png));
        assert!(shown.transparent);
        assert_eq!(&shown.frames.as_bytes(0).unwrap()[..4], [3, 2, 1, 0]);
        assert!(!picture(&encoded(solid(2, 2), ImageFormat::Png)).transparent);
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
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use gpui::{Entity, TestAppContext, VisualTestContext};
    use image::{Rgb, RgbImage};

    use super::tests::encoded;
    use super::*;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::editor_session::{self, TabEditor};

    /// Files are read on a real thread; let them land.
    fn wait(vcx: &mut VisualTestContext, done: impl Fn(&mut VisualTestContext) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            vcx.run_until_parked();
            if done(vcx) {
                return;
            }
            assert!(Instant::now() < deadline, "never happened");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn draw(vcx: &mut VisualTestContext) {
        vcx.run_until_parked();
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.run_until_parked();
    }

    fn png(width: u32) -> Vec<u8> {
        let red = RgbImage::from_pixel(width, 6, Rgb([200, 10, 30]));
        encoded(DynamicImage::ImageRgb8(red), ImageFormat::Png)
    }

    fn fixture(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = crate::ui::code_editor::tests::test_real_dir(dir.path()).join(name);
        std::fs::write(&file, bytes).unwrap();
        (dir, file)
    }

    fn open(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, path: &Path) -> BufferId {
        app.update_in(vcx, |app, window, cx| {
            app.open_file_in_editor(path, window, cx);
        });
        wait(vcx, |vcx| {
            app.read_with(vcx, |app, _| {
                app.active_buffer().is_some_and(|f| f.path == path)
            })
        });
        draw(vcx);
        app.read_with(vcx, |app, _| app.active_buffer().unwrap().id())
    }

    fn width(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, id: BufferId) -> u32 {
        app.read_with(vcx, |app, cx| {
            let view = app.buffer(id).unwrap().media.as_ref().expect("media");
            view.read(cx).picture().width
        })
    }

    #[gpui::test]
    fn no_save_command_ever_writes_a_picture(cx: &mut TestAppContext) {
        let bytes = png(8);
        let (_dir, file) = fixture("shot.png", &bytes);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let id = open(&app, &mut vcx, &file);
        assert_eq!(width(&app, &mut vcx, id), 8);

        let unchanged = |what: &str, vcx: &mut VisualTestContext| {
            // Long enough for a write on the host's thread to show.
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(100));
            vcx.run_until_parked();
            assert_eq!(std::fs::read(&file).unwrap(), bytes, "{what}");
            app.read_with(vcx, |app, _| {
                let f = app.buffer(id).unwrap();
                assert!(!f.dirty && !f.saving && f.path == file, "{what}");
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
        let view = app.read_with(&vcx, |app, _| app.active_media().unwrap());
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
    fn ctrl_wheel_zooms_and_dragging_pans(cx: &mut TestAppContext) {
        let (_dir, file) = fixture("wide.png", &png(4000));
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        open(&app, &mut vcx, &file);
        draw(&mut vcx);
        let view = app.read_with(&vcx, |app, _| app.active_media().unwrap());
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
        draw(&mut vcx);
        let zoomed = view.read_with(&vcx, |v, _| v.placement().scale);
        assert_eq!(zoomed, fitted * ZOOM_STEP);

        view.update(&mut vcx, |v, cx| v.zoom_actual(cx));
        draw(&mut vcx);
        let from = bounds.center();
        let to = point(from.x - px(40.), from.y);
        let none = gpui::Modifiers::none();
        vcx.simulate_mouse_down(from, MouseButton::Left, none);
        vcx.simulate_mouse_move(to, MouseButton::Left, none);
        vcx.simulate_mouse_up(to, MouseButton::Left, none);
        assert_eq!(view.read_with(&vcx, |v, _| v.pan), point(px(-40.), px(0.)));
        assert!(app.update_in(&mut vcx, |app, window, cx| {
            app.editor_panel_has_focus(window, cx)
        }));
    }

    #[gpui::test]
    fn a_picture_follows_the_disk_and_goes_when_closed(cx: &mut TestAppContext) {
        let (_dir, file) = fixture("shot.png", &png(8));
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let id = open(&app, &mut vcx, &file);

        std::fs::write(&file, png(12)).unwrap();
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_reload_from_disk(id, window, cx)
        });
        wait(&mut vcx, |vcx| width(&app, vcx, id) == 12);

        std::fs::remove_file(&file).unwrap();
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_reload_from_disk(id, window, cx)
        });
        wait(&mut vcx, |vcx| {
            app.read_with(vcx, |app, _| {
                app.buffer(id).unwrap().conflict == Some(DiskConflict::Deleted)
            })
        });
        draw(&mut vcx);

        let view = app.read_with(&vcx, |app, _| app.active_media().unwrap().downgrade());
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        draw(&mut vcx);
        assert!(view.upgrade().is_none(), "nothing holds the picture");
        assert!(!file.exists(), "closing does not bring it back");
    }

    #[gpui::test]
    fn a_picture_comes_back_after_a_restart(cx: &mut TestAppContext) {
        let (_dir, file) = fixture("shot.png", &png(8));
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let state = TabEditor {
            files: vec![file.clone()],
            active: 0,
            visible: true,
            split: None,
        };
        let tab = app.read_with(&vcx, |app, _| app.tabs[0].tree_id.get());
        vcx.update(|_, cx| editor_session::put(cx, tab, state.clone()));
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor.restored.remove(&tab);
            app.editor_restore_active(window, cx);
        });
        wait(&mut vcx, |vcx| {
            app.read_with(vcx, |app, _| app.active_media().is_some())
        });
        app.update(&mut vcx, |app, cx| app.editor_record_sessions(cx));
        let recorded = vcx.update(|_, cx| editor_session::get(cx, tab)).unwrap();
        assert_eq!(recorded, state);
    }
}
