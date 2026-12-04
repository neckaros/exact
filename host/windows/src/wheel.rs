//! Mouse notches use Windows preferences; precision deltas already name pixels.
use exact_painted::presenter::Scroller;
use exact_painted::Presenter;
use exact_runner::DataSource;
#[cfg(windows)]
use winit::event::MouseScrollDelta;

// WinUI ScrollPresenter's line-sized change, in logical pixels.
// https://github.com/microsoft/microsoft-ui-xaml/blob/main/controls/dev/ScrollPresenter/ScrollPresenter.cpp
pub(super) const LINE: f32 = 16.;

/// One `WM_MOUSEWHEEL` or `WM_MOUSEHWHEEL`, as winit gives it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Tick {
    /// Notches (winit's `LineDelta`, the message's distance over
    /// `WHEEL_DELTA`): a notched wheel's whole numbers, or a precision
    /// touchpad's or high-resolution wheel's fractions.
    Lines(f32, f32),
    /// Logical pixels, the web's sign (winit's `PixelDelta`).
    Pixels(f32, f32),
}
impl Tick {
    #[cfg(windows)]
    pub(super) fn of(delta: MouseScrollDelta, scale: f64) -> Self {
        match delta {
            MouseScrollDelta::LineDelta(x, y) => Self::Lines(x, y),
            MouseScrollDelta::PixelDelta(position) => {
                let (dx, dy) = pixels(position, scale);
                Self::Pixels(dx, dy)
            }
        }
    }
    fn kind(self) -> Kind {
        match self {
            Self::Lines(x, y) if whole_lines(x, y) => Kind::Notches,
            Self::Lines(..) => Kind::Fine,
            Self::Pixels(..) => Kind::Pixels,
        }
    }
    fn delta(self) -> (f32, f32) {
        match self {
            Self::Lines(x, y) | Self::Pixels(x, y) => (x, y),
        }
    }
}

/// How a run of ticks scrolls: a wheel's notches, fine ticks (taken for a
/// touchpad's: `whole_lines`), or pixels. A sum keeps its ticks' kind, so
/// fractions that add up to whole notches still rest as a touchpad's.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Notches,
    Fine,
    Pixels,
}

/// A wheel's ticks since the last frame, summed and applied once, at the
/// frame (#3125). Each tick's pass (the scrollers under the pointer, the
/// `wheel` event, the scroll) can take longer than the ticks come: at 100
/// notches a second on a large list, `WM_MOUSEWHEEL` queued without end and
/// Windows, which sends `WM_PAINT` only once the queue is empty, drew no
/// frame until the wheel stopped, then caught up for seconds. Summed, a
/// tick costs nothing until the frame, and the frame scrolls once.
///
/// A sum holds one run: ticks of one kind, turning each axis the same way,
/// under one scroller. Anything else is applied first, in order, so the
/// order of the person's acts holds: another kind of tick or a turn the
/// other way ([`Ticks::tick`]), the pointer leaving the scroller the run
/// scrolls ([`Ticks::moved`]), and any other input (the host flushes,
/// [`Ticks::flush`]). Where a node hears `wheel` or a canvas takes input
/// the ticks go one by one, as before: each is its own event.
#[derive(Debug, Default)]
pub(super) struct Ticks {
    run: Option<Run>,
}

#[derive(Debug)]
struct Run {
    /// Where the run's first tick was: the run scrolls what is there.
    at: (f32, f32),
    kind: Kind,
    sum: (f32, f32),
    /// The box of the scroller under `at`, in the viewport, looked up when
    /// the pointer first moves during the run: `None` before, and
    /// `Some(None)` for the page, which every point of the window is over.
    port: Option<Option<[f32; 4]>>,
}

impl Ticks {
    /// Whether ticks wait for the frame.
    pub(super) fn pending(&self) -> bool {
        self.run.is_some()
    }

    /// A tick at `at`: added to the run, or, after the run is applied, the
    /// start of a new one, or applied now where the ticks are heard one by
    /// one. `counts` are Windows' lines and characters per notch.
    pub(super) fn tick<D: DataSource>(
        &mut self,
        presenter: &mut Presenter<D>,
        at: (f32, f32),
        tick: Tick,
        counts: [u32; 2],
    ) {
        let (kind, (x, y)) = (tick.kind(), tick.delta());
        if x == 0. && y == 0. {
            return;
        }
        if let Some(run) = &mut self.run {
            let same = |a: f32, b: f32| a == 0. || b == 0. || (a > 0.) == (b > 0.);
            if run.kind == kind && same(run.sum.0, x) && same(run.sum.1, y) {
                run.sum = (run.sum.0 + x, run.sum.1 + y);
                return;
            }
            self.flush(presenter, counts);
        }
        if presenter.wheel_heard_at(at.0, at.1) {
            return apply(presenter, at, kind, (x, y), counts);
        }
        self.run = Some(Run {
            at,
            kind,
            sum: (x, y),
            port: None,
        });
    }

    /// The pointer moved to `to`: a run whose scroller it left is applied
    /// first, where it was.
    pub(super) fn moved<D: DataSource>(
        &mut self,
        presenter: &mut Presenter<D>,
        to: (f32, f32),
        counts: [u32; 2],
    ) {
        let Some(run) = &mut self.run else { return };
        let port = *run.port.get_or_insert_with(|| {
            let under = presenter.scrollers_at(run.at.0, run.at.1);
            under.chain.first().map(|s| s.port)
        });
        let inside = port.is_none_or(|[x, y, w, h]| {
            to.0 >= x && to.0 < x + w && to.1 >= y && to.1 < y + h
        });
        if !inside {
            self.flush(presenter, counts);
        }
    }

    /// Applies the run, if any: at the frame, and before any other input.
    pub(super) fn flush<D: DataSource>(&mut self, presenter: &mut Presenter<D>, counts: [u32; 2]) {
        if let Some(run) = self.run.take() {
            apply(presenter, run.at, run.kind, run.sum, counts);
        }
    }
}

fn apply<D: DataSource>(
    presenter: &mut Presenter<D>,
    at: (f32, f32),
    kind: Kind,
    delta: (f32, f32),
    counts: [u32; 2],
) {
    match kind {
        Kind::Pixels => presenter.touchpad_at(at.0, at.1, delta.0, delta.1),
        Kind::Notches | Kind::Fine => {
            dispatch_lines(presenter, at, delta, counts, kind == Kind::Fine)
        }
    }
}

fn dispatch_lines<D: DataSource>(
    presenter: &mut Presenter<D>,
    at: (f32, f32),
    (x, y): (f32, f32),
    counts: [u32; 2],
    touchpad: bool,
) {
    let chain = presenter.scrollers_at(at.0, at.1).chain;
    let (dx, dy) = notches((-x, -y), counts, &chain, presenter.viewport());
    if touchpad {
        presenter.touchpad_at(at.0, at.1, dx, dy);
    } else {
        presenter.wheel_at(at.0, at.1, dx, dy);
    }
}

// winit gives `WM_MOUSEWHEEL`'s distance in notches (it divides by
// `WHEEL_DELTA`). A notched wheel sends whole numbers and a precision touchpad
// mostly fractions, so a fraction is taken for a touchpad's tick and a whole
// number for a wheel's.
// https://learn.microsoft.com/windows/win32/inputdev/wm-mousewheel
// The message does not say which device sent it: a high-resolution wheel's
// fractions rest a snapping scroller as a touchpad's do, and a touchpad's tick
// of exactly a notch is read as a wheel's. Chromium tells the devices apart by
// reading the touchpad through Direct Manipulation.
fn whole_lines(x: f32, y: f32) -> bool {
    x.fract() == 0. && y.fract() == 0.
}

#[cfg(windows)]
fn pixels(at: winit::dpi::PhysicalPosition<f64>, scale: f64) -> (f32, f32) {
    ((-at.x / scale) as f32, (-at.y / scale) as f32)
}

#[allow(unsafe_code)]
#[cfg(windows)]
pub(super) fn preferences() -> [u32; 2] {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES,
    };
    [SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES].map(|setting| {
        let mut count = 3u32;
        // Read at the wheel event so a settings change also takes effect while
        // this window stays focused. These queries never modify the preference.
        unsafe {
            SystemParametersInfoW(setting, 0, (&mut count as *mut u32).cast(), 0);
        }
        count
    })
}

fn notches(
    delta: (f32, f32),
    counts: [u32; 2],
    chain: &[Scroller],
    viewport: (f32, f32),
) -> (f32, f32) {
    let delta = (
        if counts[0] == 0 { 0. } else { delta.0 },
        if counts[1] == 0 { 0. } else { delta.1 },
    );
    let takes = |enabled: bool, by: f32, offset: f32, max: f32| {
        enabled && ((by < 0. && offset > 0.) || (by > 0. && offset < max))
    };
    // The same innermost scroller takes the whole tick, including diagonal
    // input. At an edge, page-sized deltas use the next receiver's viewport.
    let port = chain
        .iter()
        .find(|s| {
            let dx = if s.from_right { -delta.0 } else { delta.0 };
            takes(s.axes.0, dx, s.offset.0, s.max.0)
                || takes(s.axes.1, delta.1, s.offset.1, s.max.1)
        })
        .map_or(viewport, |s| (s.port[2], s.port[3]));
    let step = |count: u32, page: f32| {
        // UINT_MAX is WHEEL_PAGESCROLL. Excessive line counts also mean one
        // page per notch; preserve fractions from high-resolution wheels.
        (count as f32 * LINE).min(page.max(0.))
    };
    (
        delta.0 * step(counts[0], port.0),
        delta.1 * step(counts[1], port.1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scroller(port: (f32, f32), max: (f32, f32), offset: (f32, f32)) -> Scroller {
        Scroller {
            id: 1,
            axes: (max.0 > 0., max.1 > 0.),
            min: (0., 0.),
            max,
            offset,
            from_right: false,
            port: [0., 0., port.0, port.1],
            node: false,
        }
    }

    #[test]
    fn fractional_notches_honor_independent_counts_and_disabled_axes() {
        let viewport = (800., 600.);
        assert_eq!(notches((0.25, -1.), [3, 5], &[], viewport), (12., -80.));
        assert_eq!(notches((1., 1.), [0, 0], &[], viewport), (0., 0.));
        assert_eq!(notches((1., 1.), [0, 2], &[], viewport), (0., 32.));
        assert_eq!(notches((1., 1.), [2, 0], &[], viewport), (32., 0.));
    }

    #[test]
    fn a_line_delta_is_whole_when_both_components_are_integers() {
        assert!(whole_lines(1., -2.));
        assert!(!whole_lines(1. / 12., 0.));
        assert!(!whole_lines(0., 0.25));
    }

    #[test]
    fn page_notches_follow_the_receiving_nested_viewport_and_direction() {
        let inner = scroller((200., 64.), (0., 240.), (0., 240.));
        let outer = scroller((800., 600.), (0., 1000.), (0., 0.));
        let chain = [inner, outer];
        let page = [u32::MAX; 2];
        assert_eq!(notches((0., -1.), page, &chain, (900., 700.)), (0., -64.));
        assert_eq!(notches((0., 1.), page, &chain, (900., 700.)), (0., 600.));
        assert_eq!(notches((0., -0.25), page, &chain, (900., 700.)), (0., -16.));
        assert_eq!(
            notches((0., -1.), [3, 100], &chain, (900., 700.)),
            (0., -64.)
        );
    }

    #[test]
    fn a_diagonal_tick_keeps_one_receivers_page_and_disabled_axes_do_not_claim_it() {
        let strip = scroller((200., 80.), (1000., 0.), (0., 0.));
        let outer = scroller((800., 600.), (0., 1000.), (0., 0.));
        let chain = [strip, outer];
        assert_eq!(
            notches((1., 1.), [u32::MAX; 2], &chain, (900., 700.)),
            (200., 80.)
        );
        assert_eq!(
            notches((1., 1.), [0, u32::MAX], &chain, (900., 700.)),
            (0., 600.)
        );
    }

    #[test]
    fn rtl_field_page_notches_use_the_receiver_at_each_physical_edge() {
        use exact_painted::{presenter::PainterChoice, Presenter};

        let source = format!(
            r#"component App
  view
    column testId="outer" width=800 height=160 overflow-x="auto"
      box width=3200 height=100
        input testId="editor" direction="rtl" overflow-x="auto" value="{}" margin-left=1400 width=200 height=64 appearance="none" font-size=16
"#,
            "אבגדהוזחטי ".repeat(12)
        );
        let plan = contract::compile(&source).unwrap().encode();
        let (mut p, error) = Presenter::boot_with(
            &plan,
            (),
            (1000., 200.),
            1.,
            Default::default(),
            PainterChoice::Cpu,
        )
        .unwrap();
        assert!(error.is_none(), "{error:?}");
        p.frame();
        let k = p.host().kernel();
        let id = k.node_by_key(k.find_by_test_id("editor")[0]).unwrap().id;
        let outer = k.node_by_key(k.find_by_test_id("outer")[0]).unwrap().id;
        p.scroll_to(outer, (1000., 0.));
        p.frame();
        let max = p.scrollers_at(420., 20.).chain[0].max.0;
        assert!(max > 500.);
        for (start, direction, step, field, parent) in [
            (0., 1., 800., 0., 1800.),
            (0., -1., -200., 200., 1000.),
            (max, -1., -800., max, 200.),
            (max, 1., 200., max - 200., 1000.),
        ] {
            p.scroll_to(id, (start, 0.));
            p.scroll_to(outer, (1000., 0.));
            p.frame();
            let chain = p.scrollers_at(420., 20.).chain;
            assert_eq!(chain[0].id, id);
            let delta = notches((direction, 0.), [u32::MAX; 2], &chain, p.viewport());
            assert_eq!(delta, (step, 0.), "start={start}, direction={direction}");
            p.wheel_at(420., 20., delta.0, delta.1);
            p.frame();
            assert_eq!(p.scroll_of(id), (field, 0.));
            assert_eq!(p.scroll_of(outer), (parent, 0.));
        }
    }

    #[test]
    fn fine_ticks_on_snap_scrollers_scroll_freely_and_settle_once() {
        use exact_painted::{presenter::PainterChoice, Presenter};

        let source = r#"component App
  view
    column width=400 height=900
      scroll testId="near" width=400 height=400 scroll-snap-type="y"
        column
          for i in [0, 1, 2, 3, 4] key=i
            view width=400 height=400 flex-shrink=0 scroll-snap-align="start"
      scroll testId="pager" width=400 height=400 scroll-snap-type="y mandatory"
        column
          for i in [0, 1, 2, 3, 4] key=i
            view width=400 height=400 flex-shrink=0 scroll-snap-align="start"
"#;
        let plan = contract::compile(source).unwrap().encode();
        let (mut p, error) = Presenter::boot_with(
            &plan,
            (),
            (400., 900.),
            1.,
            Default::default(),
            PainterChoice::Cpu,
        )
        .unwrap();
        assert!(error.is_none(), "{error:?}");
        p.frame();
        let near = {
            let k = p.host().kernel();
            k.node_by_key(k.find_by_test_id("near")[0]).unwrap().id
        };
        let pager = {
            let k = p.host().kernel();
            k.node_by_key(k.find_by_test_id("pager")[0]).unwrap().id
        };
        let mut t = p.host().now();
        let mut run = |id, y: f32, lines: f32, counts: [u32; 2], ticks: usize| -> (Vec<f32>, f32) {
            p.scroll_to(id, (0., 0.));
            p.frame();
            let mut seen = Vec::with_capacity(ticks);
            for _ in 0..ticks {
                t += 8.;
                p.advance(t);
                dispatch_lines(&mut p, (200., y), (0., -lines), counts, !whole_lines(0., -lines));
                p.frame();
                seen.push(p.scroll_of(id).1);
            }
            t += 100.;
            p.advance(t);
            p.frame();
            (seen, p.scroll_of(id).1)
        };
        // Proximity: 60 touchpad ticks (4 pt each) reach 240 and stay there.
        let (seen, rested) = run(near, 200., 1. / 12., [3, 3], 60);
        assert_eq!(seen.first().copied(), Some(4.));
        assert_eq!(seen.last().copied(), Some(240.));
        assert_eq!(rested, 240.);
        // Proximity: 6 notches at 1 line (16 pt each) reach 96 and stay there.
        let (seen, rested) = run(near, 200., 1., [1, 1], 6);
        assert_eq!(seen, [16., 32., 48., 64., 80., 96.]);
        assert_eq!(rested, 96.);
        // Proximity: 3 notches at 3 lines (48 pt each) move immediately.
        let (seen, rested) = run(near, 200., 1., [3, 3], 3);
        assert_eq!(seen, [48., 96., 144.]);
        assert_eq!(rested, 144.);
        // Mandatory: 60 touchpad ticks scroll freely to 240, then settle once to 400.
        let (seen, rested) = run(pager, 600., 1. / 12., [3, 3], 60);
        assert_eq!(seen.first().copied(), Some(4.));
        assert_eq!(seen.last().copied(), Some(240.));
        assert_eq!(rested, 400.);
        // Mandatory: a nudge of 5 touchpad ticks (20 pt) springs back to 0.
        let (seen, rested) = run(pager, 600., 1. / 12., [3, 3], 5);
        assert_eq!(seen, [4., 8., 12., 16., 20.]);
        assert_eq!(rested, 0.);
        // Mandatory: a touchpad tick as long as a notch (44 pt) is no notch.
        let (seen, rested) = run(pager, 600., 11. / 12., [3, 3], 1);
        assert_eq!(seen, [44.]);
        assert_eq!(rested, 0.);
        // Mandatory: 6 notches at 1 line scroll freely to 96, then settle once to 400.
        let (seen, rested) = run(pager, 600., 1., [1, 1], 6);
        assert_eq!(seen, [16., 32., 48., 64., 80., 96.]);
        assert_eq!(rested, 400.);
        // Mandatory: 3 notches at 3 lines advance one page per notch immediately.
        let (seen, rested) = run(pager, 600., 1., [3, 3], 3);
        assert_eq!(seen, [400., 800., 1200.]);
        assert_eq!(rested, 1200.);
    }

    /// Two lists side by side, the left one hearing `wheel` when `heard`.
    fn summing(heard: bool) -> exact_painted::Presenter<()> {
        use exact_painted::{presenter::PainterChoice, Presenter};

        let wheel = if heard { " wheel=heard" } else { "" };
        let source = format!(
            r#"component App
  state seen = ""
  action heard(e: WheelEvent)
    seen = `${{seen}} ${{e.deltaY}}`
  view
    column width=800 height=440
      row width=800 height=400
        scroll testId="left" width=400 height=400{wheel}
          box width=400 height=4000
        scroll testId="right" width=400 height=400
          box width=400 height=4000
      text seen testId="log" height=40
"#
        );
        let plan = contract::compile(&source).unwrap().encode();
        let (mut p, error) = Presenter::boot_with(
            &plan,
            (),
            (800., 440.),
            1.,
            Default::default(),
            PainterChoice::Cpu,
        )
        .unwrap();
        assert!(error.is_none(), "{error:?}");
        p.frame();
        p
    }

    fn node(p: &exact_painted::Presenter<()>, test_id: &str) -> u32 {
        let k = p.host().kernel();
        k.node_by_key(k.find_by_test_id(test_id)[0]).unwrap().id
    }

    fn log(p: &exact_painted::Presenter<()>) -> String {
        let k = p.host().kernel();
        let node = k.node_by_key(k.find_by_test_id("log")[0]).unwrap();
        let text = node.props.str(exact_kernel::PropId::Text);
        text.unwrap_or_default().to_string()
    }

    /// Ticks wait for the frame and scroll there once, as far as each one
    /// would have (#3125).
    #[test]
    fn a_frame_s_notches_scroll_once_as_far_as_each_would() {
        let mut p = summing(false);
        let left = node(&p, "left");
        let mut ticks = Ticks::default();
        for _ in 0..5 {
            ticks.tick(&mut p, (200., 200.), Tick::Lines(0., -1.), [3, 3]);
        }
        assert!(ticks.pending());
        assert_eq!(p.scroll_of(left), (0., 0.), "nothing before the frame");
        ticks.flush(&mut p, [3, 3]);
        p.frame();
        assert!(!ticks.pending());
        assert_eq!(p.scroll_of(left), (0., 240.), "5 notches of 3 lines");

        // The same five, one by one.
        let mut q = summing(false);
        for _ in 0..5 {
            dispatch_lines(&mut q, (200., 200.), (0., -1.), [3, 3], false);
            q.frame();
        }
        assert_eq!(q.scroll_of(node(&q, "left")), p.scroll_of(left));

        // Pixels sum as pixels.
        let mut ticks = Ticks::default();
        for _ in 0..4 {
            ticks.tick(&mut p, (200., 200.), Tick::Pixels(0., 10.5), [3, 3]);
        }
        ticks.flush(&mut p, [3, 3]);
        p.frame();
        assert_eq!(p.scroll_of(left), (0., 282.));
    }

    /// A turn the other way, another kind of tick, or the pointer leaving
    /// the scroller applies the run first, so the order of the acts holds.
    #[test]
    fn a_run_ends_before_what_comes_after_it() {
        let mut p = summing(false);
        let (left, right) = (node(&p, "left"), node(&p, "right"));
        let mut ticks = Ticks::default();
        ticks.tick(&mut p, (200., 200.), Tick::Lines(0., -1.), [3, 3]);
        ticks.tick(&mut p, (200., 200.), Tick::Lines(0., -1.), [3, 3]);
        // Back up: the two down are applied, then the one up waits.
        ticks.tick(&mut p, (200., 200.), Tick::Lines(0., 1.), [3, 3]);
        p.frame();
        assert_eq!(p.scroll_of(left), (0., 96.));
        ticks.flush(&mut p, [3, 3]);
        p.frame();
        assert_eq!(p.scroll_of(left), (0., 48.));

        // A pixel tick after a notch: the notch first.
        ticks.tick(&mut p, (200., 200.), Tick::Lines(0., -1.), [3, 3]);
        ticks.tick(&mut p, (200., 200.), Tick::Pixels(0., 2.), [3, 3]);
        p.frame();
        assert_eq!(p.scroll_of(left), (0., 96.));
        ticks.flush(&mut p, [3, 3]);
        p.frame();
        assert_eq!(p.scroll_of(left), (0., 98.));

        // A move inside the list keeps the run; one to the other list
        // applies it where it was turned.
        ticks.tick(&mut p, (200., 200.), Tick::Lines(0., -1.), [3, 3]);
        ticks.moved(&mut p, (300., 250.), [3, 3]);
        assert!(ticks.pending());
        ticks.moved(&mut p, (600., 250.), [3, 3]);
        assert!(!ticks.pending());
        ticks.tick(&mut p, (600., 250.), Tick::Lines(0., -1.), [3, 3]);
        ticks.flush(&mut p, [3, 3]);
        p.frame();
        assert_eq!(p.scroll_of(left), (0., 146.));
        assert_eq!(p.scroll_of(right), (0., 48.));
    }

    /// Where a node hears `wheel`, each tick is its own event, at once.
    #[test]
    fn a_heard_wheel_gets_each_tick() {
        let mut p = summing(true);
        let left = node(&p, "left");
        let mut ticks = Ticks::default();
        for _ in 0..3 {
            ticks.tick(&mut p, (200., 200.), Tick::Lines(0., -1.), [3, 3]);
            assert!(!ticks.pending());
        }
        p.frame();
        assert_eq!(log(&p), " 48 48 48");
        assert_eq!(p.scroll_of(left), (0., 144.));
        // The list beside it, which nothing hears, sums.
        ticks.tick(&mut p, (600., 200.), Tick::Lines(0., -1.), [3, 3]);
        assert!(ticks.pending());
    }

    /// Fine ticks that add up to whole notches still rest as a touchpad's:
    /// on a mandatory pager, 16 pt springs back where a notch would turn
    /// the page.
    #[test]
    fn summed_fine_ticks_stay_a_touchpad_s() {
        use exact_painted::{presenter::PainterChoice, Presenter};

        let source = r#"component App
  view
    scroll testId="pager" width=400 height=400 scroll-snap-type="y mandatory"
      column
        for i in [0, 1, 2, 3, 4] key=i
          view width=400 height=400 flex-shrink=0 scroll-snap-align="start"
"#;
        let plan = contract::compile(source).unwrap().encode();
        let rest = |tick: Tick, times: usize| {
            let (mut p, _) = Presenter::boot_with(
                &plan,
                (),
                (400., 400.),
                1.,
                Default::default(),
                PainterChoice::Cpu,
            )
            .unwrap();
            p.frame();
            let pager = node(&p, "pager");
            let mut t = p.host().now();
            let mut ticks = Ticks::default();
            for _ in 0..times {
                ticks.tick(&mut p, (200., 200.), tick, [1, 1]);
            }
            ticks.flush(&mut p, [1, 1]);
            t += 8.;
            p.advance(t);
            p.frame();
            t += 100.;
            p.advance(t);
            p.frame();
            p.scroll_of(pager).1
        };
        assert_eq!(rest(Tick::Lines(0., -1. / 12.), 12), 0.);
        assert_eq!(rest(Tick::Lines(0., -1.), 1), 400.);
    }

    #[cfg(windows)]
    #[test]
    fn precision_wheels_preserve_distance_at_each_display_scale() {
        for scale in [1., 1.25, 1.5, 2.] {
            assert_eq!(
                pixels(
                    winit::dpi::PhysicalPosition::new(3.5 * scale, -12.25 * scale),
                    scale
                ),
                (-3.5, 12.25)
            );
        }
    }
}
