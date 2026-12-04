//! Bounded native raster demand. Metadata preparation and decoding are separate;
//! a replacement publishes its pixels and natural geometry together.
use exact_kernel::{Kernel, NodeType, PropId, ViewId};
use exact_raster::{
    Demand, Gate, PixelSize, Priority, RasterKey, RasterLease, Refusal, RequestId, RequestStatus,
    Stats, ViewKey, SESSION_BYTES, SUBSCRIPTIONS,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A non-template icon's file under the app's `assets/`, as on the web.
pub(crate) fn file_icon(source: &str) -> Option<&str> {
    let icon = exact_kernel::Icon::parse(source.strip_prefix("symbol:")?)?;
    (icon.path.is_empty() && !icon.svg.is_empty()).then_some(icon.svg)
}

/// What a node's picture is drawn from: an image's `src`, or a video's
/// `poster` (LLP 1042.001 D5); `None` for a node with no picture.
fn picture_source<'a>(node: &exact_kernel::NodeRef<'a>) -> Option<&'a str> {
    match node.node_type {
        NodeType::Image => Some(node.props.str(PropId::ImageSource).unwrap_or("")),
        NodeType::Video => node.props.str(PropId::Poster),
        _ => None,
    }
}

/// Symbols drawn from a path, without loading a picture.
pub(crate) fn is_symbol(source: &str) -> bool {
    source.starts_with("symbol:") && file_icon(source).is_none()
}

/// Not under `display: none`, itself or an ancestor: a picture there has no
/// box and nothing to show, so it is not decoded (LLP 1145 D5).
fn displayed(kernel: &Kernel, id: ViewId) -> bool {
    let mut at = Some(id);
    while let Some(node) = at.and_then(|id| kernel.node(id)) {
        if node.style.display == exact_kernel::Display::None {
            return false;
        }
        at = node.parent;
    }
    true
}

#[cfg(test)]
#[path = "image/allocation_tests.rs"]
mod allocation_tests;
#[cfg(test)]
pub(crate) use allocation_tests::measure_allocations;
#[path = "image/assets.rs"]
mod assets;
#[path = "image/bitmap.rs"]
mod bitmap;
#[path = "image/canvas.rs"]
mod canvas;
#[cfg(test)]
#[path = "image/control_tests.rs"]
mod control_tests;
#[path = "image/crop.rs"]
mod crop;
#[cfg(test)]
#[path = "image/decode_tests.rs"]
mod decode_tests;
#[cfg(test)]
#[path = "image/destination_tests.rs"]
mod destination_tests;
#[path = "image/journal.rs"]
mod journal;
#[path = "image/jpeg.rs"]
mod jpeg_decode;
use journal::{passing, refusal_text, RefusalJournal};
#[path = "image/order.rs"]
pub(crate) mod order;
#[path = "image/package.rs"]
mod package;
#[cfg(test)]
#[path = "image/priority_tests.rs"]
mod priority_tests;
#[path = "image/plan.rs"]
mod sizing;
use sizing::{
    drawn_pixels, plain_box, plan_shown, plan_view, resize_changes_view, shown_moved, view_fits,
    Parked, PARTS,
};
#[cfg(test)]
use sizing::{drawn_size, plan, resize_changes_decode};
pub(crate) mod sampling;
#[cfg(windows)]
#[path = "image/windows_bitmap.rs"]
mod windows_bitmap;
pub use package::{Ask as PackageAsk, PackageError};
#[path = "image/png.rs"]
mod png_decode;
#[path = "image/published.rs"]
mod published;
pub use published::PublishedImage;
pub(crate) use published::Publisher;
#[cfg(test)]
#[path = "image/region_tests.rs"]
mod region_tests;
#[path = "image/remote.rs"]
mod remote;
pub(crate) use remote::keep_on_disk;
#[path = "image/reveal.rs"]
pub(crate) mod reveal;
#[cfg(test)]
#[path = "image/reveal_tests.rs"]
mod reveal_tests;
#[path = "image/svg.rs"]
mod svg_picture;
#[cfg(test)]
#[path = "image/svg_tests.rs"]
mod svg_tests;
#[path = "image/waits.rs"]
mod waits;
#[path = "image/workers.rs"]
mod workers;
pub use assets::{AssetResolver, Assets};
pub use bitmap::Bitmap;
#[cfg(target_os = "android")]
#[path = "image/hardware.rs"]
mod hardware;
#[cfg(target_os = "android")]
pub use hardware::hardware_pictures;
#[cfg(target_os = "android")]
pub(crate) use jpeg_decode::platform_decoder;
use workers::{Backend, Prepared, SourceOwner, Want};

struct View {
    key: ViewKey,
    source: String,
    displayed_source: String,
    source_id: Option<Arc<SourceOwner>>,
    request: Option<(RequestId, PixelSize)>,
    requested_demand: Option<Demand>,
    accepted: Option<RequestId>,
    requested_for: (f32, f32),
    requested_box_pixels: (f32, f32),
    requested_fit: exact_kernel::ObjectFit,
    requested_rendering: exact_kernel::ImageRendering,
    requested_scale: f32,
    requested_device_scale: f32,
    lease: Option<RasterLease>,
    /// The content box in device pixels, and (`desired`) times the zooms
    /// above it; `scale` is the device's times those zooms.
    box_pixels: (f32, f32),
    desired: (f32, f32),
    scale: f32,
    /// Asked for: in the viewport, or mounted where a host asks pictures at
    /// mount (`EXACT_PICTURES_AT_MOUNT`).
    visible: bool,
    /// In the viewport itself: what a retry and a download's urgency go by.
    on_screen: bool,
    /// Viewport-order rank (`image::order`): smaller is closer / more urgent.
    rank: u32,
    refusal: Option<Refusal>,
    symbol_size: Option<f32>,
    /// How the box fits the picture, where it clips the picture to itself
    /// and is nothing but the picture (no padding, no border): the fit a
    /// part of the picture may be decoded for (`crop`).
    fit: Option<exact_kernel::ObjectFit>,
    /// How the box fits the picture, whatever the box: what an SVG picture
    /// is drawn for (`svg_picture::plan`).
    object_fit: exact_kernel::ObjectFit,
    rendering: exact_kernel::ImageRendering,
    /// The box changed size while it showed a part: from then on it gets the
    /// whole picture (a box that animates would ask for a part a frame).
    resized: bool,
    /// The request is for a part of the picture.
    part: bool,
    /// What shows of the box, as fractions of it, when not all of it does
    /// (`order::Placement::shown`).
    shown: Option<[f32; 4]>,
    /// The request is for the part that shows of a picture larger than it
    /// (`plan::plan_shown`, #3221): asked again as what shows moves.
    region: bool,
    /// Retries this showing has made or joined for a URL whose download
    /// failed in a way asking again may mend, and when it next asks
    /// ([`RETRY_AFTER`]): from nothing whenever it leaves the screen or its
    /// source changes.
    retries: usize,
    retry_at: Option<Instant>,
    /// Its source's `load` or `error` has been sent: once a source assignment
    /// (LLP 1011 §4). `errored`: an `error`, after which it is not asked again.
    settled: bool,
    errored: bool,
    /// Counts its source's assignments: an event waiting is for one of them.
    assignment: u64,
    /// The over-long source it was last given (its hash: the cap is what
    /// keeps the string out), whose `error` has gone.
    rejected: Option<u64>,
    /// This assignment's natural size went out, from its header or its pixels.
    size_reported: bool,
    /// Whether the kernel currently holds a non-None natural size for this
    /// view (survives source replacement until cleared or overwritten).
    kernel_sized: bool,
    /// Under `display: none`, itself or an ancestor: it has no box and
    /// nothing to show (LLP 1145 D5).
    displayed: bool,
    /// Under `display: none` with its header read: nothing is decoded until
    /// it shows, and its natural size and `load` went out from its header.
    no_destination: bool,
    /// This assignment failed for good and its picture and natural size were
    /// taken down (LLP 1145 D5).
    cleared: bool,
}
impl View {
    fn priority(&self) -> Priority {
        if self.on_screen {
            Priority::Visible
        } else {
            Priority::Overscan
        }
    }
    fn effective_rank(&self, urgent: bool) -> u32 {
        if urgent {
            order::RANK_FILLS_SCREEN
        } else {
            self.rank
        }
    }
    fn packed_order(&self, urgent: bool) -> u64 {
        order::pack(self.priority(), self.effective_rank(urgent))
    }
    /// This assignment's `load` (no `error`) or `error`, if neither has gone.
    fn settle(&mut self, id: ViewId, error: Option<String>) -> Option<LoadEvent> {
        // A failure for good ends the assignment even after its header's
        // `load` (LLP 1145 D5): it asks nothing more and its size goes.
        if error.is_some() {
            (self.errored, self.retry_at) = (true, None);
        }
        if std::mem::replace(&mut self.settled, true) {
            return None;
        }
        Some(LoadEvent {
            id,
            key: self.key.view,
            source: self.source.clone(),
            assignment: self.assignment,
            error,
        })
    }
}

fn source_limit(source: &str) -> usize {
    if source.starts_with("data:") {
        exact_raster::MAX_DATA_URL_BYTES
    } else {
        4096
    }
}

/// An over-long source's identity, which is kept instead of the string.
fn source_hash(source: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut hasher);
    hasher.finish()
}

/// A source's first picture has landed, or it failed for good: its view's
/// `load`, or its `error` with the reason, waiting for the presenter, which
/// sends it if the view is still that node (`key`, packed) with that source,
/// assigned that time.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LoadEvent {
    pub id: ViewId,
    pub key: u64,
    pub source: String,
    pub assignment: u64,
    pub error: Option<String>,
}

/// When a picture on screen whose download failed (the network, a timeout, a
/// 5xx) is asked for again, after each failure: six times a showing, about a
/// minute in all; once a showing has spent them, its `error` is sent and it
/// is not asked for again (a dead URL never polls).
#[cfg(not(test))]
pub(crate) const RETRY_AFTER: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];
/// (The same steps in milliseconds, for the tests.)
#[cfg(test)]
pub(crate) const RETRY_AFTER: [Duration; 6] = [
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
    Duration::from_millis(160),
    Duration::from_millis(300),
];

/// One generation's bounded live demand, sharing its budget with replacements.
pub struct Images {
    pub(crate) boot_visible_only: bool,
    assets: Arc<Assets>,
    backend: Arc<Backend>,
    generation: u64,
    pub(crate) publisher: Arc<Publisher>,
    canvas_generation: u64,
    canvas_reads: BTreeMap<String, canvas::Read>,
    pub(crate) canvas_answers: Vec<(String, Result<RasterLease, String>)>,
    views: BTreeMap<ViewId, View>,
    /// Shared immutable pictures. Removing a view never refunds another owner.
    pub bitmaps: BTreeMap<ViewId, Arc<Bitmap>>,
    /// Images presented outside the page, at their requested device-pixel side.
    pub(crate) status_sizes: BTreeMap<ViewId, u32>,
    /// Active top-bar badge picture nodes and their requested square pixel size and `object-fit`.
    pub(crate) bar_sizes: BTreeMap<ViewId, (u32, exact_kernel::ObjectFit)>,
    /// Current loaded views and NATURAL pixel sizes; never traversal history.
    pub loaded: Vec<(String, (u32, u32))>,
    /// The views whose source's first picture has landed since the presenter
    /// last took them, with the node (its key, packed) and the source they
    /// landed for: each hears its `load` (LLP 1011 §4) if it is still that.
    pub(crate) load_events: Vec<LoadEvent>,
    decode_enabled: bool,
    deferred: usize,
    /// The last [`Images::sync_visible`] met a picture (an image that is not
    /// a symbol), and the kernel epoch at which one met none and reported
    /// nothing: until a commit, another has nothing to find (a symbol asks
    /// no file and is the same shown or not).
    pictures: bool,
    pub(crate) settled: Option<u64>,
    /// Device pixels per point, as the last sync said: an SVG picture is
    /// drawn again when it changes.
    scale: f32,
    /// The paint thread's text engine, when it is this thread (the
    /// presenter sets it): an SVG picture with text is painted here, with
    /// the session's fonts (LLP 1011.001 D3).
    painter: Option<crate::text::Shared>,
    /// The views whose picture is a `video`'s poster (LLP 1042.001 D5): the
    /// video's natural size is its video's, so a poster reports none.
    posters: std::collections::BTreeSet<ViewId>,
    /// Posters whose picture landed or went since the presenter last took
    /// them: their rows paint again.
    pub(crate) posters_changed: Vec<ViewId>,
    /// The image nodes in preorder, as of a kernel epoch: the walk
    /// [`Images::sync_visible`] needs, redone only after a commit.
    pub(crate) order: Option<(u64, Vec<ViewId>)>,
    /// Where each of those nodes' and each row group's first painted box is,
    /// for the painted boxes of a serial and the order of an epoch: one walk
    /// of the boxes a paint, not one a pass.
    pub(crate) box_index: Option<(u64, u64, std::collections::HashMap<ViewId, usize>)>,
    /// Pictures of a package's scheme, which no file holds (`package.rs`).
    package: package::Pictures,
    /// The screen in device pixels, as the presenter last said: a picture
    /// that fills it is downloaded first.
    pub(crate) screen: (f32, f32),
    /// Per-scroller scroll travel direction for viewport-order ranking.
    pub(crate) scroll_tracker: order::ScrollTracker,
    /// Scratch buffers reused across `poll()` calls to rank sources and views without allocating.
    source_orders: std::collections::HashMap<u64, u64>,
    poll_order: Vec<(u64, ViewId)>,
    /// D6 reveal coordinator (ready delivery staging, 4 ms frame wait, metrics).
    pub(crate) reveal: reveal::RevealState,
    /// Per-assignment refusal journal (write-only from refusal points; never
    /// read by decode, cache, reveal, wait, or draw logic).
    journal: RefusalJournal,
}

/// Accepted pixels and natural size, or explicit empty-source removal.
pub type Report = (ViewId, Option<(f32, f32)>);

impl Images {
    /// An embedded generation beneath the asset root.
    pub fn new(assets: PathBuf) -> Self {
        Self::with_assets(Assets::embedded(assets))
    }
    pub(crate) fn with_assets(assets: Assets) -> Self {
        Self::make(assets, Backend::new())
    }
    pub(crate) fn local(assets: Assets) -> Self {
        Self::make(assets, Backend::local())
    }
    fn make(assets: Assets, backend: Arc<Backend>) -> Self {
        let generation = backend.generation();
        Self {
            publisher: Publisher::new(&backend, generation),
            generation,
            canvas_generation: backend.generation(),
            canvas_reads: Default::default(),
            canvas_answers: Vec::new(),
            assets: Arc::new(assets),
            backend,
            views: BTreeMap::new(),
            bitmaps: BTreeMap::new(),
            status_sizes: BTreeMap::new(),
            bar_sizes: BTreeMap::new(),
            loaded: Vec::new(),
            load_events: Vec::new(),
            boot_visible_only: false,
            decode_enabled: true,
            deferred: 0,
            pictures: false,
            settled: None,
            scale: 1.0,
            painter: None,
            posters: Default::default(),
            posters_changed: Vec::new(),
            order: None,
            box_index: None,
            package: package::Pictures::default(),
            screen: (0., 0.),
            scroll_tracker: Default::default(),
            source_orders: Default::default(),
            poll_order: Vec::new(),
            reveal: Default::default(),
            journal: RefusalJournal::default(),
        }
    }
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
    pub(crate) fn enable_journal(&mut self) {
        self.journal.enable();
    }
    pub(crate) fn take_journal(&mut self) -> Vec<String> {
        self.journal.take()
    }
    pub(crate) fn candidate(&self, assets: Assets) -> Self {
        let mut images = Self::make(assets, self.backend.clone());
        images.package.inherit(&self.package);
        if self.journal.is_enabled() {
            images.enable_journal();
        }
        images
    }
    /// Size the decoded-image budget to the screen, as the Apple host does
    /// (`RasterLoader.viewportBudget`): eight viewport-sized RGBA bitmaps,
    /// 32–192 MiB, so the pictures a scroll leaves stay cached for its return
    /// instead of decoding again (on a 3x phone the 32 MiB floor held about
    /// one screen of the heavy list's photos).
    pub fn fit(&self, viewport: (f32, f32), scale: f32) {
        let pixels = f64::from(viewport.0 * scale) * f64::from(viewport.1 * scale);
        let floor = exact_raster::SESSION_BYTES as f64;
        // EXACT_IMAGE_VIEWPORTS: how many viewports of pictures to keep
        // decoded (8, Apple's RasterLoader rule, unless a host says).
        let viewports = std::env::var("EXACT_IMAGE_VIEWPORTS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .unwrap_or(8.0);
        let floor = if viewports < 8.0 {
            (floor * (viewports / 8.0)).max(12.0 * 1024.0 * 1024.0)
        } else {
            floor
        };
        let cap = (192.0f64 * 1024.0 * 1024.0).max(pixels * 4.0 * viewports);
        let budget = if pixels.is_finite() && pixels > 0.0 {
            (pixels * 4.0 * viewports).clamp(floor, cap)
        } else {
            floor
        };
        self.backend.session.set_budget(budget as u64);
    }

    /// Paint the SVG pictures that wait for this thread with `text`, from
    /// now on at every poll (the presenter's thread, whose fonts they take).
    pub fn paint_with(&mut self, text: crate::text::Shared) {
        self.painter = Some(text);
    }

    /// The shared session ledger, including allocations retained by old owners.
    pub fn stats(&self) -> Stats {
        self.backend.session.stats()
    }
    #[cfg(test)]
    pub(crate) fn observe_decode(&self, hook: impl Fn(&Bitmap) + Send + Sync + 'static) {
        *self.backend.hook.lock().unwrap() = Some(Arc::new(move |_, bitmap| hook(bitmap)));
    }
    /// Whether a current image assignment was refused, including decode failure.
    pub fn has_refusals(&self) -> bool {
        self.views.values().any(|view| view.refusal.is_some())
    }
    /// Where an embedded relative source resolves; selected assets expose bytes.
    pub fn resolve(&self, source: &str) -> Option<PathBuf> {
        self.assets.path(source)
    }
    /// The embedded root, retained for diagnostics.
    pub fn assets(&self) -> &Path {
        self.assets.root()
    }

    /// Reconcile mounted nodes. The presenter additionally supplies visibility.
    pub fn sync(&mut self, kernel: &Kernel, live: &[ViewId]) -> Vec<Report> {
        self.sync_visible(kernel, live, 1., |_| true)
    }
    /// [`Images::settled`] after a sync at `epoch`.
    pub(crate) fn settled_at(&self, epoch: u64, quiet: bool) -> Option<u64> {
        (quiet && !self.pictures && self.deferred == 0).then_some(epoch)
    }

    pub(crate) fn sync_visible(
        &mut self,
        kernel: &Kernel,
        live: &[ViewId],
        scale: f32,
        visible: impl Fn(ViewId) -> bool,
    ) -> Vec<Report> {
        self.sync_shown(kernel, live, scale, &visible, &visible)
    }

    /// [`Images::sync_visible`], with what is asked for (`visible`) apart
    /// from what is in the viewport (`on_screen`): a host that asks every
    /// mounted picture still retries and hurries only those on screen.
    pub(crate) fn sync_shown(
        &mut self,
        kernel: &Kernel,
        live: &[ViewId],
        scale: f32,
        visible: &dyn Fn(ViewId) -> bool,
        on_screen: &dyn Fn(ViewId) -> bool,
    ) -> Vec<Report> {
        self.sync_placed(kernel, live, scale, &|id| {
            order::Placement::from_visibility(visible(id), on_screen(id))
        })
    }

    /// [`Images::sync_shown`] with per-view viewport placement and rank
    /// (`image::order::Placement`).
    pub(crate) fn sync_placed(
        &mut self,
        kernel: &Kernel,
        live: &[ViewId],
        scale: f32,
        placed: &dyn Fn(ViewId) -> order::Placement,
    ) -> Vec<Report> {
        let mut reports = Vec::new();
        let mut seen = std::collections::HashSet::with_capacity(live.len().min(SUBSCRIPTIONS));
        self.deferred = 0;
        self.pictures = false;
        self.scale = scale;
        self.package.begin(kernel.epoch());
        for id in live {
            let Some(node) = kernel.node(*id) else {
                continue;
            };
            let Some(source) = picture_source(&node) else {
                continue;
            };
            if seen.len() >= SUBSCRIPTIONS {
                self.deferred += 1;
                continue;
            }
            seen.insert(*id);
            let packed = u64::from(node.key.index) | (u64::from(node.key.generation) << 32);
            let key = ViewKey {
                view: packed,
                generation: self.generation,
            };
            if node.node_type == NodeType::Video {
                self.posters.insert(*id);
            } else {
                self.posters.remove(id);
            }
            if self.views.get(id).is_some_and(|view| view.key != key) {
                self.remove(*id);
            }
            let fit = crate::paint::object_fit_of(&node);
            let view = self.views.entry(*id).or_insert_with(|| View {
                key,
                source: String::new(),
                displayed_source: String::new(),
                source_id: None,
                request: None,
                requested_demand: None,
                accepted: None,
                requested_for: (0., 0.),
                requested_box_pixels: (0., 0.),
                requested_fit: fit,
                requested_rendering: Default::default(),
                requested_scale: scale,
                requested_device_scale: scale,
                lease: None,
                box_pixels: (0., 0.),
                desired: (0., 0.),
                scale,
                visible: true,
                on_screen: true,
                rank: 1,
                refusal: None,
                symbol_size: None,
                fit: None,
                object_fit: fit,
                rendering: Default::default(),
                resized: false,
                part: false,
                shown: None,
                region: false,
                retries: 0,
                retry_at: None,
                settled: false,
                errored: false,
                rejected: None,
                assignment: 0,
                size_reported: false,
                kernel_sized: false,
                displayed: true,
                no_destination: false,
                cleared: false,
            });
            let (left, top, right, bottom) = kernel.resolved_padding(node.key).unwrap_or_default();
            let border = node.style.border_widths();
            view.box_pixels = (
                (node.frame.width - left - right - border[1] - border[3]).max(0.) * scale,
                (node.frame.height - top - bottom - border[0] - border[2]).max(0.) * scale,
            );
            if file_icon(source).is_some() {
                if let Some(size) = crate::paint::button::image_size(kernel, &node) {
                    view.box_pixels = (size * scale, size * scale);
                }
            }
            // A shared-element destination can borrow pixels outside the source's visible crop.
            let shared = node
                .props
                .str(PropId::SharedElement)
                .is_some_and(|name| !name.is_empty());
            view.fit = (!shared && plain_box(node.style)).then_some(fit);
            view.object_fit = fit;
            view.rendering =
                node.computed_row(exact_kernel::StyleId::ImageRendering, |s| s.image_rendering);
            if let Some(side) = self.status_sizes.get(id) {
                view.box_pixels = (*side as f32, *side as f32);
                view.fit = Some(exact_kernel::ObjectFit::Contain);
                view.object_fit = exact_kernel::ObjectFit::Contain;
            }
            if let Some((side, fit)) = self.bar_sizes.get(id) {
                view.box_pixels = (*side as f32, *side as f32);
                // Keep whole-image decoding when object-position shifts the crop
                // off center so painting can sample the requested edge.
                view.fit = (!shared
                    && node.style.object_position == exact_kernel::object::Position::default())
                .then_some(*fit);
                view.object_fit = *fit;
            }
            // LLP 1011 §3: a symbol is a font-relative box no file fills (the
            // paint walk strokes a portable role's path into it, `symbol`),
            // never a file request and never the previously accepted raster.
            if is_symbol(source) {
                self.package.forget(*id);
                if let Some((request, _)) = view.request.take() {
                    self.backend.cancel(request);
                }
                view.requested_demand = None;
                (view.retries, view.retry_at) = (0, None);
                view.rejected = None;
                view.source_id = None;
                view.accepted = None;
                view.lease = None;
                view.refusal = None;
                view.displayed_source.clear();
                self.bitmaps.remove(id);
                let size = crate::paint::look::symbol_size(&node);
                if view.source != source || view.symbol_size != Some(size) {
                    if view.source != source {
                        view.assignment += 1;
                        (view.settled, view.errored) = (false, false);
                        (view.size_reported, view.no_destination, view.cleared) =
                            (false, false, false);
                        self.load_events.retain(|e| e.id != *id);
                    }
                    view.kernel_sized = size > 0.;
                    reports.push((
                        *id,
                        (size > 0.).then(|| crate::paint::look::symbol_natural(&node)),
                    ));
                    view.source = source.to_owned();
                    view.symbol_size = Some(size);
                }
                continue;
            }
            // Only a picture loads by whether it shows: a symbol's never asked.
            self.pictures = true;
            let placement = placed(*id);
            let projected = self.status_sizes.get(id).is_some_and(|&s| s > 0)
                || self.bar_sizes.get(id).is_some_and(|&(s, _)| s > 0);
            view.displayed = projected || displayed(kernel, *id);
            view.scale = scale * placement.zoom;
            view.desired = (
                view.box_pixels.0 * placement.zoom,
                view.box_pixels.1 * placement.zoom,
            );
            view.visible = placement.visible;
            view.on_screen = placement.visible && placement.on_screen && view.displayed;
            view.rank = placement.rank;
            view.shown = placement.shown;
            if !view.on_screen {
                (view.retries, view.retry_at) = (0, None);
            }
            if view.symbol_size.take().is_some() {
                view.kernel_sized = false;
                reports.push((*id, None));
            }
            // A package's picture is asked of its implementation, never
            // opened as a file; it keeps its pixels out of view, as it has
            // no cache to come back from.
            if self.package.serves(source) {
                if let Some((request, _)) = view.request.take() {
                    self.backend.cancel(request);
                }
                view.requested_demand = None;
                (view.source_id, view.lease, view.refusal) = (None, None, None);
                (view.retries, view.retry_at) = (0, None);
                view.rejected = None;
                if view.source != source {
                    view.source = source.to_owned();
                    (view.settled, view.errored) = (false, false);
                    (view.size_reported, view.no_destination, view.cleared) = (false, false, false);
                    view.assignment += 1;
                    self.load_events.retain(|e| e.id != *id);
                }
                // Its answer's pixels are reported as its natural size, which layout reads: asked at the box, not the zoom.
                self.package.want(
                    *id,
                    source,
                    view.box_pixels,
                    view.object_fit,
                    view.visible && view.displayed,
                );
                continue;
            }
            self.package.forget(*id);
            if !view.visible {
                // A decode under way finishes into the cache (`poll` lets go
                // of it then): a row a fling carries past before its picture
                // is decoded would otherwise throw the work away, and the
                // next row showing that picture decode it again. A collapsed
                // (`display: none`) picture cancels even while decoding (LLP 1145 D5).
                if let Some((request, _)) = view.request {
                    let status = self.backend.session.status(request);
                    // (A decode that failed for good is its `error`, out of view too.)
                    if status == Some(RequestStatus::Failed(Refusal::DecodeFailed)) {
                        self.journal
                            .fail(&mut self.load_events, *id, view, Refusal::DecodeFailed);
                    }
                    if !view.displayed || status != Some(RequestStatus::Decoding) {
                        self.backend.cancel(request);
                        view.request = None;
                        view.requested_demand = None;
                    }
                }
                // Release an unsettled remote download when leaving the active
                // window so queued or in-flight fetches with no live view cancel.
                if view.request.is_none()
                    && view
                        .source_id
                        .as_ref()
                        .is_some_and(|source| source.in_flight_remote())
                {
                    view.source_id = None;
                }
                view.lease = None;
                self.bitmaps.remove(id);
            }
            let limit = source_limit(source);
            if source.len() > limit {
                if let Some((request, _)) = view.request.take() {
                    self.backend.cancel(request);
                }
                view.requested_demand = None;
                (view.retries, view.retry_at) = (0, None);
                view.source.clear();
                view.source_id = None;
                view.refusal = Some(Refusal::DecodeFailed);
                self.deferred += 1;
                // A new assignment, refused: its `error` once, and the old
                // picture and natural size go (LLP 1145 D5).
                let digest = source_hash(source);
                if view.rejected != Some(digest) {
                    view.rejected = Some(digest);
                    view.assignment += 1;
                    (view.settled, view.errored) = (true, true);
                    if view.lease.take().is_some()
                        | self.bitmaps.remove(id).is_some()
                        | view.size_reported
                        | view.kernel_sized
                    {
                        view.kernel_sized = false;
                        reports.push((*id, None));
                    }
                    view.displayed_source.clear();
                    (view.size_reported, view.no_destination, view.cleared) = (false, false, true);
                    self.load_events.retain(|e| e.id != *id);
                    self.load_events.push(LoadEvent {
                        id: *id,
                        key: view.key.view,
                        source: source.to_owned(),
                        assignment: view.assignment,
                        error: Some(format!("a source over {limit} bytes")),
                    });
                }
                continue;
            }
            view.rejected = None;
            if view.source != source {
                if let Some((request, _)) = view.request.take() {
                    self.backend.cancel(request);
                }
                view.requested_demand = None;
                view.source = source.to_owned();
                view.source_id = None;
                view.refusal = None;
                (view.retries, view.retry_at) = (0, None);
                (view.settled, view.errored) = (false, false);
                (view.size_reported, view.no_destination, view.cleared) = (false, false, false);
                view.assignment += 1;
                self.load_events.retain(|e| e.id != *id);
                // The old lease, bitmap and natural size stay until the new
                // source's pixels are accepted or it fails for good (LLP 1145 D5).
                if source.is_empty() {
                    view.lease = None;
                    view.kernel_sized = false;
                    self.bitmaps.remove(id);
                    reports.push((*id, None));
                }
            }
        }
        let gone: Vec<_> = self
            .views
            .keys()
            .filter(|id| !seen.contains(id))
            .copied()
            .collect();
        for id in gone {
            self.remove(id);
            self.posters.remove(&id);
        }
        reports.extend(self.poll());
        self.natural(reports)
    }

    /// Natural sizes for the kernel: a poster's are left out and its row
    /// painted again instead.
    fn natural(&mut self, mut reports: Vec<Report>) -> Vec<Report> {
        let (posters, changed) = (&self.posters, &mut self.posters_changed);
        reports.retain(|(id, _)| {
            let poster = posters.contains(id);
            if poster {
                changed.push(*id);
            }
            !poster
        });
        reports
    }
    /// Views a commit renewed (LLP 1078): one that shows a picture of a
    /// source its node no longer names starts as a new image does, with no
    /// picture and no natural size; one whose source is the same keeps its
    /// picture, as a new one would find it decoded. A symbol is resolved
    /// from its source at every sync.
    pub fn renew(&mut self, kernel: &Kernel, ids: &[ViewId]) -> Vec<Report> {
        let mut reports = Vec::new();
        for id in ids {
            let Some(view) = self.views.get(id) else {
                continue;
            };
            let source = kernel
                .node(*id)
                .and_then(|n| picture_source(&n).map(str::to_owned))
                .unwrap_or_default();
            // (An over-long source is kept as its hash, not the string.)
            let rejected = view.source.is_empty()
                && view.rejected.is_some()
                && view.rejected == Some(source_hash(&source));
            if view.symbol_size.is_some() || view.source == source || rejected {
                continue;
            }
            self.remove(*id);
            reports.push((*id, None));
        }
        self.natural(reports)
    }
    /// A file was replaced: discard its source identity, pending loads and
    /// decoded handles. The next sync reads the published file.
    pub(crate) fn file_changed(&mut self, source: &str) {
        if self.package.serves(source) {
            return;
        }
        let ids: Vec<_> = self
            .views
            .iter()
            .filter_map(|(&id, v)| (v.source == source).then_some(id))
            .collect();
        for id in ids {
            self.remove(id);
        }
        self.backend.forget_source(self.generation, source);
        self.settled = None;
    }

    fn remove(&mut self, id: ViewId) {
        if let Some(view) = self.views.remove(&id) {
            if let Some((request, _)) = view.request {
                self.reveal.forget_staged(request);
                self.backend.cancel(request);
            }
            self.backend.session.retire_view(view.key);
        }
        self.bitmaps.remove(&id);
        self.package.forget(id);
        self.load_events.retain(|e| e.id != id);
        self.journal.forget(id);
    }
    /// Consume bounded completions and retry metadata/decode admission once.
    pub fn poll(&mut self) -> Vec<Report> {
        self.poll_pass(true)
    }
    /// One pass of [`Images::poll`]; a second follows part (3) of the budget-wait rule.
    fn poll_pass(&mut self, allow_release: bool) -> Vec<Report> {
        self.backend.drain_wake();
        if !self.canvas_reads.is_empty() {
            self.start_canvas_reads();
        }
        if let Some(text) = &self.painter {
            self.backend.finish_pictures(text);
        }
        if self.views.is_empty() {
            self.loaded.clear();
            return Vec::new();
        }
        // Compute each active source's best viewport order across its live views
        // and visit views in viewport order so queue caps admit visible ones first.
        self.source_orders.clear();
        self.poll_order.clear();
        let screen = self.screen;
        for (&id, view) in &self.views {
            let urgent = view.on_screen
                && screen.0 > 0.
                && view.box_pixels.0 >= screen.0 * 0.9
                && view.box_pixels.1 >= screen.1 * 0.5;
            let ord = if view.visible && view.displayed && !view.no_destination {
                view.packed_order(urgent)
            } else {
                order::PACKED_UNPLACED
            };
            self.poll_order.push((ord, id));
            if let Some(source) = &view.source_id {
                let ord = if source.canvas.load(std::sync::atomic::Ordering::Relaxed) {
                    ord.min(order::pack(Priority::Visible, 1))
                } else {
                    ord
                };
                self.source_orders
                    .entry(source.id)
                    .and_modify(|best| *best = (*best).min(ord))
                    .or_insert(ord);
            }
        }
        for view in self.views.values() {
            if let Some(source) = &view.source_id {
                if let Some(&ord) = self.source_orders.get(&source.id) {
                    source.set_order(ord);
                }
            }
        }
        self.poll_order.sort_unstable();
        let mut reports = Vec::new();
        let mut waiting = Vec::new();
        let device_scale = self.scale;
        for idx in 0..self.poll_order.len() {
            let (ord, id) = self.poll_order[idx];
            let Some(view) = self.views.get_mut(&id) else {
                continue;
            };
            let scale = view.scale;
            // (An `error` ends its source assignment: nothing more is asked.)
            if self.boot_visible_only && !(view.visible && view.displayed)
                || view.source.is_empty()
                || view.symbol_size.is_some()
                || self.package.serves(&view.source)
                || view.errored
            {
                continue;
            }
            if let Some(source) = view.source_id.as_ref().map(|s| s.id) {
                let prepared = self.backend.prepared(source);
                if prepared.is_none() {
                    // Another view of the same URL asked again: this one joins
                    // that download and spends a retry too while on screen.
                    if view.on_screen {
                        view.retries += 1;
                    }
                    view.source_id = None;
                    view.retry_at = None;
                } else if view.retry_at.is_some_and(|at| Instant::now() >= at) {
                    view.retry_at = None;
                    // Its download failed and its time to ask again has come:
                    // the failed source is let go of, and asked for anew
                    // below. (One that is no longer failed is left be.)
                    if matches!(prepared, Some(Prepared::Failed(_))) {
                        self.backend.evict(source);
                        view.source_id = None;
                        view.retries += 1;
                    }
                }
            }
            // A picture on screen that fills it (a viewer's) is downloaded first.
            let urgent = view.on_screen
                && screen.0 > 0.
                && view.box_pixels.0 >= screen.0 * 0.9
                && view.box_pixels.1 >= screen.1 * 0.5;
            if let Some(source) = view.source_id.as_ref().filter(|_| urgent) {
                // (One already asked for, grown to fill it: its waiting download moves up.)
                self.backend.promote(source);
            }
            // A capture's own pixels, still its file's, are taken as asked,
            // before its header is read, unless much larger than the box
            // (as a decode already shared is, `covering`).
            let published =
                (view.visible && view.displayed && self.decode_enabled && view.request.is_none())
                    .then(|| self.backend.published(self.generation, &view.source))
                    .flatten()
                    .filter(|p| {
                        let natural = p.key.pixels;
                        let drawn = drawn_pixels(natural, view.desired, view.object_fit, scale);
                        let area = u64::from(natural.width) * u64::from(natural.height);
                        area as f64 <= f64::from(drawn.0 * drawn.1) * 2.5
                    });
            if let Some(published) = published {
                let demand = Demand {
                    view: view.key,
                    priority: view.priority(),
                    rank: view.effective_rank(urgent),
                    ..published
                };
                if let Ok(request) = self.backend.session.request_cached(demand) {
                    view.request = Some((request, published.key.pixels));
                    view.requested_demand = Some(demand);
                    view.requested_for = view.desired;
                    view.requested_box_pixels = view.box_pixels;
                    view.requested_fit = view.object_fit;
                    view.requested_rendering = view.rendering;
                    view.requested_scale = scale;
                    view.requested_device_scale = device_scale;
                    view.part = false;
                    view.refusal = None;
                    if let Some(lease) = self.backend.session.take_ready(request) {
                        if let Some(bitmap) = lease.payload::<Arc<Bitmap>>() {
                            self.bitmaps.insert(id, bitmap.clone());
                            let natural = bitmap.natural();
                            if !std::mem::replace(&mut view.size_reported, true) {
                                view.kernel_sized = true;
                                reports.push((id, Some((natural.0 as f32, natural.1 as f32))));
                            }
                            view.lease = Some(lease);
                            view.accepted = Some(request);
                            view.displayed_source = view.source.clone();
                            self.load_events.extend(view.settle(id, None));
                        }
                    }
                }
            }
            if view.source_id.is_none() {
                // Off-window remote URLs do not start downloads until they enter the window.
                if !view.visible && exact_plan::has_http_scheme(&view.source) {
                    continue;
                }
                match self.backend.source_ranked(
                    self.generation,
                    &view.source,
                    &self.assets,
                    urgent,
                    ord,
                ) {
                    Ok(source) => {
                        view.source_id = Some(source);
                        view.refusal = None;
                    }
                    Err(e) => {
                        view.refusal = Some(e);
                        if !passing(e) {
                            self.journal.fail(&mut self.load_events, id, view, e);
                        }
                        continue;
                    }
                }
            }
            let source = view.source_id.as_ref().unwrap().id;
            let header = match self.backend.prepared(source) {
                Some(Prepared::Ready(header)) => header,
                Some(Prepared::Failed(e)) => {
                    view.refusal = Some(e);
                    // Still on screen, and asking again may mend it: asked
                    // again after the next of RETRY_AFTER, and never before
                    // the server's Retry-After (not in this showing, if that
                    // is further off than a picture waits).
                    if let Some(after) = (view.on_screen
                        && view.retry_at.is_none()
                        && view.retries < RETRY_AFTER.len()
                        && exact_plan::has_http_scheme(&view.source))
                    .then(|| self.backend.transient(source))
                    .flatten()
                    {
                        let now = Instant::now();
                        if after > now + remote::MOST_RETRY_AFTER {
                            // Further off than a picture waits: no more in this showing.
                            view.retries = RETRY_AFTER.len();
                        } else {
                            view.retry_at = Some(after.max(now + RETRY_AFTER[view.retries]));
                        }
                    }
                    // Its `error`, once its failure is final: at once if asking
                    // again cannot mend it; else once a showing's retries are
                    // spent on screen (off screen it waits until it has shown).
                    let transient = exact_plan::has_http_scheme(&view.source)
                        && self.backend.transient(source).is_some();
                    let spent = view.on_screen
                        && view.retry_at.is_none()
                        && view.retries >= RETRY_AFTER.len();
                    if !transient || spent {
                        let message = self.backend.message(source);
                        self.journal
                            .settle(&mut self.load_events, id, view, e, None, message);
                    }
                    continue;
                }
                _ => continue,
            };
            // LLP 1145 D5: under `display: none` a picture has no box and is
            // not decoded, whether or not it is in the active viewport. What it
            // asked for goes; its natural size and its `load` go out from its
            // header; it asks again once it shows.
            // (While the boot reads headers with decoding off, nothing goes
            // out: that poll's reports are dropped.)
            if !view.displayed {
                if let Some((request, _)) = view.request.take() {
                    self.backend.cancel(request);
                    view.requested_demand = None;
                }
                // Pixels it showed go cold in the cache, as out of view.
                view.lease = None;
                view.accepted = None;
                self.bitmaps.remove(&id);
                if self.decode_enabled {
                    if !std::mem::replace(&mut view.size_reported, true) {
                        let natural = header.metadata.natural;
                        view.kernel_sized = true;
                        reports.push((id, Some((natural.width as f32, natural.height as f32))));
                    }
                    view.no_destination = true;
                    self.load_events.extend(view.settle(id, None));
                }
                continue;
            }
            if !view.visible {
                // Its decode has finished since it went out of view: kept
                // cold, its delivery cell free for the pictures that show (one
                // that failed for good is its `error`, out of view too).
                if let Some((request, _)) = view.request {
                    let status = self.backend.session.status(request);
                    if status == Some(RequestStatus::Failed(Refusal::DecodeFailed)) {
                        self.journal
                            .fail(&mut self.load_events, id, view, Refusal::DecodeFailed);
                    }
                    if status != Some(RequestStatus::Decoding) {
                        self.backend.cancel(request);
                        view.request = None;
                        view.requested_demand = None;
                    }
                }
                continue;
            }
            if !self.decode_enabled {
                continue;
            }
            view.no_destination = false;
            // Ask for the intended bucket first: a cache hit requires no new
            // output/scratch reservation. Only a real budget wait downsizes.
            let (mut admission_budget, mut wait_budget) = (SESSION_BYTES, false);
            if let Some((request, _)) = view.request {
                let staged = (view.accepted != Some(request))
                    .then(|| self.reveal.take_staged(request))
                    .flatten();
                let status = self.backend.session.status(request);
                if let Some(lease) = staged {
                    if let Some(bitmap) = lease.payload::<Arc<Bitmap>>() {
                        self.bitmaps.insert(id, bitmap.clone());
                        let natural = bitmap.natural();
                        if !std::mem::replace(&mut view.size_reported, true) {
                            view.kernel_sized = true;
                            reports.push((id, Some((natural.0 as f32, natural.1 as f32))));
                        }
                        view.lease = Some(lease);
                        view.accepted = Some(request);
                        view.displayed_source = view.source.clone();
                        self.load_events.extend(view.settle(id, None));
                    }
                } else {
                    match status {
                        Some(RequestStatus::Ready) => {
                            if let Some(lease) = (view.accepted != Some(request))
                                .then(|| self.backend.session.take_ready(request))
                                .flatten()
                            {
                                if let Some(bitmap) = lease.payload::<Arc<Bitmap>>() {
                                    self.bitmaps.insert(id, bitmap.clone());
                                    let natural = bitmap.natural();
                                    if !std::mem::replace(&mut view.size_reported, true) {
                                        view.kernel_sized = true;
                                        reports
                                            .push((id, Some((natural.0 as f32, natural.1 as f32))));
                                    }
                                    view.lease = Some(lease);
                                    view.accepted = Some(request);
                                    view.displayed_source = view.source.clone();
                                    self.load_events.extend(view.settle(id, None));
                                }
                            }
                        }
                        Some(RequestStatus::Failed(e)) => {
                            view.refusal = Some(e);
                            self.backend.cancel(request);
                            view.request = None;
                            view.requested_demand = None;
                            // A decode that fails for good (others are asked again below).
                            if e == Refusal::DecodeFailed {
                                self.journal.fail(&mut self.load_events, id, view, e);
                            }
                            continue;
                        }
                        Some(RequestStatus::WaitingBudget) => wait_budget = true,
                        None => {
                            self.backend.forget(request);
                            view.request = None;
                            view.requested_demand = None;
                        }
                        _ => {}
                    }
                }
                // Update queued demands in place when priority or rank changes.
                if view.request.is_some()
                    && matches!(
                        status,
                        Some(RequestStatus::Queued | RequestStatus::WaitingBudget)
                    )
                {
                    if let Some(mut demand) = view.requested_demand {
                        let priority = view.priority();
                        let rank = view.effective_rank(urgent);
                        if demand.priority != priority || order::rank_changed(demand.rank, rank) {
                            demand.priority = priority;
                            demand.rank = rank;
                            if self.backend.session.request(demand).is_ok() {
                                view.requested_demand = Some(demand);
                            }
                        }
                    }
                }
            }
            if let Some((request, _)) = view.request {
                // A part was cut for the box as it was: any other box (or
                // fit) gets the whole picture, now and from here on.
                let recut = view.part
                    && !view.region
                    && (view.requested_box_pixels != view.box_pixels
                        || view.fit != Some(exact_kernel::ObjectFit::Cover));
                view.resized |= recut;
                // The part that showed of a picture larger than it, once what
                // shows leaves it or the picture is drawn at another size; a
                // whole picture once only a part of it shows, if the part
                // is sharper (#3221).
                let shown = match view.requested_demand {
                    Some(demand) if view.region => shown_moved(header, view, scale, &demand.key),
                    _ => {
                        view.shown.is_some()
                            && plan_shown(header, view, scale, admission_budget).is_some()
                    }
                };
                // A changed offered size replaces demand, retaining old pixels.
                if recut
                    || shown
                    || (!view.region && resize_changes_view(header, view, device_scale))
                {
                    self.backend.cancel(request);
                    view.request = None;
                    view.requested_demand = None;
                }
            }
            if let Some((request, _)) = view.request.filter(|_| wait_budget) {
                let peak = view.requested_demand.unwrap().cost.peak().unwrap();
                match sizing::parked(&self.backend.session, peak, |l| view_fits(header, view, l)) {
                    Parked::Wait(_) if allow_release => waiting.push((id, header, peak)),
                    Parked::Hold | Parked::Wait(None) => {}
                    // A part that shows waits rather than shrinks: its pixels
                    // are what shows, and it fits the budget (#3221).
                    _ if view.region => {}
                    Parked::Replace(l) | Parked::Wait(Some(l)) => {
                        admission_budget = SESSION_BYTES.min(l);
                        self.backend.cancel(request);
                        (view.request, view.requested_demand) = (None, None);
                    }
                }
            }
            if view.request.is_none() && !matches!(view.refusal, Some(Refusal::DecodeFailed)) {
                // Of a picture larger than what shows of it, the part that
                // shows, sharper than the whole decode (#3221).
                let region = (*PARTS)
                    .then(|| plan_shown(header, view, scale, admission_budget))
                    .flatten();
                let planned =
                    region.map_or_else(|| plan_view(header, view, scale, admission_budget), Ok);
                let decode = match planned {
                    Ok(plan) => plan,
                    Err(e) => {
                        view.refusal = Some(e);
                        if !passing(e) {
                            self.journal.fail(&mut self.load_events, id, view, e);
                        }
                        continue;
                    }
                };
                // A picture of this source already decoded (or decoding) a
                // little larger serves this view too: no second decode, no
                // second charge. An SVG is drawn for its box: one a little
                // larger is another picture (under `fill`, another ratio).
                let wanted = u64::from(decode.pixels.width) * u64::from(decode.pixels.height);
                let held = (region.is_none() && !header.is_svg())
                    .then(|| {
                        (self.backend.session).covering(
                            source,
                            self.generation,
                            decode.storage(),
                            decode.pixels,
                            wanted * 5 / 2,
                        )
                    })
                    .flatten();
                let decode = held
                    .filter(|p| *p != decode.pixels)
                    .and_then(|p| png_decode::DecodePlan::new(header, (p.width, p.height)).ok())
                    .map(|p| p.for_budget(admission_budget))
                    .filter(|p| p.storage() == decode.storage())
                    .filter(|p| p.peak_bytes() <= admission_budget)
                    .unwrap_or(decode);
                // No whole picture to share: one that a box clips to itself
                // is decoded as the part the box shows (`crop`), unless the
                // box has changed size under a part before.
                let cut = (region.is_none()
                    && held.is_none()
                    && !view.resized
                    && *PARTS
                    && !header.is_svg())
                .then_some(view.fit)
                .flatten()
                .and_then(|fit| crop::part(decode.natural(), decode.pixels, view.desired, fit))
                .and_then(|(x, y, pixels)| decode.part(x, y, pixels).ok());
                let decode = cut.unwrap_or(decode);
                let demand = Demand {
                    view: view.key,
                    key: RasterKey {
                        source,
                        generation: self.generation,
                        pixels: decode.pixels,
                        variant: decode.storage(),
                        crop: decode.crop,
                    },
                    metadata: header.metadata,
                    cost: decode.cost,
                    priority: view.priority(),
                    rank: view.effective_rank(urgent),
                };
                match self.backend.request(demand, false) {
                    Ok(request) => {
                        #[cfg(target_os = "macos")]
                        exact_ink::device::apple::trace_mark(c"image request", || source as f64);
                        view.request = Some((request, decode.full()));
                        view.requested_demand = Some(demand);
                        view.requested_for = view.desired;
                        view.requested_box_pixels = view.box_pixels;
                        view.requested_fit = view.object_fit;
                        view.requested_rendering = view.rendering;
                        view.requested_scale = scale;
                        view.requested_device_scale = device_scale;
                        view.part = !decode.crop.whole();
                        view.region = region.is_some();
                        view.refusal = None;
                        // A picture the cache holds is ready as it is asked
                        // for: taken now, it is in this paint, not the next
                        // poll's (a frame later, of the five a row is in
                        // view for at 24,000 dp/s).
                        if matches!(
                            self.backend.session.status(request),
                            Some(RequestStatus::Ready)
                        ) {
                            if let Some(lease) = self.backend.session.take_ready(request) {
                                if let Some(bitmap) = lease.payload::<Arc<Bitmap>>() {
                                    self.bitmaps.insert(id, bitmap.clone());
                                    let natural = bitmap.natural();
                                    if !std::mem::replace(&mut view.size_reported, true) {
                                        view.kernel_sized = true;
                                        reports
                                            .push((id, Some((natural.0 as f32, natural.1 as f32))));
                                    }
                                    view.lease = Some(lease);
                                    view.accepted = Some(request);
                                    view.displayed_source = view.source.clone();
                                    self.load_events.extend(view.settle(id, None));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        view.refusal = Some(e);
                        // One asking again cannot get past: its `error`.
                        if !passing(e) {
                            let budget = demand
                                .cost
                                .peak()
                                .ok()
                                .map(|needs| (needs, self.backend.session.budget()));
                            self.journal
                                .settle(&mut self.load_events, id, view, e, budget, None);
                        }
                    }
                }
            }
        }
        // A source that fails for good leaves no picture and no natural size,
        // a replaced source's old pixels included (LLP 1145 D5); a later
        // decode of a source that showed keeps what it showed.
        for (id, view) in self.views.iter_mut() {
            if view.errored && !view.cleared && view.displayed_source != view.source {
                view.cleared = true;
                let shown = view.lease.take().is_some() | self.bitmaps.remove(id).is_some();
                if shown || view.size_reported || view.kernel_sized {
                    view.kernel_sized = false;
                    reports.push((*id, None));
                }
                view.displayed_source.clear();
                view.size_reported = false;
            }
        }
        if allow_release && !waiting.is_empty() && self.release_parked(&waiting) {
            reports.extend(self.poll_pass(false));
        }
        self.loaded = self
            .views
            .iter()
            .filter_map(|(id, view)| {
                self.bitmaps
                    .get(id)
                    .map(|b| (view.displayed_source.clone(), b.natural()))
            })
            .collect();
        self.natural(reports)
    }
    /// Whether view `id`'s picture is asked for.
    #[cfg(test)]
    pub(crate) fn wanted(&self, id: ViewId) -> bool {
        self.views.get(&id).is_some_and(|view| view.visible)
    }
    /// Which assignment of its source view `id` shows ([`LoadEvent`]).
    pub(crate) fn assignment(&self, id: ViewId) -> Option<u64> {
        self.views.get(&id).map(|view| view.assignment)
    }
    /// Retire this generation. Old worker/backing ownership remains charged.
    pub fn reset(&mut self) {
        self.backend.retire(self.generation);
        self.canvas_reads.clear();
        self.canvas_answers.clear();
        self.views.clear();
        self.package = std::mem::take(&mut self.package).reset();
        self.bitmaps.clear();
        self.status_sizes.clear();
        self.bar_sizes.clear();
        self.loaded.clear();
        self.load_events.clear();
        self.generation = self.backend.generation();
        self.publisher = Publisher::new(&self.backend, self.generation);
        self.settled = None;
        self.scroll_tracker.clear();
        self.source_orders.clear();
        self.poll_order.clear();
        self.reveal.reset();
        self.journal.clear();
    }
    #[cfg(unix)]
    pub(crate) fn wake_fd(&self) -> std::os::fd::RawFd {
        self.backend.wake_fd()
    }
    /// Raster-only counters; encoded resolver caches and GPU driver memory differ.
    pub fn diagnostics(&self) -> serde_json::Value {
        let s = self.stats();
        let g = Gate::process().stats();
        let mut reasons = BTreeMap::<String, usize>::new();
        for reason in self.views.values().filter_map(|v| v.refusal) {
            *reasons.entry(format!("{reason:?}")).or_default() += 1;
        }
        let waiting = self
            .views
            .values()
            .filter(|v| {
                v.request.is_some_and(|(id, _)| {
                    self.backend.session.status(id) == Some(RequestStatus::WaitingBudget)
                })
            })
            .count();
        serde_json::json!({"residentBytes":s.resident_bytes,"reservedBytes":s.reserved_bytes,
            "pinnedBytes":s.pinned_bytes,"coldBytes":s.cold_bytes,"retiringBytes":s.retiring_bytes,
            "peakBytes":s.peak_bytes,"running":s.running,"processRunning":g.running,
            "ready":s.ready,"deliveryCells":s.delivery_cells,"pendingJobs":s.pending_jobs,
            "subscribers":s.subscribers,"coldEntries":s.cold_entries,"sourceEntries":self.backend.sources(),
            "remoteFetches":self.backend.downloads.as_ref().map_or(0, |d| d.fetches.load(std::sync::atomic::Ordering::Relaxed)),
            "remoteCacheBytes":self.backend.downloads.as_ref().map_or(0, |d| d.cached_bytes()),
            "liveDiagnostics":self.loaded.len(),"deferred":self.deferred,
            "budgetWaits":waiting,"refusalReasons":reasons,
            "refused":self.views.values().filter(|v| v.refusal.is_some()).count(),
            "reveal":self.reveal.diagnostics()})
    }
}
impl Drop for Images {
    fn drop(&mut self) {
        self.backend.retire(self.generation);
    }
}
