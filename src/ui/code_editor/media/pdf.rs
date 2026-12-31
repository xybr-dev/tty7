//! PDFs in a media buffer: every page in one scroll, drawn by a thread of the
//! document's own.
//!
//! The UI thread never parses or renders. Its worker is asked for one page at
//! a time — whichever is most wanted then — so there is no queue of pages that
//! have since scrolled away. hayro warns that a hostile file can hang it: a
//! thread cannot be killed, so one that overruns is left to itself and its
//! content gets no other meanwhile (see [`STUCK`]).

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, KeyDownEvent, Pixels, Point, RenderImage, Size, Task, Window, div,
    img, point, px, size,
};
use gpui_component::ActiveTheme as _;
use gpui_component::scroll::{Scrollbar, ScrollbarHandle};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::hayro_syntax::page::Page;
use hayro::{PixmapSettings, RenderCache, RenderSettings, vello_cpu};

use super::{
    Info, Kind, MAX_TEXTURE_SIDE, MIN_ZOOM, Media, MediaView, Mode, Opened, Sniffed, State,
    enforce_budget,
};
use crate::ui::code_editor::Fingerprint;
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
/// Past this a page's texture stops growing and is scaled up instead.
const MAX_PAGE_PIXELS: f32 = 16_000_000.;
/// How long opening, or drawing one page, may take.
const TIMEOUT: Duration = Duration::from_secs(15);
/// How long the zoom or pane width has to hold still before pages are redrawn.
const SETTLE: Duration = Duration::from_millis(150);
/// What an arrow key scrolls.
const LINE: f32 = 40.;

/// How many stuck threads one run of the app may leave behind.
const MAX_ABANDONED: usize = 4;
/// hayro's glyph cache only grows, so it is thrown away this often.
const CACHE_PAGES: usize = 64;

/// Each page's size in points, upright.
type Sizes = Arc<Vec<(f32, f32)>>;
/// Content that overran, with its page sizes if it got as far as having them.
/// App-wide, and for as long as the thread is at it: closing and reopening a
/// file must not start a second one beside it. One that was only slow, on a
/// machine short of memory say, takes its entry back when it ends.
static STUCK: Mutex<Vec<(Fingerprint, Sizes)>> = Mutex::new(Vec::new());

/// Notes that a worker overran, unless `done` says it just made it. Asked under
/// the lock, so an entry cannot be added after the worker took its own back.
fn mark_stuck(print: Fingerprint, sizes: Sizes, done: impl Fn() -> bool) -> bool {
    let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
    if done() {
        return false;
    }
    log::warn!("editor: a PDF took too long and is given up on");
    stuck.push((print, sizes));
    true
}

/// Held by a worker's thread, to clear its entry in [`STUCK`] when it ends.
struct Unstick(Fingerprint);

impl Drop for Unstick {
    fn drop(&mut self) {
        STUCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(print, _)| *print != self.0);
    }
}

pub(super) fn has_pdf_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// By content. A header behind anything but a byte order mark or blank space
/// is also what source code that merely mentions one looks like, so there the
/// file must be named a PDF or not be text.
fn is_pdf(path: &Path, bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(HEADER_WINDOW + MAGIC.len() - 1)];
    let Some(at) = head.windows(MAGIC.len()).position(|w| w == MAGIC) else {
        return false;
    };
    let before = &head[..at];
    let before = before.strip_prefix(b"\xef\xbb\xbf").unwrap_or(before);
    before.iter().all(u8::is_ascii_whitespace)
        || has_pdf_extension(path)
        || editor_text::decode(bytes).is_none()
}

/// Whether the file ends the way a finished PDF does: nothing of a PDF after
/// its last end marker, though junk may follow. hayro repairs what it can, so
/// without this a file still being written — or appended to — would replace the
/// whole document with part of the new one.
pub(super) fn is_complete(bytes: &[u8]) -> bool {
    const END: &[u8] = b"%%EOF";
    let Some(at) = bytes.windows(END.len()).rposition(|w| w == END) else {
        return false;
    };
    let after = &bytes[at + END.len()..];
    ![&b" obj"[..], b"xref", b"stream"]
        .iter()
        .any(|mark| after.windows(mark.len()).any(|w| w == *mark))
}

/// The PDF in `bytes`, if it is one. Without `decode` it is not parsed.
pub(super) fn read(path: &Path, bytes: Vec<u8>, decode: bool) -> Sniffed {
    if !is_pdf(path, &bytes) {
        return Sniffed::Other(bytes);
    }
    let info = Info {
        width: 0,
        height: 0,
        file_len: bytes.len() as u64,
        kind: Kind::Pdf,
    };
    if !decode {
        return Sniffed::Media(Opened { info, media: None });
    }
    match Document::open(Arc::new(bytes)) {
        Some(document) => Sniffed::Media(Opened {
            info,
            media: Some(Media::Pdf(document)),
        }),
        None => Sniffed::Unreadable,
    }
}

/// One page to draw, at this many pixels.
struct Job {
    page: usize,
    size: (u32, u32),
    /// Device pixels to a point, which is what the glyph cache is keyed by.
    scale: f32,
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
    print: Fingerprint,
    file_len: u64,
    sizes: Sizes,
    /// `None` once the worker is stuck or gone.
    jobs: Option<mpsc::Sender<Job>>,
    replies: smol::channel::Receiver<Reply>,
    tiles: BTreeMap<usize, Tile>,
    failed: HashSet<usize>,
    /// The flag of the job in flight, which also tells its watchdog from any
    /// other's.
    busy: Option<Arc<AtomicBool>>,
    /// Running while the zoom is still changing.
    settle: Option<Task<()>>,
    listen: Option<Task<()>>,
    #[cfg(test)]
    worker: std::sync::Weak<()>,
}

impl Document {
    /// A document with no worker yet.
    fn new(print: Fingerprint, sizes: Sizes, replies: smol::channel::Receiver<Reply>) -> Self {
        Self {
            print,
            file_len: 0,
            sizes,
            jobs: None,
            replies,
            tiles: BTreeMap::new(),
            failed: HashSet::new(),
            busy: None,
            settle: None,
            listen: None,
            #[cfg(test)]
            worker: Default::default(),
        }
    }

    fn open(data: Arc<Vec<u8>>) -> Option<Self> {
        // Tests leave more threads hanging than any one run of the app may.
        let limit = if cfg!(test) {
            usize::MAX
        } else {
            MAX_ABANDONED
        };
        Self::open_within(data, limit)
    }

    /// Parses `data` on a new worker, unless that content is known to stick or
    /// `limit` threads are stuck already: then there is a document to show the
    /// message in, without a thread. `None` for what will not parse.
    fn open_within(data: Arc<Vec<u8>>, limit: usize) -> Option<Self> {
        let print = Fingerprint::of_bytes(&data);
        {
            let stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
            let unable = |sizes| Self::new(print, sizes, smol::channel::unbounded().1);
            if let Some((_, sizes)) = stuck.iter().find(|(p, _)| *p == print) {
                return (!sizes.is_empty()).then(|| unable(sizes.clone()));
            }
            if stuck.len() >= limit {
                return Some(unable(Sizes::default()));
            }
        }
        let file_len = data.len() as u64;
        let (jobs, job_queue) = mpsc::channel();
        let (reply, replies) = smol::channel::unbounded();
        let mut document = Self::new(print, Sizes::default(), replies);
        document.file_len = file_len;
        let (opened, sizes) = mpsc::channel();
        #[cfg(test)]
        let token = {
            let token = Arc::new(());
            document.worker = Arc::downgrade(&token);
            token
        };
        let thread = std::thread::Builder::new()
            .name("tty7-pdf".into())
            .spawn(move || {
                #[cfg(test)]
                let _alive = token;
                let _unstick = Unstick(print);
                work(print, data, opened, job_queue, reply);
            })
            .ok()?;
        match sizes.recv_timeout(TIMEOUT) {
            Ok(sizes) => document.sizes = sizes,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                mark_stuck(print, Sizes::default(), || thread.is_finished());
                return None;
            }
            // Would not parse: the worker hung up without sizes.
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
        document.jobs = Some(jobs);
        Some(document)
    }

    /// Whether there is not so much as a page to show.
    pub(super) fn is_blank(&self) -> bool {
        self.sizes.is_empty()
    }

    /// No more pages will be drawn, so none from before a reload may stay up
    /// posing as this file's.
    fn give_up(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        self.jobs = None;
        self.busy = None;
        self.settle = None;
        self.tiles.retain(|_, tile| {
            let stale = tile.size == (0, 0);
            if stale {
                cx.drop_image(tile.image.clone(), window.as_deref_mut());
            }
            !stale
        });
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
        if self.jobs.is_none() {
            return;
        }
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
    _print: Fingerprint,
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
    let (mut scale, mut drawn_with_it) = (0., 0);
    while let Ok(job) = jobs.recv() {
        if cache_is_spent(scale, job.scale, drawn_with_it) {
            cache = RenderCache::new();
            (scale, drawn_with_it) = (job.scale, 0);
        }
        drawn_with_it += 1;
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

fn cache_is_spent(scale: f32, next: f32, drawn: usize) -> bool {
    scale != next || drawn >= CACHE_PAGES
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
    /// How far the pages' centre is from the pane's.
    pan_x: f32,
    bar: Bar,
}

/// The scrollbar's end of the pages, which are laid out here and not in a
/// `ScrollHandle`: where they are, and where a drag asked for. The bar runs
/// from a mouse handler, so the next render does the moving.
#[derive(Clone, Default)]
struct Bar(Rc<Cell<Scrolled>>);

#[derive(Clone, Copy, Default)]
struct Scrolled {
    offset: Point<Pixels>,
    content: Size<Pixels>,
    asked: bool,
}

impl ScrollbarHandle for Bar {
    fn offset(&self) -> Point<Pixels> {
        self.0.get().offset
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        self.0.set(Scrolled {
            offset,
            asked: true,
            ..self.0.get()
        });
    }

    fn content_size(&self) -> Size<Pixels> {
        self.0.get().content
    }
}

impl View {
    /// Back to the middle, sideways.
    pub(super) fn centre(&mut self) {
        self.pan_x = 0.;
    }
}

/// The scale at which the median page fills a pane `width` wide, so that one
/// landscape page does not shrink all the portrait ones. Wider pages overflow.
fn fit_scale(points: &[(f32, f32)], width: f32) -> f32 {
    let room = width - 2. * GAP;
    if room <= 0. || points.is_empty() {
        return 1.;
    }
    let mut widths: Vec<f32> = points.iter().map(|p| p.0).collect();
    let middle = (widths.len() - 1) / 2;
    let (_, median, _) = widths.select_nth_unstable_by(middle, f32::total_cmp);
    (room / (*median * PX_PER_POINT)).min(MAX_FIT)
}

/// `at`, moved within a pane at `origin` to the nearest whole device pixel.
fn snap(origin: f32, at: f32, factor: f32) -> f32 {
    ((origin + at) * factor).round() / factor - origin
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
        let scale = zoom.unwrap_or_else(|| fit_scale(points, pane.0));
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

    /// How far the pages can go to either side.
    fn reach(&self) -> f32 {
        ((self.width - self.pane.0) / 2.).max(0.)
    }

    fn hold_x(&self, pan: f32) -> f32 {
        pan.clamp(-self.reach(), self.reach())
    }

    /// Where a page goes in the pane, as left, top, width and height. A
    /// texture drawn for exactly this size lands pixel for pixel: anything
    /// else would have it resampled, and the text soft.
    fn rect(
        &self,
        page: usize,
        (x, y): (f32, f32),
        origin: (f32, f32),
        factor: f32,
        drawn: Option<(u32, u32)>,
    ) -> (f32, f32, f32, f32) {
        let (w, h) = self.sizes[page];
        let (left, top) = ((self.pane.0 - w) / 2. + x, self.tops[page] - y);
        let exact = ((w * factor) as u32, (h * factor) as u32);
        match drawn.filter(|size| *size == exact) {
            Some((width, height)) => (
                snap(origin.0, left, factor),
                snap(origin.1, top, factor),
                width as f32 / factor,
                height as f32 / factor,
            ),
            None => (left, top, w, h),
        }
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
        let Mode::Pdf(view) = &self.mode else {
            return None;
        };
        if view.sizes.is_empty() {
            return None;
        }
        let pane = (
            f32::from(self.bounds.size.width),
            f32::from(self.bounds.size.height),
        );
        let layout = Layout::new(&view.sizes, pane, self.zoom);
        let y = layout.y(view.at);
        let x = layout.hold_x(view.pan_x);
        Some((layout, y, x))
    }

    pub(super) fn pdf_scale(&self) -> f32 {
        self.layout()
            .map_or(self.zoom.unwrap_or(1.), |(l, ..)| l.scale)
    }

    /// Takes a newly parsed document: notes its pages and listens for what its worker draws.
    pub(super) fn pdf_adopt(&mut self, document: &mut Document, cx: &mut Context<Self>) {
        let Mode::Pdf(view) = &mut self.mode else {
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
        document.busy = None;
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

    /// The job flagged `done` overran. Only the document still waiting on it
    /// is affected: the same bytes read again have a worker of their own.
    fn stuck(&mut self, done: &Arc<AtomicBool>, page: usize, cx: &mut Context<Self>) {
        let waiting = |d: &&mut Document| d.busy.as_ref().is_some_and(|b| Arc::ptr_eq(b, done));
        let Some(document) = self.document().filter(waiting) else {
            return;
        };
        document.give_up(None, cx);
        // So the message shows where the page was, not an old drawing of it.
        if let Some(tile) = document.tiles.remove(&page) {
            cx.drop_image(tile.image, None);
        }
        cx.notify();
    }

    /// Asks the worker, when it is idle, for the most wanted page that is
    /// missing or drawn at another size.
    fn pump(&mut self, layout: &Layout, y: f32, window: &mut Window, cx: &mut Context<Self>) {
        if layout.pane.0 <= 0. || layout.pane.1 <= 0. {
            return;
        }
        let factor = window.scale_factor();
        let Some(document) = self.document() else {
            return;
        };
        if document.busy.is_some() {
            return;
        }
        let settling = document.settle.is_some();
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
            scale: layout.scale * factor,
            done: done.clone(),
        };
        if jobs.send(job).is_err() {
            document.give_up(Some(window), cx);
            return;
        }
        document.busy = Some(done.clone());
        let (print, sizes) = (document.print, document.sizes.clone());
        // Detached: it has to fire even if the document is let go meanwhile.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TIMEOUT).await;
            if mark_stuck(print, sizes, || done.load(Ordering::SeqCst)) {
                let _ = this.update(cx, |view, cx| view.stuck(&done, page, cx));
            }
        })
        .detach();
    }

    /// The zoom or the pane changed: hold redraws until it stops changing, and
    /// stretch what there is meanwhile.
    pub(super) fn pdf_settle(&mut self, cx: &mut Context<Self>) {
        let Some(document) = self.document().filter(|d| !d.tiles.is_empty()) else {
            return;
        };
        document.settle = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(document) = this.document() {
                    document.settle = None;
                    cx.notify();
                }
            });
        }));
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
        let Mode::Pdf(view) = &self.mode else {
            return;
        };
        let floor = fit_scale(&view.sizes, was.pane.0).min(MIN_ZOOM);
        let scale = scale.clamp(floor, MAX_ZOOM);
        let (ax, ay) = (f32::from(anchor.x), f32::from(anchor.y));
        let down = was.pane.1 / 2. + ay;
        let at = was.locate(y + down);
        self.zoom = Some(scale);
        self.pan_to(ax - (ax - x) * scale / was.scale);
        if let Some((now, _, x)) = self.layout() {
            self.scroll_to(&now, now.point_of(at) - down);
            self.pan_to(x);
        }
        self.pdf_settle(cx);
        cx.notify();
    }

    fn pan_to(&mut self, x: f32) {
        if let Mode::Pdf(view) = &mut self.mode {
            view.pan_x = x;
        }
    }

    fn scroll_to(&mut self, layout: &Layout, y: f32) {
        if let Mode::Pdf(view) = &mut self.mode {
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
        self.pan_to(layout.hold_x(x + f32::from(delta.x)));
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
        // Sideways too, or a narrow page could be left off screen.
        self.pan_to(0.);
        cx.notify();
    }

    pub(super) fn pdf_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // A chord belongs to the app.
        if event.keystroke.modifiers.modified() {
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
        self.pan_to(layout.hold_x(to_x));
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
        for page in spare {
            if freed >= excess {
                break;
            }
            if let Some(tile) = document.tiles.remove(&page) {
                freed += tile.bytes();
                cx.drop_image(tile.image, window.as_deref_mut());
            }
        }
        freed
    }

    /// The scrollbars, after moving the pages to where a drag of one asked.
    pub(super) fn pdf_scrollbar(&mut self, cx: &mut Context<Self>) -> Option<Scrollbar> {
        let Mode::Pdf(view) = &self.mode else {
            return None;
        };
        let bar = view.bar.clone();
        let (layout, ..) = self.layout()?;
        let Scrolled { offset, asked, .. } = bar.0.get();
        if asked {
            self.scroll_to(&layout, -f32::from(offset.y));
            self.pan_to(layout.hold_x(layout.reach() + f32::from(offset.x)));
            // The status bar was drawn before this and has the old page.
            let view = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = view.update(cx, |_, cx| cx.notify());
            });
        }
        let (layout, y, x) = self.layout()?;
        bar.0.set(Scrolled {
            offset: point(px(x - layout.reach()), px(-y)),
            content: size(px(layout.width), px(layout.height)),
            asked: false,
        });
        Some(Scrollbar::new(&bar).id("editor-pdf-scrollbar"))
    }

    /// The pages in view, and a request for whatever they are still missing.
    pub(super) fn render_pages(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some((layout, y, x)) = self.layout() else {
            return Vec::new();
        };
        self.pump(&layout, y, window, cx);
        let factor = window.scale_factor();
        let origin = (
            f32::from(self.bounds.origin.x),
            f32::from(self.bounds.origin.y),
        );
        let border = cx.theme().border;
        let Some(document) = self.document() else {
            return Vec::new();
        };
        layout
            .visible(y)
            .map(|page| {
                let tile = document.tiles.get(&page);
                let (left, top, w, h) =
                    layout.rect(page, (x, y), origin, factor, tile.map(|t| t.size));
                let sheet = div()
                    .absolute()
                    .left(px(left))
                    .top(px(top))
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
                match tile {
                    Some(tile) => sheet.child(img(tile.image.clone()).size_full()),
                    None if document.failed.contains(&page) => {
                        sheet.child(message(L10nKey::EditorPdfPageFailed))
                    }
                    None if document.jobs.is_none() => {
                        sheet.child(message(L10nKey::EditorPdfPageSlow))
                    }
                    None => sheet,
                }
                // Around the page rather than on it, which would shrink the
                // texture: a light theme's pane is nearly white too.
                .child(
                    div()
                        .absolute()
                        .left(px(-1.))
                        .top(px(-1.))
                        .w(px(w + 2.))
                        .h(px(h + 2.))
                        .border_1()
                        .border_color(border),
                )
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
    use super::super::gpui_tests::{fixture, never_written, open, png, restore, view_of};
    use super::*;
    use crate::ui::app::Tty7App;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::code_editor::tests::{settle, test_real_dir, wait};
    use crate::ui::editor_session::TabEditor;

    /// What a test wants to go wrong when a page is drawn.
    enum Fault {
        Panic,
        /// Sleeps until the flag is raised, as a runaway page would forever.
        Hang(Arc<AtomicBool>),
    }

    static FAULTS: Mutex<Vec<(Fingerprint, usize, Fault)>> = Mutex::new(Vec::new());

    /// Each fault fires once, so the same bytes read again draw normally.
    pub(super) fn inject(print: Fingerprint, page: usize) {
        let fault = {
            let mut faults = FAULTS.lock().unwrap_or_else(PoisonError::into_inner);
            match faults.iter().position(|f| f.0 == print && f.1 == page) {
                Some(at) => faults.remove(at).2,
                None => return,
            }
        };
        match fault {
            Fault::Panic => panic!("injected page panic"),
            Fault::Hang(release) => {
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
            .push((Fingerprint::of_bytes(bytes), page, fault));
    }

    /// Hangs that page until the flag it gives is raised.
    fn hang(bytes: &[u8], page: usize) -> Arc<AtomicBool> {
        let release = Arc::new(AtomicBool::new(false));
        fault(bytes, page, Fault::Hang(release.clone()));
        release
    }

    struct Sheet {
        width: u32,
        height: u32,
        rotate: u32,
        content: String,
    }

    fn sheet(width: u32, height: u32) -> Sheet {
        Sheet {
            width,
            height,
            rotate: 0,
            content: String::new(),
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

    /// Like `tall`, with every page filled with one colour.
    fn painted(n: usize, width: u32, rgb: &str) -> Vec<u8> {
        let page = || Sheet {
            content: format!("{rgb} rg 0 0 {width} {} re f", width * 6),
            ..sheet(width, width * 6)
        };
        pdf(&(0..n).map(|_| page()).collect::<Vec<_>>())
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

    fn parsed(name: &str, bytes: Vec<u8>) -> Sniffed {
        super::super::read_file(Path::new(name), bytes, true)
    }

    fn document(name: &str, bytes: Vec<u8>) -> Option<Document> {
        match parsed(name, bytes) {
            Sniffed::Media(Opened {
                media: Some(Media::Pdf(document)),
                ..
            }) => Some(document),
            _ => None,
        }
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

    type Opening = (
        tempfile::TempDir,
        PathBuf,
        Entity<Tty7App>,
        VisualTestContext,
        Entity<MediaView>,
    );

    /// A PDF just opened in a window, with nothing drawn yet to wait for.
    fn opening(cx: &mut TestAppContext, bytes: &[u8]) -> Opening {
        let (dir, file) = fixture("doc.pdf", bytes);
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        open(&app, &mut vcx, &file);
        let view = view_of(&app, &mut vcx);
        (dir, file, app, vcx, view)
    }

    /// The same, once the first page is up.
    fn start(cx: &mut TestAppContext, bytes: &[u8]) -> Opening {
        let (dir, file, app, mut vcx, view) = opening(cx, bytes);
        until(&mut vcx, |vcx| drawn(&view, vcx).contains(&0));
        (dir, file, app, vcx, view)
    }

    fn reload(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) {
        app.update_in(vcx, |app, window, cx| {
            let id = app.active_buffer().unwrap().id();
            app.editor_reload_from_disk(id, window, cx)
        });
    }

    fn idle(view: &Entity<MediaView>, vcx: &mut VisualTestContext) -> bool {
        view.read_with(vcx, |v, _| match &v.state {
            State::Loaded(Media::Pdf(d)) => d.jobs.is_none(),
            _ => false,
        })
    }

    /// The colour in the middle of a drawn page, as BGRA.
    fn colour(view: &Entity<MediaView>, vcx: &mut VisualTestContext, page: usize) -> Vec<u8> {
        view.read_with(vcx, |v, _| {
            let State::Loaded(Media::Pdf(d)) = &v.state else {
                return Vec::new();
            };
            d.tiles.get(&page).map_or_else(Vec::new, |tile| {
                let size = tile.image.size(0);
                let (w, h) = (size.width.0 as usize, size.height.0 as usize);
                tile.image.as_bytes(0).unwrap()[(h / 2 * w + w / 2) * 4..][..4].to_vec()
            })
        })
    }

    #[test]
    fn a_pdf_is_known_by_its_content_and_only_parsed_when_asked() {
        let bytes = pdf(&[sheet(10, 10)]);
        for name in ["a.pdf", "a.bin", "a.png"] {
            let Sniffed::Media(probed) =
                super::super::read_file(Path::new(name), bytes.clone(), false)
            else {
                panic!("{name}");
            };
            assert!(
                probed.info.kind == Kind::Pdf && probed.media.is_none(),
                "{name}"
            );
        }
        let mut preamble = b"\0\x01junk\n".to_vec();
        preamble.extend(&bytes);
        assert!(document("a.bin", preamble).is_some());
        for (name, text) in [
            ("x.pdf", "just some notes saved as x.pdf\n"),
            ("magic.rs", "const MAGIC: &[u8] = b\"%PDF-\";\n"),
        ] {
            assert!(
                matches!(parsed(name, text.into()), Sniffed::Other(_)),
                "{text}"
            );
        }
    }

    #[test]
    fn a_damaged_or_locked_pdf_is_not_opened_as_text() {
        for (name, bytes) in [
            ("broken.pdf", b"%PDF-1.7\nand then nothing".to_vec()),
            ("locked.pdf", locked()),
            (
                "bom.txt",
                b"\xef\xbb\xbf%PDF-1.7\nand then nothing".to_vec(),
            ),
            ("blank.txt", b"\r\n\n  %PDF-1.7\nand then nothing".to_vec()),
            (
                "junk.pdf",
                b"a mail header\n%PDF-1.7\nand then nothing".to_vec(),
            ),
        ] {
            let (_dir, file) = fixture(name, &bytes);
            let host = tty7_core::host::local::LocalHost::new();
            let loaded = crate::ui::code_editor::load_file(&*host, file, true);
            assert!(
                matches!(
                    loaded,
                    Err(crate::ui::code_editor::EditorOpenError::NotText(_))
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn only_a_file_with_nothing_after_its_end_marker_counts_as_finished() {
        let bytes = pdf(&[sheet(10, 10)]);
        assert!(is_complete(&bytes));
        assert!(!is_complete(&bytes[..bytes.len() - 10]));
        let with = |tail: &[u8]| [bytes.as_slice(), tail].concat();
        assert!(is_complete(&with(b"\r\n\n  ")));
        assert!(is_complete(&with(&[0; 4096])), "junk, however much");
        // An update appended to a finished file, caught part way.
        for update in [&b"4 0 obj\n<< >>"[..], b"xref\n0 1\n", b"<< >>\nstream\n"] {
            assert!(!is_complete(&with(update)));
        }
        assert!(is_complete(&with(
            b"4 0 obj\nendobj\nstartxref\n9\n%%EOF\n"
        )));
    }

    #[test]
    fn no_more_than_a_few_stuck_threads_are_ever_left_behind() {
        // With the allowance used up there is a document to say so, no thread.
        let data = Arc::new(tall(1, 120));
        let document = Document::open_within(data, 0).expect("something to show");
        assert!(document.is_blank() && document.jobs.is_none());
        assert!(document.worker.upgrade().is_none());
    }

    #[test]
    fn the_glyph_cache_goes_with_a_new_scale_or_after_enough_pages() {
        assert!(cache_is_spent(1., 2., 0));
        assert!(!cache_is_spent(2., 2., CACHE_PAGES - 1));
        assert!(cache_is_spent(2., 2., CACHE_PAGES));
    }

    #[test]
    fn fit_width_goes_by_the_median_page() {
        let portraits = [(300., 400.), (600., 300.), (300., 400.)];
        assert_eq!(fit_scale(&portraits, 416.), 1.);
        // Of two, the narrower.
        assert_eq!(fit_scale(&portraits[..2], 416.), 1.);
        // The wide page overflows and can be panned to its edge, no further.
        let layout = Layout::new(&portraits, (416., 400.), None);
        assert_eq!(layout.hold_x(500.), 200.);
    }

    #[test]
    fn a_page_drawn_to_size_lands_on_whole_device_pixels() {
        let layout = Layout::new(&[(301., 421.)], (500.3, 400.7), None);
        let origin = (10.4, 33.3);
        for factor in [1., 1.25, 1.5, 2.] {
            let size = layout.texture(0, factor);
            let (x, y, w, h) = layout.rect(0, (0.3, 7.7), origin, factor, Some(size));
            let whole = |v: f32| (v - v.round()).abs() < 1e-3;
            assert!(whole((origin.0 + x) * factor), "left at {factor}");
            assert!(whole((origin.1 + y) * factor), "top at {factor}");
            assert!(
                (w * factor - size.0 as f32).abs() < 1e-3,
                "width at {factor}"
            );
            assert!(
                (h * factor - size.1 as f32).abs() < 1e-3,
                "height at {factor}"
            );
            // A stale texture is stretched over the page's own size.
            let (.., w, h) = layout.rect(0, (0., 0.), origin, factor, Some((0, 0)));
            assert_eq!((w, h), layout.sizes[0]);
        }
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
        let mut turned = sheet(300, 450);
        turned.rotate = 90;
        let bytes = pdf(&[sheet(300, 450), turned, sheet(150, 150)]);
        let document = document("a.pdf", bytes).expect("a PDF");
        assert_eq!(*document.sizes, [(300., 450.), (450., 300.), (150., 150.)]);

        let layout = Layout::new(&document.sizes, (416., 600.), None);
        assert_eq!(layout.scale, 1.);
        assert_eq!(layout.tops[0], GAP);
        let second = GAP + 600. + GAP;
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
        box_page.content = "1 0 0 rg 0 10 20 10 re f".into();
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
            // The go-to-line command, which is what the shortcut runs.
            app.editor_go_to_line(window, cx);
            assert!(matches!(
                app.editor.bar.as_ref().unwrap().kind,
                crate::ui::code_editor::BarKind::GoToPage
            ));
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
    fn the_scrollbar_follows_the_pages_and_moves_them(cx: &mut TestAppContext) {
        let (_dir, _file, _app, mut vcx, view) = start(cx, &tall(5, 209));
        settle(&mut vcx);
        let bar = view.read_with(&vcx, |v, _| match &v.mode {
            Mode::Pdf(view) => view.bar.clone(),
            _ => panic!("not a PDF"),
        });
        let place = |vcx: &mut VisualTestContext| {
            view.read_with(vcx, |v, _| {
                let (layout, y, x) = v.layout().unwrap();
                (y, x, layout.max_y(), layout.reach())
            })
        };
        let (y, _, max_y, _) = place(&mut vcx);
        assert_eq!((y, bar.offset().y), (0., px(0.)));

        view.update(&mut vcx, |v, cx| v.go_to_page(3, cx));
        settle(&mut vcx);
        assert!((f32::from(bar.offset().y) + place(&mut vcx).0).abs() < 0.1);

        let drag = |vcx: &mut VisualTestContext, to: Point<Pixels>| {
            view.update(vcx, |_, cx| {
                bar.set_offset(to);
                cx.notify();
            });
            settle(vcx);
        };
        drag(&mut vcx, point(px(0.), px(-max_y)));
        assert_eq!(page(&view, &mut vcx), "5 / 5");
        assert!((place(&mut vcx).0 - max_y).abs() < 0.1);

        // Zoomed in it goes sideways too, from one edge to the other.
        view.update(&mut vcx, |v, cx| v.zoom_to(3., Point::default(), cx));
        settle(&mut vcx);
        let reach = place(&mut vcx).3;
        assert!(reach > 0.);
        let down = bar.offset().y;
        drag(&mut vcx, point(px(0.), down));
        assert!((place(&mut vcx).1 - reach).abs() < 0.1, "the left edge");
        drag(&mut vcx, point(px(-2. * reach), down));
        assert!((place(&mut vcx).1 + reach).abs() < 0.1, "the right edge");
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
        let red = painted(4, 103, "1 0 0");
        let (_dir, file, app, mut vcx, view) = start(cx, &red);
        view.update(&mut vcx, |v, cx| v.go_to_page(3, cx));
        until(&mut vcx, |vcx| drawn(&view, vcx).contains(&2));
        assert_eq!(colour(&view, &mut vcx, 2), [0, 0, 255, 255]);
        let pages =
            |vcx: &mut VisualTestContext| view.read_with(vcx, |v, _| v.page_position().unwrap());
        let old = worker(&view, &mut vcx);

        let rebuilt = painted(5, 104, "0 0 1");
        std::fs::write(&file, &rebuilt[..rebuilt.len() * 2 / 3]).unwrap();
        reload(&app, &mut vcx);
        for _ in 0..20 {
            settle(&mut vcx);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pages(&mut vcx), (3, 4), "the old document stays");
        assert!(old.upgrade().is_some());

        std::fs::write(&file, &rebuilt).unwrap();
        reload(&app, &mut vcx);
        until(&mut vcx, |vcx| pages(vcx) == (3, 5));
        until(&mut vcx, |vcx| colour(&view, vcx, 2) == [255, 0, 0, 255]);
        until(&mut vcx, |_| old.upgrade().is_none());

        std::fs::write(&file, tall(2, 105)).unwrap();
        reload(&app, &mut vcx);
        until(&mut vcx, |vcx| pages(vcx) == (2, 2));
    }

    #[gpui::test]
    fn a_page_that_panics_says_so_and_the_rest_are_drawn(cx: &mut TestAppContext) {
        let bytes = tall(3, 106);
        fault(&bytes, 0, Fault::Panic);
        let (_dir, _file, _app, mut vcx, view) = opening(cx, &bytes);
        until(&mut vcx, |vcx| drawn(&view, vcx) == [1]);
        view.read_with(&vcx, |v, _| {
            let State::Loaded(Media::Pdf(d)) = &v.state else {
                panic!("no document");
            };
            assert!(d.failed.contains(&0) && d.jobs.is_some());
        });
    }

    #[gpui::test]
    fn a_page_that_hangs_is_not_tried_again_until_its_thread_ends(cx: &mut TestAppContext) {
        let bytes = tall(3, 107);
        let release = hang(&bytes, 0);
        let (_dir, file, app, mut vcx, view) = opening(cx, &bytes);
        settle(&mut vcx);
        let stuck = worker(&view, &mut vcx);

        vcx.executor().advance_clock(TIMEOUT);
        settle(&mut vcx);
        assert!(idle(&view, &mut vcx));
        view.update(&mut vcx, |v, cx| v.zoom_in(cx));
        settle(&mut vcx);
        assert_eq!(page(&view, &mut vcx), "1 / 3");

        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        settle(&mut vcx);
        open(&app, &mut vcx, &file);
        let again = view_of(&app, &mut vcx);
        assert!(idle(&again, &mut vcx));
        assert!(
            worker(&again, &mut vcx).upgrade().is_none(),
            "no second thread"
        );

        // Only slow after all: once its thread has ended the file can be drawn.
        release.store(true, Ordering::SeqCst);
        until(&mut vcx, |_| stuck.upgrade().is_none());
        app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_file(0, window, cx)
        });
        settle(&mut vcx);
        open(&app, &mut vcx, &file);
        let recovered = view_of(&app, &mut vcx);
        until(&mut vcx, |vcx| drawn(&recovered, vcx).contains(&0));
    }

    #[gpui::test]
    fn an_old_watchdog_leaves_the_worker_that_replaced_its_own_alone(cx: &mut TestAppContext) {
        let bytes = tall(2, 121);
        let release = hang(&bytes, 0);
        let (_dir, _file, app, mut vcx, view) = opening(cx, &bytes);
        settle(&mut vcx);
        let old = worker(&view, &mut vcx);

        // The same bytes again: a new worker, which draws them.
        reload(&app, &mut vcx);
        // Until it is idle: a page still in flight would have a watchdog of its
        // own to overrun.
        until(&mut vcx, |vcx| drawn(&view, vcx) == [0, 1]);
        assert!(!worker(&view, &mut vcx).ptr_eq(&old));

        vcx.executor().advance_clock(TIMEOUT);
        settle(&mut vcx);
        assert!(!idle(&view, &mut vcx));
        assert!(drawn(&view, &mut vcx).contains(&0));

        release.store(true, Ordering::SeqCst);
        until(&mut vcx, |_| old.upgrade().is_none());
    }

    #[gpui::test]
    fn a_rebuild_that_hangs_shows_none_of_the_old_pages(cx: &mut TestAppContext) {
        let (_dir, file, app, mut vcx, view) = start(cx, &tall(3, 122));
        view.update(&mut vcx, |v, cx| v.go_to_page(3, cx));
        until(&mut vcx, |vcx| drawn(&view, vcx).contains(&2));
        view.update(&mut vcx, |v, cx| v.go_to_page(1, cx));
        settle(&mut vcx);
        let old = worker(&view, &mut vcx);

        let rebuilt = tall(3, 123);
        let release = hang(&rebuilt, 0);
        std::fs::write(&file, &rebuilt).unwrap();
        reload(&app, &mut vcx);
        until(&mut vcx, |vcx| !worker(&view, vcx).ptr_eq(&old));
        assert!(!drawn(&view, &mut vcx).is_empty(), "stale until redrawn");
        let new = worker(&view, &mut vcx);

        vcx.executor().advance_clock(TIMEOUT);
        settle(&mut vcx);
        assert!(idle(&view, &mut vcx));
        assert!(drawn(&view, &mut vcx).is_empty());

        release.store(true, Ordering::SeqCst);
        until(&mut vcx, |_| new.upgrade().is_none());
    }

    #[gpui::test]
    fn going_to_a_page_brings_it_back_to_the_middle(cx: &mut TestAppContext) {
        // One page far wider than the rest, so it overflows at fit width.
        let bytes = pdf(&[sheet(124, 700), sheet(1240, 700), sheet(124, 700)]);
        let (_dir, _file, _app, mut vcx, view) = start(cx, &bytes);
        let across =
            |vcx: &mut VisualTestContext| view.read_with(vcx, |v, _| v.layout().unwrap().2);
        view.update(&mut vcx, |v, cx| {
            v.pdf_move(gpui::point(px(300.), px(0.)), cx)
        });
        assert!(across(&mut vcx) > 0.);
        view.update(&mut vcx, |v, cx| v.go_to_page(3, cx));
        assert_eq!(across(&mut vcx), 0.);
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
        std::fs::write(&files[0], tall(1, 110)).unwrap();
        std::fs::write(&files[1], tall(1, 111)).unwrap();
        std::fs::write(&files[2], b"%PDF-1.7\nand then nothing").unwrap();
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let state = TabEditor {
            files,
            active: 1,
            visible: true,
            split: None,
            web: Vec::new(),
        };
        let (_, views) = restore(&app, &mut vcx, state);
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
