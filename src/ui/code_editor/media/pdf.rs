//! PDFs in a media buffer: every page in one scroll, drawn by a thread of the
//! document's own.
//!
//! The UI thread never parses or renders. Its worker is asked for one page at
//! a time — whichever is most wanted then — so there is no queue of pages that
//! have since scrolled away. hayro warns that a hostile file can hang it: a
//! thread cannot be killed, so one that overruns is left to itself and its
//! content is never given another (see [`STUCK`]).

use std::collections::{BTreeMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, KeyDownEvent, Pixels, Point, RenderImage, Task, Window, div, img, px,
};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::hayro_syntax::page::Page;
use hayro::{PixmapSettings, RenderCache, RenderSettings, vello_cpu};

use super::{Info, MAX_TEXTURE_SIDE, Media, MediaView, Opened, State, enforce_budget};
use crate::ui::editor_text;
use crate::ui::i18n::{L10nKey, t};

/// The largest PDF read, and only under its own extension.
pub(in crate::ui::code_editor) const MAX_PDF_BYTES: u64 = 128 * 1024 * 1024;

/// Where the header has to start, as other readers allow.
const HEADER_WINDOW: usize = 1024;
const MAGIC: &[u8] = b"%PDF-";

/// The space around and between pages.
const GAP: f32 = 8.;
/// At 100% a point is what it is in a browser: 1/72 inch on a 96 dpi screen.
const PX_PER_POINT: f32 = 96. / 72.;
/// Fit width stops here, so a narrow page is not blown up across a wide pane.
const MAX_FIT: f32 = 2.;
const MAX_ZOOM: f32 = 8.;
const MIN_ZOOM: f32 = 0.1;
/// Past this a page's texture stops growing and is scaled up instead.
const MAX_PAGE_PIXELS: f32 = 16_000_000.;
/// How long opening, or drawing one page, may take.
const TIMEOUT: Duration = Duration::from_secs(15);
/// How long the zoom or pane width has to hold still before pages are redrawn.
const SETTLE: Duration = Duration::from_millis(150);
/// What an arrow key scrolls.
const LINE: f32 = 40.;

/// Each page's size in points, upright.
type Sizes = Arc<Vec<(f32, f32)>>;
/// Tells one content from another without keeping it.
type Print = (u64, usize);

/// Content that overran, with its page sizes if it got as far as having them.
/// App-wide and for good: closing and reopening a file must not start a second
/// thread beside the one still stuck on it.
static STUCK: Mutex<Vec<(Print, Sizes)>> = Mutex::new(Vec::new());

fn fingerprint(bytes: &[u8]) -> Print {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    (hasher.finish(), bytes.len())
}

fn mark_stuck(print: Print, sizes: Sizes) {
    log::warn!("editor: a PDF took too long and will not be drawn again");
    STUCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((print, sizes));
}

pub(super) fn has_pdf_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// By content. A header further in than the first byte is also what source code
/// that merely mentions one looks like, so there the file must be named a PDF
/// or not be text.
fn is_pdf(path: &Path, bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(HEADER_WINDOW + MAGIC.len() - 1)];
    let Some(at) = head.windows(MAGIC.len()).position(|w| w == MAGIC) else {
        return false;
    };
    at == 0 || has_pdf_extension(path) || editor_text::decode(bytes).is_none()
}

/// Whether the file ends the way a finished PDF does. hayro repairs what it
/// can, so without this a file still being written would replace the whole
/// document with its first few pages.
pub(super) fn is_complete(bytes: &[u8]) -> bool {
    let tail = &bytes[bytes.len().saturating_sub(HEADER_WINDOW)..];
    tail.windows(5).any(|w| w == b"%%EOF")
}

/// The PDF in `bytes`, or the bytes back: not one, damaged, or locked with a
/// password. Without `decode` it is not parsed. Runs on the host's thread.
pub(super) fn read(path: &Path, bytes: Vec<u8>, decode: bool) -> Result<Opened, Vec<u8>> {
    if !is_pdf(path, &bytes) {
        return Err(bytes);
    }
    let info = Info {
        width: 0,
        height: 0,
        file_len: bytes.len() as u64,
        pdf: true,
    };
    if !decode {
        return Ok(Opened { info, media: None });
    }
    let data = Arc::new(bytes);
    match Document::open(data.clone()) {
        Some(document) => Ok(Opened {
            info,
            media: Some(Media::Pdf(document)),
        }),
        None => Err(Arc::unwrap_or_clone(data)),
    }
}

/// One page to draw, at this many pixels.
struct Job {
    page: usize,
    size: (u32, u32),
    /// Set by the worker, so the watchdog need not ask the document, which may
    /// be gone by then.
    done: Arc<AtomicBool>,
}

struct Reply {
    page: usize,
    size: (u32, u32),
    /// `None` when drawing it panicked.
    image: Option<Arc<RenderImage>>,
}

struct Tile {
    image: Arc<RenderImage>,
    /// What was asked for; zero for one left over from before a reload.
    size: (u32, u32),
}

impl Tile {
    fn bytes(&self) -> u64 {
        self.image.as_bytes(0).map_or(0, |b| b.len() as u64)
    }
}

/// A parsed PDF: the way to its worker, and the pages drawn so far. Dropping it
/// closes the channel the worker waits on, which ends the thread.
pub(in crate::ui::code_editor) struct Document {
    print: Print,
    file_len: u64,
    sizes: Sizes,
    /// `None` once the worker is stuck or gone.
    jobs: Option<mpsc::Sender<Job>>,
    replies: smol::channel::Receiver<Reply>,
    tiles: BTreeMap<usize, Tile>,
    failed: HashSet<usize>,
    busy: bool,
    listen: Option<Task<()>>,
    #[cfg(test)]
    worker: std::sync::Weak<()>,
}

impl Document {
    fn open(data: Arc<Vec<u8>>) -> Option<Self> {
        let print = fingerprint(&data);
        let file_len = data.len() as u64;
        let (jobs, job_queue) = mpsc::channel();
        let (reply, replies) = smol::channel::unbounded();
        let mut document = Self {
            print,
            file_len,
            sizes: Sizes::default(),
            jobs: None,
            replies,
            tiles: BTreeMap::new(),
            failed: HashSet::new(),
            busy: false,
            listen: None,
            #[cfg(test)]
            worker: Default::default(),
        };
        let stuck = STUCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(p, _)| *p == print)
            .map(|(_, sizes)| sizes.clone());
        if let Some(sizes) = stuck {
            document.sizes = sizes;
            return (!document.sizes.is_empty()).then_some(document);
        }
        let (opened, sizes) = mpsc::channel();
        #[cfg(test)]
        let token = {
            let token = Arc::new(());
            document.worker = Arc::downgrade(&token);
            token
        };
        std::thread::Builder::new()
            .name("tty7-pdf".into())
            .spawn(move || {
                #[cfg(test)]
                let _alive = token;
                work(print, data, opened, job_queue, reply);
            })
            .ok()?;
        match sizes.recv_timeout(TIMEOUT) {
            Ok(sizes) => document.sizes = sizes,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                mark_stuck(print, Sizes::default());
                return None;
            }
            // Would not parse: the worker hung up without sizes.
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
        document.jobs = Some(jobs);
        Some(document)
    }

    /// The file and its textures, for the budget.
    pub(super) fn held_bytes(&self) -> u64 {
        self.file_len + self.tiles.values().map(Tile::bytes).sum::<u64>()
    }

    pub(super) fn drop_textures(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        for tile in std::mem::take(&mut self.tiles).into_values() {
            cx.drop_image(tile.image, window.as_deref_mut());
        }
    }

    /// Keeps the replaced document's pages up, as stale ones, until this one
    /// has drawn its own — a rebuild should not blink.
    pub(super) fn inherit(&mut self, old: &mut Document) {
        let kept = old.tiles.split_off(&self.sizes.len());
        self.tiles = std::mem::replace(&mut old.tiles, kept);
        for tile in self.tiles.values_mut() {
            tile.size = (0, 0);
        }
    }
}

/// The worker: parses, says how large the pages are, then draws what it is
/// asked for until the document is dropped.
fn work(
    _print: Print,
    data: Arc<Vec<u8>>,
    opened: mpsc::Sender<Sizes>,
    jobs: mpsc::Receiver<Job>,
    replies: smol::channel::Sender<Reply>,
) {
    let parsed = catch_unwind(AssertUnwindSafe(|| {
        let pdf = Pdf::new(data).ok()?;
        let sizes: Vec<(f32, f32)> = pdf.pages().iter().map(Page::render_dimensions).collect();
        (!sizes.is_empty()).then_some((pdf, sizes))
    }));
    let Ok(Some((pdf, sizes))) = parsed else {
        return;
    };
    if opened.send(Arc::new(sizes)).is_err() {
        return;
    }
    let mut cache = RenderCache::new();
    while let Ok(job) = jobs.recv() {
        let drawn = catch_unwind(AssertUnwindSafe(|| {
            #[cfg(test)]
            tests::inject(_print, job.page);
            draw(&pdf.pages()[job.page], &cache, job.size)
        }));
        let image = drawn.unwrap_or_else(|_| {
            log::warn!("editor: drawing a PDF page panicked");
            // Whatever it was in the middle of is not to be trusted.
            cache = RenderCache::new();
            None
        });
        job.done.store(true, Ordering::SeqCst);
        let reply = Reply {
            page: job.page,
            size: job.size,
            image,
        };
        if replies.try_send(reply).is_err() {
            break;
        }
    }
}

fn draw<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    (width, height): (u32, u32),
) -> Option<Arc<RenderImage>> {
    let (w, h) = page.render_dimensions();
    let pixmap = hayro::render(
        page,
        cache,
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            // hayro rounds the size down; the half keeps it at what was asked.
            x_scale: (width as f32 + 0.5) / w,
            y_scale: (height as f32 + 0.5) / h,
            bg_color: vello_cpu::color::palette::css::WHITE,
        },
    );
    let mut bytes = pixmap.data_as_u8_slice().to_vec();
    // gpui wants BGRA.
    for pixel in bytes.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(pixmap.width().into(), pixmap.height().into(), bytes)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Where the reader is in a PDF. Kept beside the document rather than in it, so
/// it outlasts an eviction or a reload.
#[derive(Default)]
pub(super) struct View {
    sizes: Sizes,
    /// The page at the top of the pane, and how far down it in page heights.
    /// `None` is the very top.
    at: Option<(usize, f32)>,
    /// Running while the zoom is still changing.
    settle: Option<Task<()>>,
}

/// The pages stacked at one scale, in pane pixels from the top of the first
/// gap.
struct Layout {
    scale: f32,
    pane: (f32, f32),
    tops: Vec<f32>,
    sizes: Vec<(f32, f32)>,
    width: f32,
    height: f32,
}

impl Layout {
    fn new(points: &[(f32, f32)], pane: (f32, f32), zoom: Option<f32>) -> Self {
        let widest = points.iter().map(|p| p.0).fold(1., f32::max);
        let scale = zoom.unwrap_or_else(|| {
            let room = pane.0 - 2. * GAP;
            if room > 0. {
                (room / (widest * PX_PER_POINT)).min(MAX_FIT)
            } else {
                1.
            }
        });
        let k = scale * PX_PER_POINT;
        let sizes: Vec<(f32, f32)> = points.iter().map(|(w, h)| (w * k, h * k)).collect();
        let mut height = GAP;
        let tops = sizes
            .iter()
            .map(|(_, h)| {
                let top = height;
                height += h + GAP;
                top
            })
            .collect();
        Self {
            scale,
            pane,
            tops,
            width: widest * k + 2. * GAP,
            height,
            sizes,
        }
    }

    fn max_y(&self) -> f32 {
        (self.height - self.pane.1).max(0.)
    }

    fn point_of(&self, (page, frac): (usize, f32)) -> f32 {
        let page = page.min(self.tops.len() - 1);
        self.tops[page] + frac * self.sizes[page].1
    }

    fn locate(&self, y: f32) -> (usize, f32) {
        let page = self
            .tops
            .partition_point(|top| top - GAP <= y)
            .saturating_sub(1);
        (page, (y - self.tops[page]) / self.sizes[page].1)
    }

    fn y(&self, at: Option<(usize, f32)>) -> f32 {
        at.map_or(0., |at| self.point_of(at).clamp(0., self.max_y()))
    }

    fn visible(&self, y: f32) -> Range<usize> {
        let first = self.locate(y).0;
        let first = first + usize::from(self.tops[first] + self.sizes[first].1 <= y);
        let end = self.tops.partition_point(|top| *top < y + self.pane.1);
        first..end.max(first)
    }

    /// What to have drawn, most wanted first: the pages in view, then one
    /// either side.
    fn wanted(&self, y: f32) -> Vec<usize> {
        let visible = self.visible(y);
        let after = (visible.end < self.tops.len()).then_some(visible.end);
        let before = visible.start.checked_sub(1);
        visible.chain(after).chain(before).collect()
    }

    /// The page the status bar names: the first that shows at least half of
    /// what it could, or the last once scrolled to the end.
    fn current(&self, y: f32) -> usize {
        if y > 0. && y >= self.max_y() {
            return self.tops.len() - 1;
        }
        let mut visible = self.visible(y);
        let first = visible.start;
        visible
            .find(|&i| {
                let (top, h) = (self.tops[i], self.sizes[i].1);
                let shown = (top + h).min(y + self.pane.1) - top.max(y);
                shown >= h.min(self.pane.1) / 2.
            })
            .unwrap_or(first.min(self.tops.len() - 1))
    }

    fn hold_x(&self, pan: f32) -> f32 {
        let reach = ((self.width - self.pane.0) / 2.).max(0.);
        pan.clamp(-reach, reach)
    }

    /// The texture a page wants on a screen with `factor` pixels to the point.
    fn texture(&self, page: usize, factor: f32) -> (u32, u32) {
        let (w, h) = (self.sizes[page].0 * factor, self.sizes[page].1 * factor);
        let shrink = (MAX_PAGE_PIXELS / (w * h))
            .sqrt()
            .min(MAX_TEXTURE_SIDE as f32 / w.max(h))
            .min(1.);
        (((w * shrink) as u32).max(1), ((h * shrink) as u32).max(1))
    }
}

impl MediaView {
    /// The pages as they lie now, with how far down and across the pane is.
    fn layout(&self) -> Option<(Layout, f32, f32)> {
        let view = self.pdf.as_ref().filter(|v| !v.sizes.is_empty())?;
        let pane = (
            f32::from(self.bounds.size.width),
            f32::from(self.bounds.size.height),
        );
        let layout = Layout::new(&view.sizes, pane, self.zoom);
        let y = layout.y(view.at);
        let x = layout.hold_x(f32::from(self.pan.x));
        Some((layout, y, x))
    }

    pub(super) fn pdf_scale(&self) -> f32 {
        self.layout()
            .map_or(self.zoom.unwrap_or(1.), |(l, ..)| l.scale)
    }

    /// Takes a newly parsed document: notes its pages and listens for what its worker draws.
    pub(super) fn pdf_adopt(&mut self, document: &mut Document, cx: &mut Context<Self>) {
        let Some(view) = &mut self.pdf else {
            return;
        };
        // The position is only held to the page count where it is used, so a
        // file caught short does not lose the reader's place for good.
        view.sizes = document.sizes.clone();
        let replies = document.replies.clone();
        document.listen = Some(cx.spawn(async move |this, cx| {
            while let Ok(reply) = replies.recv().await {
                if this.update(cx, |view, cx| view.land(reply, cx)).is_err() {
                    break;
                }
                cx.update(|cx| enforce_budget(None, cx));
            }
        }));
    }

    fn document(&mut self) -> Option<&mut Document> {
        match &mut self.state {
            State::Loaded(Media::Pdf(document)) => Some(document),
            _ => None,
        }
    }

    fn land(&mut self, reply: Reply, cx: &mut Context<Self>) {
        let Some(document) = self.document() else {
            return;
        };
        document.busy = false;
        let old = match reply.image {
            Some(image) => document.tiles.insert(
                reply.page,
                Tile {
                    image,
                    size: reply.size,
                },
            ),
            None => {
                document.failed.insert(reply.page);
                document.tiles.remove(&reply.page)
            }
        };
        if let Some(old) = old {
            cx.drop_image(old.image, None);
        }
        cx.notify();
    }

    fn stuck(&mut self, print: Print, page: usize, cx: &mut Context<Self>) {
        let Some(document) = self.document().filter(|d| d.print == print) else {
            return;
        };
        document.jobs = None;
        // So the message shows where the page was, not an old drawing of it.
        if let Some(tile) = document.tiles.remove(&page) {
            cx.drop_image(tile.image, None);
        }
        cx.notify();
    }

    /// Asks the worker, when it is idle, for the most wanted page that is
    /// missing or drawn at another size.
    fn pump(&mut self, factor: f32, cx: &mut Context<Self>) {
        let Some((layout, y, _)) = self.layout() else {
            return;
        };
        if layout.pane.0 <= 0. || layout.pane.1 <= 0. {
            return;
        }
        let settling = self.pdf.as_ref().is_some_and(|v| v.settle.is_some());
        let Some(document) = self.document() else {
            return;
        };
        if document.busy {
            return;
        }
        let next = layout.wanted(y).into_iter().find_map(|page| {
            if document.failed.contains(&page) {
                return None;
            }
            let size = layout.texture(page, factor);
            let due = match document.tiles.get(&page) {
                Some(tile) => tile.size != size && !settling,
                None => true,
            };
            due.then_some((page, size))
        });
        let (Some((page, size)), Some(jobs)) = (next, &document.jobs) else {
            return;
        };
        let done = Arc::new(AtomicBool::new(false));
        let job = Job {
            page,
            size,
            done: done.clone(),
        };
        if jobs.send(job).is_err() {
            document.jobs = None;
            return;
        }
        document.busy = true;
        let (print, sizes) = (document.print, document.sizes.clone());
        // Detached: it has to fire even if the document is let go meanwhile.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TIMEOUT).await;
            if !done.load(Ordering::SeqCst) {
                mark_stuck(print, sizes);
                let _ = this.update(cx, |view, cx| view.stuck(print, page, cx));
            }
        })
        .detach();
    }

    /// The zoom or the pane changed: hold redraws until it stops changing, and
    /// stretch what there is meanwhile.
    pub(super) fn pdf_settle(&mut self, cx: &mut Context<Self>) {
        if self.document().is_none_or(|d| d.tiles.is_empty()) {
            return;
        }
        let Some(view) = &mut self.pdf else {
            return;
        };
        view.settle = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(view) = &mut this.pdf {
                    view.settle = None;
                    cx.notify();
                }
            });
        }));
    }

    pub(super) fn pdf_stop_settling(&mut self) {
        if let Some(view) = &mut self.pdf {
            view.settle = None;
        }
    }

    /// Zooms to `scale`, keeping what is under `anchor` (from the pane's
    /// centre) where it is.
    pub(super) fn pdf_zoom_to(
        &mut self,
        scale: f32,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some((was, y, x)) = self.layout() else {
            return;
        };
        let fit = Layout::new(&self.pdf.as_ref().expect("laid out").sizes, was.pane, None);
        let scale = scale.clamp(fit.scale.min(MIN_ZOOM), MAX_ZOOM);
        let (ax, ay) = (f32::from(anchor.x), f32::from(anchor.y));
        let down = was.pane.1 / 2. + ay;
        let at = was.locate(y + down);
        self.zoom = Some(scale);
        self.pan.x = px(ax - (ax - x) * scale / was.scale);
        if let Some((now, ..)) = self.layout() {
            self.scroll_to(&now, now.point_of(at) - down);
            self.pan.x = px(now.hold_x(f32::from(self.pan.x)));
        }
        self.pdf_settle(cx);
        cx.notify();
    }

    pub(super) fn pdf_zoom_fit(&mut self, cx: &mut Context<Self>) {
        self.zoom = None;
        self.pan = Point::default();
        self.pdf_settle(cx);
        cx.notify();
    }

    fn scroll_to(&mut self, layout: &Layout, y: f32) {
        if let Some(view) = &mut self.pdf {
            view.at = Some(layout.locate(y.clamp(0., layout.max_y())));
        }
    }

    /// Moves the pages by `delta`, as a drag does: down and right are positive.
    pub(super) fn pdf_move(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        let Some((layout, y, x)) = self.layout() else {
            return;
        };
        // A sideways drag leaves the vertical position exactly as it was.
        if delta.y != px(0.) {
            self.scroll_to(&layout, y - f32::from(delta.y));
        }
        self.pan.x = px(layout.hold_x(x + f32::from(delta.x)));
        cx.notify();
    }

    /// The page in view and how many there are, both from one. `None` until the
    /// document has been parsed.
    pub(in crate::ui::code_editor) fn page_position(&self) -> Option<(usize, usize)> {
        let (layout, y, _) = self.layout()?;
        Some((layout.current(y) + 1, layout.tops.len()))
    }

    pub(in crate::ui::code_editor) fn go_to_page(&mut self, page: usize, cx: &mut Context<Self>) {
        let Some((layout, ..)) = self.layout() else {
            return;
        };
        let page = page.clamp(1, layout.tops.len()) - 1;
        self.scroll_to(&layout, layout.tops[page] - GAP);
        cx.notify();
    }

    pub(super) fn pdf_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // A chord belongs to the app.
        if self.pdf.is_none() || event.keystroke.modifiers.modified() {
            return;
        }
        let Some((layout, y, x)) = self.layout() else {
            return;
        };
        let screen = layout.pane.1 * 0.9;
        let (to_y, to_x) = match event.keystroke.key.as_str() {
            "pageup" => (y - screen, x),
            "pagedown" => (y + screen, x),
            "home" => (0., x),
            "end" => (layout.max_y(), x),
            "up" => (y - LINE, x),
            "down" => (y + LINE, x),
            "left" => (y, x + LINE),
            "right" => (y, x - LINE),
            _ => return,
        };
        cx.stop_propagation();
        self.scroll_to(&layout, to_y);
        self.pan.x = px(layout.hold_x(to_x));
        cx.notify();
    }

    /// Lets go of drawn pages nobody needs until `excess` bytes are freed,
    /// farthest first. What is in view, and a page either side, stays.
    pub(super) fn pdf_trim(
        &mut self,
        excess: u64,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let (wanted, here) = self
            .layout()
            .map_or_else(Default::default, |(l, y, _)| (l.wanted(y), l.current(y)));
        let Some(document) = self.document() else {
            return 0;
        };
        let mut spare: Vec<usize> = document
            .tiles
            .keys()
            .copied()
            .filter(|page| !wanted.contains(page))
            .collect();
        spare.sort_by_key(|page| std::cmp::Reverse(page.abs_diff(here)));
        let mut freed = 0;
        let mut gone = Vec::new();
        for page in spare {
            if freed >= excess {
                break;
            }
            if let Some(tile) = document.tiles.remove(&page) {
                freed += tile.bytes();
                gone.push(tile.image);
            }
        }
        for image in gone {
            cx.drop_image(image, window.as_deref_mut());
        }
        freed
    }

    /// The pages in view, and a request for whatever they are still missing.
    pub(super) fn render_pages(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.pump(window.scale_factor(), cx);
        let Some((layout, y, x)) = self.layout() else {
            return Vec::new();
        };
        let Some(document) = self.document() else {
            return Vec::new();
        };
        layout
            .visible(y)
            .map(|page| {
                let (w, h) = layout.sizes[page];
                let sheet = div()
                    .absolute()
                    .left(px((layout.pane.0 - w) / 2. + x))
                    .top(px(layout.tops[page] - y))
                    .w(px(w))
                    .h(px(h))
                    .bg(gpui::white());
                let message = |key| {
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        // On the white page, whatever the theme.
                        .text_color(gpui::rgb(0x606060))
                        .child(t(key))
                };
                match document.tiles.get(&page) {
                    Some(tile) => sheet.child(img(tile.image.clone()).size_full()),
                    None if document.failed.contains(&page) => {
                        sheet.child(message(L10nKey::EditorPdfPageFailed))
                    }
                    None if document.jobs.is_none() => {
                        sheet.child(message(L10nKey::EditorPdfPageSlow))
                    }
                    None => sheet,
                }
                .into_any_element()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::super::PictureCache;
    use super::super::gpui_tests::{fixture, never_written, open, png, view_of};
    use super::*;
    use crate::ui::app::Tty7App;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::code_editor::tests::{settle, test_real_dir, wait};
    use crate::ui::editor_session::{self, TabEditor};

    /// What a test wants to go wrong when a page is drawn.
    enum Fault {
        Panic,
        /// Sleeps until the flag is raised, as a runaway page would forever.
        Hang(Arc<AtomicBool>),
    }

    static FAULTS: Mutex<Vec<(Print, usize, Fault)>> = Mutex::new(Vec::new());

    pub(super) fn inject(print: Print, page: usize) {
        let release = {
            let faults = FAULTS.lock().unwrap_or_else(PoisonError::into_inner);
            match faults.iter().find(|f| f.0 == print && f.1 == page) {
                Some((.., Fault::Panic)) => None,
                Some((.., Fault::Hang(release))) => Some(release.clone()),
                None => return,
            }
        };
        match release {
            None => panic!("injected page panic"),
            Some(release) => {
                while !release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn fault(bytes: &[u8], page: usize, fault: Fault) {
        FAULTS
            .lock()
            .unwrap()
            .push((fingerprint(bytes), page, fault));
    }

    struct Sheet {
        width: u32,
        height: u32,
        rotate: u32,
        content: &'static str,
    }

    fn sheet(width: u32, height: u32) -> Sheet {
        Sheet {
            width,
            height,
            rotate: 0,
            content: "",
        }
    }

    /// A PDF of `sheets`, with `trailer` added to its trailer dictionary.
    fn assemble(sheets: &[Sheet], trailer: &str) -> Vec<u8> {
        let kids: String = (0..sheets.len())
            .map(|i| format!("{} 0 R ", 3 + 2 * i))
            .collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", sheets.len()),
        ];
        for (i, s) in sheets.iter().enumerate() {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Rotate {} \
                 /Resources << >> /Contents {} 0 R >>",
                s.width,
                s.height,
                s.rotate,
                4 + 2 * i
            ));
            objects.push(format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                s.content.len(),
                s.content
            ));
        }
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
        }
        let xref = out.len();
        let size = objects.len() + 1;
        out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
        for offset in offsets {
            out.extend(format!("{offset:010} 00000 n \n").bytes());
        }
        out.extend(
            format!("trailer\n<< /Size {size} /Root 1 0 R {trailer}>>\nstartxref\n{xref}\n%%EOF\n")
                .bytes(),
        );
        out
    }

    fn pdf(sheets: &[Sheet]) -> Vec<u8> {
        assemble(sheets, "")
    }

    /// `n` pages far taller than any pane, so one is in view at a time.
    fn tall(n: usize, width: u32) -> Vec<u8> {
        pdf(&(0..n).map(|_| sheet(width, width * 6)).collect::<Vec<_>>())
    }

    fn locked() -> Vec<u8> {
        let (key, id) = ("ab".repeat(32), "cd".repeat(16));
        assemble(
            &[sheet(10, 10)],
            &format!(
                "/Encrypt << /Filter /Standard /V 1 /R 2 /O <{key}> /U <{key}> /P -4 >> \
                 /ID [<{id}> <{id}>] "
            ),
        )
    }

    fn parsed(name: &str, bytes: Vec<u8>) -> Result<Opened, Vec<u8>> {
        super::super::read_file(Path::new(name), bytes, true)
    }

    fn drawn(view: &Entity<MediaView>, vcx: &mut VisualTestContext) -> Vec<usize> {
        view.read_with(vcx, |v, _| match &v.state {
            State::Loaded(Media::Pdf(d)) => d.tiles.keys().copied().collect(),
            _ => Vec::new(),
        })
    }

    fn worker(view: &Entity<MediaView>, vcx: &mut VisualTestContext) -> std::sync::Weak<()> {
        view.read_with(vcx, |v, _| match &v.state {
            State::Loaded(Media::Pdf(d)) => d.worker.clone(),
            _ => panic!("no document"),
        })
    }

    fn page(view: &Entity<MediaView>, vcx: &mut VisualTestContext) -> String {
        view.read_with(vcx, |v, _| v.readout().0.to_string())
    }

    /// Draws frames until `done`.
    fn until(vcx: &mut VisualTestContext, done: impl Fn(&mut VisualTestContext) -> bool) {
        wait(vcx, |vcx| {
            settle(vcx);
            done(vcx)
        });
    }

    fn start(
        cx: &mut TestAppContext,
        bytes: &[u8],
    ) -> (
        tempfile::TempDir,
        PathBuf,
        Entity<Tty7App>,
        VisualTestContext,
        Entity<MediaView>,
    ) {
        let (dir, file) = fixture("doc.pdf", bytes);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        open(&app, &mut vcx, &file);
        let view = view_of(&app, &mut vcx);
        until(&mut vcx, |vcx| drawn(&view, vcx).contains(&0));
        (dir, file, app, vcx, view)
    }

    #[test]
    fn a_pdf_is_known_by_its_content_and_only_parsed_when_asked() {
        let bytes = pdf(&[sheet(10, 10)]);
        for name in ["a.pdf", "a.bin", "a.png"] {
            let probed = super::super::read_file(Path::new(name), bytes.clone(), false)
                .ok()
                .unwrap();
            assert!(probed.info.pdf && probed.media.is_none(), "{name}");
        }
        let mut preamble = b"\0\x01junk\n".to_vec();
        preamble.extend(&bytes);
        assert!(parsed("a.bin", preamble).is_ok());
        for text in [
            "just some notes saved as x.pdf\n",
            "const MAGIC: &[u8] = b\"%PDF-\";\n",
        ] {
            assert!(parsed("magic.rs", text.into()).is_err(), "{text}");
        }
        assert!(parsed("x.pdf", b"just some notes\n".to_vec()).is_err());
    }

    #[test]
    fn a_damaged_or_locked_pdf_is_not_opened_as_text() {
        for bytes in [b"%PDF-1.7\nand then nothing".to_vec(), locked()] {
            let (_dir, file) = fixture("broken.pdf", &bytes);
            let host = tty7_core::host::local::LocalHost::new();
            let loaded = crate::ui::code_editor::load_file(&*host, file, true);
            assert!(matches!(
                loaded,
                Err(crate::ui::code_editor::EditorOpenError::NotText(_))
            ));
        }
    }

    #[test]
    fn only_a_file_with_an_end_marker_counts_as_finished() {
        let bytes = pdf(&[sheet(10, 10)]);
        assert!(is_complete(&bytes));
        assert!(!is_complete(&bytes[..bytes.len() - 10]));
    }

    #[test]
    fn a_pdf_name_earns_the_larger_read_limit() {
        let limit = |name: &str| super::super::read_limit(Path::new(name));
        assert_eq!(limit("a.PDF"), Some(MAX_PDF_BYTES));
        assert_eq!(limit("a.png"), Some(super::super::MAX_MEDIA_BYTES));
        assert_eq!(limit("a.txt"), None);
    }

    #[test]
    fn pages_of_mixed_sizes_and_rotations_stack_by_their_upright_size() {
        let mut turned = sheet(200, 300);
        turned.rotate = 90;
        let bytes = pdf(&[sheet(200, 300), turned, sheet(100, 100)]);
        let Some(Media::Pdf(document)) = parsed("a.pdf", bytes).ok().unwrap().media else {
            panic!("not a PDF");
        };
        assert_eq!(*document.sizes, [(200., 300.), (300., 200.), (100., 100.)]);

        // Fit width goes by the widest page: 400 px for its 400 px.
        let layout = Layout::new(&document.sizes, (416., 400.), None);
        assert_eq!(layout.scale, 1.);
        assert_eq!(layout.tops[0], GAP);
        let second = GAP + 400. + GAP;
        assert!((layout.tops[1] - second).abs() < 0.01);
        assert_eq!(layout.visible(0.), 0..1);
        assert_eq!(layout.wanted(0.), [0, 1]);
        assert_eq!(layout.visible(second), 1..3);
        assert_eq!(layout.wanted(second), [1, 2, 0]);
        assert_eq!(layout.current(second - GAP), 1);
        assert_eq!(layout.current(layout.max_y()), 2);
        let (at, frac) = layout.locate(second + 10.);
        assert!((layout.point_of((at, frac)) - second - 10.).abs() < 0.01);
    }

    #[test]
    fn fit_width_never_passes_200_percent_and_a_huge_texture_is_capped() {
        let layout = Layout::new(&[(100., 100.)], (2000., 500.), None);
        assert_eq!(layout.scale, MAX_FIT);
        let layout = Layout::new(&[(1000., 1000.)], (800., 800.), Some(8.));
        let (w, h) = layout.texture(0, 2.);
        assert!(w as f32 * h as f32 <= MAX_PAGE_PIXELS && w > 3900);
        let layout = Layout::new(&[(10., 10_000.)], (800., 800.), Some(8.));
        assert!(layout.texture(0, 1.).1 <= MAX_TEXTURE_SIDE);
    }

    #[test]
    fn a_coloured_box_lands_where_the_page_puts_it_in_bgra() {
        // Red, in the top left quarter; PDF counts up from the bottom.
        let mut box_page = sheet(40, 20);
        box_page.content = "1 0 0 rg 0 10 20 10 re f";
        let parsed = Pdf::new(Arc::new(pdf(&[box_page]))).unwrap();
        let cache = RenderCache::new();
        let image = draw(&parsed.pages()[0], &cache, (80, 40)).unwrap();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (80, 40));
        let pixels = image.as_bytes(0).unwrap();
        let at = |x: usize, y: usize| pixels[(y * 80 + x) * 4..][..4].to_vec();
        assert_eq!(at(10, 5), [0, 0, 255, 255]);
        assert_eq!(at(60, 5), [255, 255, 255, 255]);
        assert_eq!(at(10, 30), [255, 255, 255, 255]);
    }

    #[gpui::test]
    fn no_save_command_ever_writes_a_pdf(cx: &mut TestAppContext) {
        never_written(cx, "paper.pdf", pdf(&[sheet(10, 10)]));
    }

    #[gpui::test]
    fn pages_are_counted_jumped_to_and_keyed_through(cx: &mut TestAppContext) {
        let (_dir, _file, app, mut vcx, view) = start(cx, &tall(5, 101));
        assert_eq!(page(&view, &mut vcx), "1 / 5");
        // Only what is in view and its neighbour.
        until(&mut vcx, |vcx| drawn(&view, vcx) == [0, 1]);

        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_go_to_page(window, cx);
            let input = app.editor.bar.as_ref().unwrap().input.clone();
            input.update(cx, |input, cx| input.set_value("3", window, cx));
            app.editor_submit_bar(window, cx);
        });
        settle(&mut vcx);
        assert_eq!(page(&view, &mut vcx), "3 / 5");
        assert!(app.read_with(&vcx, |app, _| app.editor.bar.is_none()));
        until(&mut vcx, |vcx| {
            [1, 2, 3].iter().all(|p| drawn(&view, vcx).contains(p))
        });

        // The bar handed the keyboard back to the pages.
        vcx.simulate_keystrokes("end");
        assert_eq!(page(&view, &mut vcx), "5 / 5");
        vcx.simulate_keystrokes("home");
        assert_eq!(page(&view, &mut vcx), "1 / 5");
        vcx.simulate_keystrokes("pagedown down");
        let moved = view.read_with(&vcx, |v, _| v.layout().unwrap().1);
        assert!(moved > 0.);
        vcx.simulate_keystrokes("pageup up");
        assert_eq!(view.read_with(&vcx, |v, _| v.layout().unwrap().1), 0.);
    }

    #[gpui::test]
    fn zoom_keeps_the_place_and_redraws_once_it_holds_still(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view) = start(cx, &tall(3, 102));
        view.update(&mut vcx, |v, cx| v.go_to_page(2, cx));
        until(&mut vcx, |vcx| drawn(&view, vcx).contains(&1));
        let width = |vcx: &mut VisualTestContext| {
            view.read_with(vcx, |v, _| match &v.state {
                State::Loaded(Media::Pdf(d)) => d.tiles[&1].size.0,
                _ => 0,
            })
        };
        let (before, fitted) = (width(&mut vcx), view.read_with(&vcx, |v, _| v.scale()));

        view.update(&mut vcx, |v, cx| v.zoom_in(cx));
        view.update(&mut vcx, |v, cx| v.zoom_in(cx));
        settle(&mut vcx);
        assert_eq!(width(&mut vcx), before, "still changing: stretched");
        assert_eq!(page(&view, &mut vcx), "2 / 3");

        vcx.executor().advance_clock(SETTLE);
        until(&mut vcx, |vcx| width(vcx) > before);
        view.update(&mut vcx, |v, cx| v.zoom_fit(cx));
        assert_eq!(view.read_with(&vcx, |v, _| v.scale()), fitted);
        assert_eq!(page(&view, &mut vcx), "2 / 3");
    }

    #[gpui::test]
    fn a_rebuilt_pdf_keeps_the_place_and_a_truncated_one_the_old_pages(cx: &mut TestAppContext) {
        let (_dir, file, app, mut vcx, view) = start(cx, &tall(4, 103));
        view.update(&mut vcx, |v, cx| v.go_to_page(3, cx));
        until(&mut vcx, |vcx| drawn(&view, vcx).contains(&2));
        let id = app.read_with(&vcx, |app, _| app.active_buffer().unwrap().id());
        let reload = |vcx: &mut VisualTestContext| {
            app.update_in(vcx, |app, window, cx| {
                app.editor_reload_from_disk(id, window, cx)
            });
        };
        let pages =
            |vcx: &mut VisualTestContext| view.read_with(vcx, |v, _| v.page_position().unwrap());
        let old = worker(&view, &mut vcx);

        let rebuilt = tall(5, 104);
        std::fs::write(&file, &rebuilt[..rebuilt.len() * 2 / 3]).unwrap();
        reload(&mut vcx);
        for _ in 0..20 {
            settle(&mut vcx);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pages(&mut vcx), (3, 4), "the old document stays");
        assert!(old.upgrade().is_some());

        std::fs::write(&file, &rebuilt).unwrap();
        reload(&mut vcx);
        until(&mut vcx, |vcx| pages(vcx) == (3, 5));
        until(&mut vcx, |_| old.upgrade().is_none());

        std::fs::write(&file, tall(2, 105)).unwrap();
        reload(&mut vcx);
        until(&mut vcx, |vcx| pages(vcx) == (2, 2));
    }

    #[gpui::test]
    fn a_page_that_panics_says_so_and_the_rest_are_drawn(cx: &mut TestAppContext) {
        let bytes = tall(3, 106);
        fault(&bytes, 0, Fault::Panic);
        let (_dir, file) = fixture("doc.pdf", &bytes);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        open(&app, &mut vcx, &file);
        let view = view_of(&app, &mut vcx);
        until(&mut vcx, |vcx| drawn(&view, vcx) == [1]);
        view.read_with(&vcx, |v, _| {
            let State::Loaded(Media::Pdf(d)) = &v.state else {
                panic!("no document");
            };
            assert!(d.failed.contains(&0) && d.jobs.is_some());
        });
    }

    #[gpui::test]
    fn a_page_that_hangs_is_given_up_on_and_never_tried_again(cx: &mut TestAppContext) {
        let bytes = tall(3, 107);
        let release = Arc::new(AtomicBool::new(false));
        fault(&bytes, 0, Fault::Hang(release.clone()));
        let (_dir, file) = fixture("doc.pdf", &bytes);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        open(&app, &mut vcx, &file);
        settle(&mut vcx);
        let view = view_of(&app, &mut vcx);
        let stuck = worker(&view, &mut vcx);

        vcx.executor().advance_clock(TIMEOUT);
        settle(&mut vcx);
        let idle = |v: &MediaView| match &v.state {
            State::Loaded(Media::Pdf(d)) => d.jobs.is_none(),
            _ => false,
        };
        assert!(view.read_with(&vcx, |v, _| idle(v)));
        view.update(&mut vcx, |v, cx| v.zoom_in(cx));
        settle(&mut vcx);
        assert_eq!(page(&view, &mut vcx), "1 / 3");

        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        settle(&mut vcx);
        open(&app, &mut vcx, &file);
        let again = view_of(&app, &mut vcx);
        assert!(again.read_with(&vcx, |v, _| idle(v)));
        assert!(
            worker(&again, &mut vcx).upgrade().is_none(),
            "no second thread"
        );

        release.store(true, Ordering::SeqCst);
        until(&mut vcx, |_| stuck.upgrade().is_none());
    }

    #[gpui::test]
    fn the_worker_ends_when_the_file_is_closed(cx: &mut TestAppContext) {
        let (_dir, _file, app, mut vcx, view) = start(cx, &tall(2, 108));
        let alive = worker(&view, &mut vcx);
        assert!(alive.upgrade().is_some());
        drop(view);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        until(&mut vcx, |_| alive.upgrade().is_none());
    }

    #[gpui::test]
    fn over_the_budget_far_pages_go_first_and_hidden_documents_after(cx: &mut TestAppContext) {
        let (_dir, _file, app, mut vcx, view) = start(cx, &tall(5, 109));
        view.update(&mut vcx, |v, cx| v.go_to_page(5, cx));
        until(&mut vcx, |vcx| {
            [0, 3, 4].iter().all(|p| drawn(&view, vcx).contains(p))
        });

        vcx.update(|_, cx| cx.default_global::<PictureCache>().budget = 0);
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_media_opened(window, cx)
        });
        assert_eq!(drawn(&view, &mut vcx), [3, 4], "what is in view stays");

        // Something else in front: now the whole document goes.
        let alive = worker(&view, &mut vcx);
        let (_other_dir, other) = fixture("shot.png", &png(8));
        open(&app, &mut vcx, &other);
        until(&mut vcx, |_| alive.upgrade().is_none());
        assert!(view.read_with(&vcx, |v, _| v.held_bytes().is_none()));

        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_activate(0, window, cx)
        });
        until(&mut vcx, |vcx| drawn(&view, vcx).contains(&4));
        assert_eq!(page(&view, &mut vcx), "5 / 5", "the place is kept");
    }

    #[gpui::test]
    fn a_restore_parses_only_the_pdf_in_front(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = test_real_dir(dir.path());
        let files: Vec<PathBuf> = ["a.pdf", "b.pdf", "c.pdf"]
            .iter()
            .map(|name| root.join(name))
            .collect();
        std::fs::write(&files[0], &tall(1, 110)).unwrap();
        std::fs::write(&files[1], &tall(1, 111)).unwrap();
        std::fs::write(&files[2], b"%PDF-1.7\nand then nothing").unwrap();
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let state = TabEditor {
            files,
            active: 1,
            visible: true,
            split: None,
        };
        let tab = app.read_with(&vcx, |app, _| app.tabs[0].tree_id.get());
        vcx.update(|_, cx| editor_session::put(cx, tab, state));
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor.restored.remove(&tab);
            app.editor_restore_active(window, cx);
        });
        until(&mut vcx, |vcx| {
            app.read_with(vcx, |app, cx| {
                app.active_media()
                    .is_some_and(|v| v.read(cx).held_bytes().is_some())
            })
        });
        let views: Vec<Entity<MediaView>> = app.read_with(&vcx, |app, _| {
            app.tab_code()
                .unwrap()
                .files
                .iter()
                .map(|id| app.buffer(*id).unwrap().media.clone().unwrap())
                .collect()
        });
        let held: Vec<bool> = views
            .iter()
            .map(|v| v.read_with(&vcx, |v, _| v.held_bytes().is_some()))
            .collect();
        assert_eq!(held, [false, true, false]);

        // The damaged one says so when shown.
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_activate(2, window, cx)
        });
        until(&mut vcx, |vcx| {
            views[2].read_with(vcx, |v, _| matches!(v.state, State::Failed))
        });
    }
}
