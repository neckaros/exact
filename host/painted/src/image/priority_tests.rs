//! Viewport-order priority tests across scoring, decode demand, header
//! inspection, remote download queues, and off-window cancellation.
use super::*;
use crate::image::order::{
    pack, score_rect, Placement, RANK_AHEAD_BASE, RANK_BEHIND_BASE, RANK_FILLS_SCREEN,
    RANK_ON_SCREEN_MAX, RANK_UNPLACED,
};
use crate::image::remote::{Downloads, Policy};
use crate::image::workers::{Backend, Workers};
use exact_kernel::{AxisOffer, Dimension, Offer, Op, StyleId, StyleProps};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

const SETTLED: Duration = Duration::from_secs(30);

fn encoded_png(w: u32, h: u32, color: [u8; 4]) -> Arc<[u8]> {
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, w, h);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().unwrap();
    let row: Vec<_> = (0..w).flat_map(|_| color).collect();
    let mut stream = writer.stream_writer().unwrap();
    for _ in 0..h {
        stream.write_all(&row).unwrap();
    }
    stream.finish().unwrap();
    writer.finish().unwrap();
    data.into()
}

fn kernel_with_sources(sources: &[&str]) -> Kernel {
    let mut k = Kernel::with_monospace();
    let mut ops = Vec::new();
    for (i, src) in sources.iter().enumerate() {
        let id = (i + 1) as u32;
        ops.push(Op::CreateView {
            id,
            node_type: NodeType::Image,
        });
        ops.push(Op::SetProp {
            id,
            prop: PropId::ImageSource,
            value: (*src).into(),
        });
        ops.push(Op::AttachRoot { id });
    }
    k.apply(0, 1, &ops).unwrap();
    k
}

#[test]
fn score_rect_orders_on_screen_ahead_behind_and_unplaced() {
    let vp = (400., 800.);
    // Band 0: fills screen beats center, center beats edge.
    let (on_fill, r_fill) = score_rect((0., 0., 400., 500.), None, vp, (0., 0.));
    let (on_center, r_center) = score_rect((150., 350., 100., 100.), None, vp, (0., 0.));
    let (on_edge, r_edge) = score_rect((0., 0., 100., 100.), None, vp, (0., 0.));
    assert!(on_fill && on_center && on_edge);
    assert_eq!(r_fill, RANK_FILLS_SCREEN);
    assert!(r_fill < r_center && r_center < r_edge && r_edge <= RANK_ON_SCREEN_MAX);

    // At rest: all off-screen items land in Band 1 ordered by edge distance.
    let (on_above, r_above_rest) = score_rect((0., -150., 100., 100.), None, vp, (0., 0.));
    let (on_below, r_below_rest) = score_rect((0., 920., 100., 100.), None, vp, (0., 0.));
    assert!(!on_above && !on_below);
    assert!((RANK_AHEAD_BASE..RANK_BEHIND_BASE).contains(&r_above_rest));
    assert!((RANK_AHEAD_BASE..RANK_BEHIND_BASE).contains(&r_below_rest));
    assert!(
        r_above_rest < r_below_rest,
        "at rest, closer edge (50pt) beats farther edge (120pt)"
    );

    // Scrolling down (travel_y > 0): below is ahead (Band 1), above is behind (Band 2).
    let (_, r_above_down) = score_rect((0., -100., 100., 100.), None, vp, (0., 50.));
    let (_, r_below_down) = score_rect((0., 800., 100., 100.), None, vp, (0., 50.));
    assert!(
        (RANK_AHEAD_BASE..RANK_BEHIND_BASE).contains(&r_below_down),
        "edge-touching row below is ahead"
    );
    assert!(
        (RANK_BEHIND_BASE..RANK_UNPLACED).contains(&r_above_down),
        "edge-touching row above is behind"
    );
    assert!(r_below_down < r_above_down);

    // Scrolling up (travel_y < 0): reverses ahead vs behind.
    let (_, r_above_up) = score_rect((0., -100., 100., 100.), None, vp, (0., -50.));
    let (_, r_below_up) = score_rect((0., 800., 100., 100.), None, vp, (0., -50.));
    assert!((RANK_AHEAD_BASE..RANK_BEHIND_BASE).contains(&r_above_up));
    assert!((RANK_BEHIND_BASE..RANK_UNPLACED).contains(&r_below_up));

    // Horizontally off-screen item inside viewport y range is not falsely marked behind during vertical scroll.
    let (on_horiz, r_horiz) = score_rect((500., 100., 100., 100.), None, vp, (0., 50.));
    assert!(!on_horiz);
    assert!((RANK_AHEAD_BASE..RANK_BEHIND_BASE).contains(&r_horiz));

    // Clipped out by an inner scroller's clip rect: not on screen even though inside outer viewport.
    let (on_clipped, r_clipped) = score_rect(
        (250., 100., 100., 100.),
        Some((0., 0., 200., 400.)),
        vp,
        (10., 0.),
    );
    assert!(!on_clipped);
    assert_eq!(r_clipped, RANK_AHEAD_BASE + 50);
}

#[test]
fn off_screen_views_submit_overscan_and_promote_to_visible_in_place() {
    let bytes = encoded_png(16, 16, [20, 80, 200, 255]);
    let assets = Assets::selected(PathBuf::new(), Arc::new(move |_| Ok(Some(bytes.clone()))));
    let gate = Gate::with_limits(1, exact_raster::DELIVERY_CELLS);
    let workers = Workers::isolated(gate.clone());
    let backend = Backend::for_workers_local(&workers);
    let mut images = Images::make(assets, backend.clone());
    let mut k = kernel_with_sources(&["off.png", "on.png"]);
    let mut style = StyleProps::default().with_rows(|r| {
        r.width = Dimension::Points(100.);
        r.height = Dimension::Points(100.);
    });
    style.mask.set(StyleId::Width);
    style.mask.set(StyleId::Height);
    k.apply(
        1,
        2,
        &[Op::SetStyle {
            id: 2,
            patch: Box::new(style),
        }],
    )
    .unwrap();
    k.compute_layout(
        2,
        Offer {
            width: AxisOffer::Definite(300.),
            height: AxisOffer::Definite(400.),
        },
    )
    .unwrap();
    images.screen = (300., 400.);

    // Hold the sole decode slot so queued demands stay inspectable in the gate.
    let blocker_session = gate.session();
    let blocker = blocker_session
        .request(Demand {
            view: ViewKey {
                view: 999,
                generation: 999,
            },
            key: RasterKey {
                source: 999,
                generation: 999,
                pixels: PixelSize {
                    width: 4,
                    height: 4,
                },
                variant: exact_raster::variant::SRGB8,
                crop: exact_raster::Crop::default(),
            },
            metadata: exact_raster::Metadata {
                natural: PixelSize {
                    width: 4,
                    height: 4,
                },
                encoded_bytes: 16,
                header_bytes: 16,
            },
            cost: exact_raster::DecodeCost::checked(16, 4, 0, 0).unwrap(),
            priority: Priority::Visible,
            rank: 0,
        })
        .unwrap();
    let held_permit = gate.next_decode().unwrap();

    // View 1 is off-screen. View 2's thumbnail zooms large enough to fill the screen.
    images.sync_placed(&k, &k.roots(), 1., &|id| {
        if id == 1 {
            Placement {
                visible: true,
                on_screen: false,
                rank: RANK_AHEAD_BASE + 300,
                zoom: 1.,
                shown: None,
            }
        } else {
            Placement {
                visible: true,
                on_screen: true,
                rank: 50,
                zoom: 4.,
                shown: None,
            }
        }
    });
    assert!(backend.prepare());
    assert!(backend.prepare());
    images.poll();

    let d1 = images.views[&1].requested_demand.expect("view 1 demand");
    let d2 = images.views[&2].requested_demand.expect("view 2 demand");
    let r1 = images.views[&1].request.unwrap().0;
    assert_eq!(d1.priority, Priority::Overscan);
    assert_eq!(d1.rank, RANK_AHEAD_BASE + 300);
    assert_eq!(d2.priority, Priority::Visible);
    assert_eq!(d2.rank, 50);
    assert_eq!(
        images.source_orders[&d2.key.source],
        pack(Priority::Visible, 50)
    );

    // Scroll view 1 onto the center of the screen: demand promotes in place without
    // replacing its RequestId, and beats view 2 at decode admission.
    images.sync_placed(&k, &k.roots(), 1., &|id| {
        if id == 1 {
            Placement {
                visible: true,
                on_screen: true,
                rank: 5,
                zoom: 1.,
                shown: None,
            }
        } else {
            Placement {
                visible: true,
                on_screen: true,
                rank: 50,
                zoom: 4.,
                shown: None,
            }
        }
    });
    assert_eq!(images.views[&1].request.unwrap().0, r1, "in-place update");
    assert_eq!(
        images.views[&1].requested_demand.unwrap().priority,
        Priority::Visible
    );
    assert_eq!(images.views[&1].requested_demand.unwrap().rank, 5);

    drop(held_permit);
    blocker_session.cancel(blocker);
    let first = gate.next_decode().unwrap();
    assert_eq!(
        first.key().source,
        d1.key.source,
        "promoted view 1 decodes before view 2"
    );
    drop(first);
    let second = gate.next_decode().unwrap();
    assert_eq!(second.key().source, d2.key.source);
    drop(second);
}

#[test]
fn backend_prepare_inspects_sources_in_viewport_order() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let bytes = encoded_png(4, 4, [10, 20, 30, 255]);
    let assets = Arc::new(Assets::selected(
        PathBuf::new(),
        Arc::new(move |name| {
            log.lock().unwrap().push(name.to_owned());
            Ok(Some(bytes.clone()))
        }),
    ));
    let workers = Workers::isolated(Gate::with_limits(1, exact_raster::DELIVERY_CELLS));
    let backend = Backend::for_workers_local(&workers);
    let generation = backend.generation();

    // Enqueue in reverse priority order: behind, far ahead, near ahead, on-screen.
    let s1 = backend
        .source_ranked(
            generation,
            "behind",
            &assets,
            false,
            pack(Priority::Overscan, RANK_BEHIND_BASE + 100),
        )
        .unwrap();
    let s2 = backend
        .source_ranked(
            generation,
            "far-ahead",
            &assets,
            false,
            pack(Priority::Overscan, RANK_AHEAD_BASE + 400),
        )
        .unwrap();
    let s3 = backend
        .source_ranked(
            generation,
            "near-ahead",
            &assets,
            false,
            pack(Priority::Overscan, RANK_AHEAD_BASE + 20),
        )
        .unwrap();
    let s4 = backend
        .source_ranked(
            generation,
            "on-screen",
            &assets,
            false,
            pack(Priority::Visible, 10),
        )
        .unwrap();

    for _ in 0..4 {
        assert!(backend.prepare());
    }
    assert!(!backend.prepare());
    assert_eq!(
        *seen.lock().unwrap(),
        ["on-screen", "near-ahead", "far-ahead", "behind"]
    );
    drop((s1, s2, s3, s4));

    // Dynamic reprioritization before prepare moves a later-created source first.
    seen.lock().unwrap().clear();
    let a = backend
        .source_ranked(
            generation,
            "older-behind",
            &assets,
            false,
            pack(Priority::Overscan, RANK_BEHIND_BASE + 50),
        )
        .unwrap();
    let b = backend
        .source_ranked(
            generation,
            "newer-promoted",
            &assets,
            false,
            pack(Priority::Overscan, RANK_BEHIND_BASE + 200),
        )
        .unwrap();
    b.set_order(pack(Priority::Visible, 1));
    assert!(backend.prepare());
    assert!(backend.prepare());
    assert_eq!(*seen.lock().unwrap(), ["newer-promoted", "older-behind"]);
    drop((a, b));
}

#[test]
fn remote_downloads_pop_in_viewport_order_and_reprioritize_dynamically() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let (arrivals_tx, arrivals_rx) = mpsc::channel();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if done.load(Ordering::Relaxed) {
                break;
            }
            let log = log.clone();
            let arrivals_tx = arrivals_tx.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .trim_start_matches('/')
                    .to_owned();
                let mut header = String::new();
                while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                    header.clear();
                }
                log.lock().unwrap().push(path.clone());
                let _ = arrivals_tx.send(path);
                // Hold the socket silent until the client aborts it.
                let mut buf = [0u8; 16];
                while reader.read(&mut buf).is_ok_and(|n| n > 0) {}
            });
        }
    });

    let downloads = Downloads::new(Policy::default());
    // Occupy all 6 download threads.
    let mut busy: VecDeque<_> = (0..6)
        .map(|n| {
            downloads
                .load(&format!("{origin}/busy{n}"), false, || {})
                .unwrap()
        })
        .collect();
    for _ in 0..6 {
        arrivals_rx.recv_timeout(SETTLED).expect("busy thread");
    }

    // Queue ordinary jobs in reverse viewport order, plus a tie and a promoted job.
    let behind = downloads
        .load_ranked(
            &format!("{origin}/behind"),
            false,
            pack(Priority::Overscan, RANK_BEHIND_BASE + 100),
            || {},
        )
        .unwrap();
    let far_ahead = downloads
        .load_ranked(
            &format!("{origin}/far-ahead"),
            false,
            pack(Priority::Overscan, RANK_AHEAD_BASE + 400),
            || {},
        )
        .unwrap();
    let promoted = downloads
        .load_ranked(
            &format!("{origin}/promoted"),
            false,
            pack(Priority::Overscan, RANK_BEHIND_BASE + 500),
            || {},
        )
        .unwrap();
    let vis_first = downloads
        .load_ranked(
            &format!("{origin}/vis-first"),
            false,
            pack(Priority::Visible, 40),
            || {},
        )
        .unwrap();
    let vis_second = downloads
        .load_ranked(
            &format!("{origin}/vis-second"),
            false,
            pack(Priority::Visible, 40),
            || {},
        )
        .unwrap();
    // Scroll brings `promoted` to the viewport center before threads free.
    promoted.set_order(pack(Priority::Visible, 5));

    let mut popped = Vec::new();
    for _ in 0..5 {
        drop(busy.pop_front());
        popped.push(arrivals_rx.recv_timeout(SETTLED).expect("next download"));
    }
    assert_eq!(
        popped,
        ["promoted", "vis-first", "vis-second", "far-ahead", "behind"],
        "lowest packed order pops first, equal ranks keep FIFO order"
    );

    stop.store(true, Ordering::Relaxed);
    drop((busy, behind, far_ahead, promoted, vis_first, vis_second));
}

#[test]
fn leaving_visible_cancels_in_flight_remote_download_only_for_last_user() {
    let (arrivals_tx, arrivals_rx) = mpsc::channel();
    let (closes_tx, closes_rx) = mpsc::channel();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let arrivals_tx = arrivals_tx.clone();
            let closes_tx = closes_tx.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let mut header = String::new();
                while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                    header.clear();
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 100000\r\nconnection: close\r\n\r\nhello",
                );
                let _ = arrivals_tx.send(());
                let mut buf = [0u8; 16];
                while reader.read(&mut buf).is_ok_and(|n| n > 0) {}
                let _ = closes_tx.send(());
            });
        }
    });

    let url = format!("{origin}/slow.png");
    let k = kernel_with_sources(&[&url, &url]);
    let mut images = Images::with_assets(Assets::embedded(PathBuf::new()));
    images.sync_visible(&k, &k.roots(), 1., |_| true);
    arrivals_rx.recv_timeout(SETTLED).expect("request started");

    // View 1 leaves `visible` while view 2 still needs the URL: download stays alive.
    images.sync_visible(&k, &k.roots(), 1., |id| id == 2);
    assert!(images.views[&1].source_id.is_none());
    assert!(images.views[&2].source_id.is_some());
    assert!(closes_rx.recv_timeout(Duration::from_millis(80)).is_err());

    // View 2 leaves `visible` too: last owner drops and aborts the socket immediately.
    images.sync_visible(&k, &k.roots(), 1., |_| false);
    assert!(images.views[&2].source_id.is_none());
    assert!(!images.pending());
    closes_rx
        .recv_timeout(SETTLED)
        .expect("last off-window view cancels in-flight remote download");
}

#[test]
fn presenter_scroll_direction_ranks_ahead_rows_before_behind_rows() {
    use crate::presenter::{PainterChoice, Presenter};
    let source = r#"component App
  view
    scroll width=200 height=200 testId="list"
      column width=200
        image "a.png" width=100 height=100 flex-shrink=0 testId="above"
        image "b.png" width=100 height=100 flex-shrink=0 testId="mid"
        image "c.png" width=100 height=100 flex-shrink=0 testId="mid2"
        image "d.png" width=100 height=100 flex-shrink=0 testId="below"
"#;
    let (mut p, error) = Presenter::boot_with_fixture_fonts(
        &crate::test_plan(source),
        (),
        (200., 200.),
        1.,
        PathBuf::new(),
        PainterChoice::Cpu,
    )
    .unwrap();
    assert!(error.is_none(), "{error:?}");
    p.frame();
    let id = |p: &Presenter<()>, tid: &str| {
        let k = p.host().kernel();
        k.node_by_key(k.find_by_test_id(tid)[0]).unwrap().id
    };
    let list = id(&p, "list");
    let above = id(&p, "above");
    let mid = id(&p, "mid");
    let below = id(&p, "below");

    // Scroll down by 100pt so `above` is at y=-100..0 (behind), `mid` is at y=0..100 (on-screen),
    // and `below` is at y=200..300 (ahead).
    p.scroll_to(list, (0., 100.)).unwrap();
    p.frame();

    let v_above = &p.images().views[&above];
    let v_mid = &p.images().views[&mid];
    let v_below = &p.images().views[&below];
    assert!(v_mid.on_screen && v_mid.rank <= RANK_ON_SCREEN_MAX);
    assert!(!v_below.on_screen);
    assert!(!v_above.on_screen);
    assert!(
        v_below.rank >= RANK_AHEAD_BASE && v_below.rank < RANK_BEHIND_BASE,
        "below row is ahead: {}",
        v_below.rank
    );
    assert!(
        v_above.rank >= RANK_BEHIND_BASE && v_above.rank < RANK_UNPLACED,
        "above row is behind: {}",
        v_above.rank
    );
    assert!(v_mid.rank < v_below.rank && v_below.rank < v_above.rank);
}
