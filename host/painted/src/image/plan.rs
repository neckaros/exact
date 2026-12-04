//! Decode sizing and resize thresholds for painted image views.
use super::{png_decode, svg_picture, View};
use exact_raster::{PixelSize, RasterSession, Refusal, SESSION_BYTES};
use png_decode::{DecodePlan, Header};

/// `EXACT_PICTURE_PARTS=0`: every picture is decoded whole, to compare.
pub(super) static PARTS: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("EXACT_PICTURE_PARTS").map_or(true, |v| v != "0"));

/// The plan for a view's box: a raster's, or an SVG picture's at the box's
/// own pixels (LLP 1011.001 D1). `scale` is the view's: the device's times
/// the zooms above it.
pub(super) fn plan_view(
    header: png_decode::Header,
    view: &View,
    scale: f32,
    available: u64,
) -> Result<png_decode::DecodePlan, Refusal> {
    if header.is_svg() {
        return svg_picture::plan(header, view.desired, svg_ask(view, scale), available);
    }
    if view.rendering != exact_kernel::ImageRendering::Auto {
        let natural = header.metadata.natural;
        if let Ok(decode) = png_decode::DecodePlan::new(header, (natural.width, natural.height)) {
            if decode.peak_bytes() <= available {
                return Ok(decode);
            }
        }
    }
    plan(
        header,
        drawn_size(header, view.desired, view.object_fit, scale),
        available,
    )
}

// Resolve in points: object-fit:none and scale-down compare intrinsic CSS
// dimensions, then the view's scale determines the raster's pixel demand.
pub(super) fn drawn_size(
    header: png_decode::Header,
    desired: (f32, f32),
    fit: exact_kernel::ObjectFit,
    scale: f32,
) -> (f32, f32) {
    drawn_pixels(header.metadata.natural, desired, fit, scale)
}

/// The pixels a picture of `natural` size covers in a box of `desired`.
pub(super) fn drawn_pixels(
    natural: PixelSize,
    desired: (f32, f32),
    fit: exact_kernel::ObjectFit,
    scale: f32,
) -> (f32, f32) {
    crate::paint::object_fit(
        (natural.width, natural.height),
        fit,
        &exact_kernel::object::Position::default(),
        (0., 0., desired.0 / scale, desired.1 / scale),
        &exact_kernel::Env::default(),
    )
    .map_or(desired, |(_, _, w, h)| (w * scale, h * scale))
}

fn svg_ask(view: &View, scale: f32) -> svg_picture::Ask {
    svg_picture::Ask {
        fit: view.object_fit,
        scale,
    }
}

/// The longest side a whole decode has (`plan`): a picture drawn larger
/// is shown from a decode of this size, unless only a part of it shows
/// (`plan_shown`).
pub(super) const WHOLE_SIDE: f32 = 2048.;

/// The pixels a decode for `desired` asks for: the drawn size, up to the
/// natural size and to `side` on the long side, rounded up to a bucket so a
/// box that changes a little asks for no new decode.
fn sized(header: png_decode::Header, desired: (f32, f32), side: f32) -> (u32, u32) {
    let natural = header.metadata.natural;
    let scale = if desired.0 > 0. || desired.1 > 0. {
        (desired.0 / natural.width as f32)
            .max(desired.1 / natural.height as f32)
            .min(1.)
    } else {
        1.
    }
    .min(side / natural.width.max(natural.height) as f32);
    let longest = natural.width.max(natural.height);
    let wanted = (longest as f32 * scale).ceil().max(1.) as u32;
    let bucket = if header.snaps() {
        wanted.div_ceil(32).saturating_mul(32)
    } else {
        wanted.div_ceil(128).saturating_mul(128)
    }
    .min(longest);
    at_side(natural, bucket)
}

/// A picture of which only a part shows (`View::shown`: a zoomed photo in a
/// stage that clips it), decoded as that part (#3221): at the size the
/// picture is drawn at, up to its natural size, past the whole decode's
/// [`WHOLE_SIDE`], and cut to what shows and a margin each side for a pan
/// (a quarter of what shows, an eighth, or none: the widest that fits
/// `available`). The part's pixels are about what shows, whatever the
/// picture's size; its scratch is the whole decode's, so a source whose
/// decoder holds its whole frame (a progressive JPEG, a WebP) does not fit
/// and is decoded whole. `None` when the whole decode is as sharp, or no
/// part fits.
pub(super) fn plan_shown(
    header: png_decode::Header,
    view: &View,
    scale: f32,
    available: u64,
) -> Option<png_decode::DecodePlan> {
    let shown = view.shown?;
    if header.is_svg() {
        return None;
    }
    let drawn = drawn_size(header, view.desired, view.object_fit, scale);
    let full = sized(header, drawn, f32::INFINITY);
    let whole = sized(header, drawn, WHOLE_SIDE);
    if full.0.max(full.1) <= whole.0.max(whole.1) {
        return None;
    }
    let whole = png_decode::DecodePlan::new(header, full).ok()?;
    let natural = whole.natural();
    let fit = |margin| {
        let ask = super::crop::Shown {
            desired: view.desired,
            scale,
            fit: view.object_fit,
            shown,
            margin,
        };
        super::crop::shown(natural, whole.pixels, ask)
    };
    [0.25, 0.125, 0.].into_iter().find_map(|margin| {
        let (x, y, pixels) = fit(margin)?;
        let part = whole.part(x, y, pixels).ok()?.for_budget(available);
        (part.peak_bytes() <= available).then_some(part)
    })
}

/// Whether a part asked for what showed (`plan_shown`, `key`) no longer
/// serves: the picture is drawn at another size, all of it shows now, or
/// what shows has left the part.
pub(super) fn shown_moved(
    header: png_decode::Header,
    view: &View,
    scale: f32,
    key: &exact_raster::RasterKey,
) -> bool {
    let Some(shown) = view.shown else {
        return true;
    };
    let drawn = drawn_size(header, view.desired, view.object_fit, scale);
    let full = sized(header, drawn, f32::INFINITY);
    if (full.0, full.1) != (key.crop.full.width, key.crop.full.height) {
        return true;
    }
    let ask = super::crop::Shown {
        desired: view.desired,
        scale,
        fit: view.object_fit,
        shown,
        margin: 0.,
    };
    let natural = (
        header.metadata.natural.width,
        header.metadata.natural.height,
    );
    super::crop::shown(natural, key.crop.full, ask).is_none_or(|(x, y, (w, h))| {
        x < key.crop.x
            || y < key.crop.y
            || x + w > key.crop.x + key.pixels.width
            || y + h > key.crop.y + key.pixels.height
    })
}

pub(super) fn plan(
    header: png_decode::Header,
    desired: (f32, f32),
    available: u64,
) -> Result<png_decode::DecodePlan, Refusal> {
    let pixels = sized(header, desired, WHOLE_SIDE);
    fit(header, pixels, available).map_or_else(|| DecodePlan::new(header, pixels), Ok)
}

fn at_side(natural: PixelSize, side: u32) -> (u32, u32) {
    let longest = u64::from(natural.width.max(natural.height));
    let scale = |axis| (u64::from(axis) * u64::from(side)).div_ceil(longest) as u32;
    (scale(natural.width), scale(natural.height))
}
/// First of `pixels` and its halvings down to 1×1 peaking within `available`.
pub(super) fn fit(header: Header, mut pixels: (u32, u32), available: u64) -> Option<DecodePlan> {
    if pixels.0 == 0 || pixels.1 == 0 {
        return None;
    }
    #[cfg(windows)]
    if header.is_wic_baseline_jpeg() {
        return fit_wic_jpeg(header, pixels, available);
    }
    for _ in 0..=u32::BITS {
        match DecodePlan::new(header, pixels) {
            Ok(plan) if plan.peak_bytes() <= available => return Some(plan),
            _ if pixels == (1, 1) => return None,
            _ => pixels = (pixels.0.div_ceil(2), pixels.1.div_ceil(2)),
        }
    }
    unreachable!("halving positive u32 dimensions reaches 1 within 32 steps")
}
#[cfg(windows)]
fn fit_wic_jpeg(header: Header, pixels: (u32, u32), available: u64) -> Option<DecodePlan> {
    let within = |px| Some(DecodePlan::new(header, px).ok()?.for_budget(available));
    let requested = within(pixels)?;
    if requested.peak_bytes() <= available {
        return Some(requested);
    }
    let mut best = within((1, 1))?;
    if best.peak_bytes() > available {
        return None;
    }
    // Streaming is available at every size, so peak grows monotonically with size.
    let (mut fits, mut too_large) = (1u32, pixels.0.max(pixels.1));
    debug_assert!(fits < too_large);
    for _ in 0..=u32::BITS {
        if too_large - fits == 1 {
            debug_assert!(best.peak_bytes() <= available);
            return Some(best);
        }
        let side = fits.midpoint(too_large);
        let candidate = within(at_side(header.metadata.natural, side))?;
        if candidate.peak_bytes() <= available {
            (fits, best) = (side, candidate);
        } else {
            too_large = side;
        }
    }
    unreachable!("binary search of u32 sizes converges within 32 steps")
}
/// Whether `plan_view` offers a decode within `limit` (capped at `SESSION_BYTES`).
pub(super) fn view_fits(header: Header, view: &View, limit: u64) -> bool {
    let cap = SESSION_BYTES.min(limit);
    plan_view(header, view, view.scale, cap).is_ok_and(|p| p.peak_bytes() <= cap)
}
pub(super) enum Parked {
    Hold,
    Replace(u64),
    Wait(Option<u64>),
}
/// Parts (1), (2) and (4) of the budget-wait rule (LLP 1010 §6.3) for a decode
/// of `peak` bytes; `fits` says whether its planner offers a size within some
/// bytes. `Replace` asks again within them; `Wait` waits for releases, then asks
/// within the budget if it names one. The budget refuses what no size fits.
pub(super) fn parked(s: &RasterSession, peak: u64, mut fits: impl FnMut(u64) -> bool) -> Parked {
    let (u, b) = (s.unheld_bytes(), s.budget());
    match (peak <= u, peak <= b) {
        (true, _) => Parked::Hold,
        (false, _) if fits(u) => Parked::Replace(u),
        (false, true) => Parked::Wait(None),
        (false, false) if fits(b) => Parked::Wait(Some(b)),
        (false, false) => Parked::Replace(b),
    }
}

/// Whether a node's box is nothing but its content: no padding and no
/// border, so the box a picture is clipped to is the node's frame.
pub(super) fn plain_box(style: &exact_kernel::StyleProps) -> bool {
    use exact_kernel::Dimension;
    let none = |d: &Dimension| matches!(d, Dimension::Points(p) if *p == 0.0);
    style.object_position == exact_kernel::object::Position::default()
        && style.border_widths() == [0.0; 4]
        && none(&style.padding_top)
        && none(&style.padding_right)
        && none(&style.padding_bottom)
        && none(&style.padding_left)
}

/// Whether a view's box, resized, wants another decode: a raster's by its
/// longest side, an SVG picture's by either axis.
pub(super) fn resize_changes_view(
    header: png_decode::Header,
    view: &View,
    device_scale: f32,
) -> bool {
    let (previous, next) = (view.requested_for, view.desired);
    if header.is_svg() {
        if view.requested_device_scale != device_scale {
            return true;
        }
        let prev_ask = svg_picture::Ask {
            fit: view.requested_fit,
            scale: view.requested_scale,
        };
        return svg_picture::resize_changes(
            header,
            prev_ask,
            previous,
            svg_ask(view, view.scale),
            next,
        );
    }
    if view.rendering != view.requested_rendering {
        return true;
    }
    // The source's own samples serve every size; a thumbnail the budget
    // forced follows the box as `auto`'s does.
    let natural = header.metadata.natural;
    if view.rendering != exact_kernel::ImageRendering::Auto
        && view
            .request
            .is_some_and(|(_, full)| (full.width, full.height) == (natural.width, natural.height))
    {
        return false;
    }
    resize_changes_decode(
        header,
        drawn_size(header, previous, view.requested_fit, view.requested_scale),
        drawn_size(header, next, view.object_fit, view.scale),
    )
}

pub(super) fn resize_changes_decode(
    header: png_decode::Header,
    previous: (f32, f32),
    next: (f32, f32),
) -> bool {
    if previous == next {
        return false;
    }
    let (Ok(before), Ok(after)) = (
        plan(header, previous, SESSION_BYTES),
        plan(header, next, SESSION_BYTES),
    ) else {
        return false;
    };
    let before = before.pixels.width.max(before.pixels.height);
    let after = after.pixels.width.max(after.pixels.height);
    u64::from(after) * 4 > u64::from(before) * 5 || u64::from(after) * 2 < u64::from(before)
}
