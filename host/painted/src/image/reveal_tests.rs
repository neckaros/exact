//! LLP 1145 D6 on the painted host: read-only geometry walk, ready-pixel
//! delivery, bounded 4 ms discrete-input waits for `decoding="sync"`, shared
//! per-frame allowance, caps/exclusions, and expired reveal slot release.
use super::*;
use crate::image::reveal::RevealCause;
use crate::image::workers::Workers;
use crate::presenter::PainterChoice;
use crate::Presenter;
use exact_kernel::{Op, PropId, StyleId, StyleProps};
use exact_raster::{PENDING_JOBS, REVEAL_PENDING_JOBS, REVEAL_WAIT_LIMIT_MS};

/// The allowance of a reveal whose test waits for a picture to land: the wait ends
/// when it lands, and this stops only a hang. The process's decoders serve every test
/// running beside it, so whether one lands a picture within 4 ms depends on the
/// machine's load.
const HANG: Duration = Duration::from_secs(60);

fn encoded_png(w: u32, h: u32) -> Arc<[u8]> {
    let mut pix = tiny_skia::Pixmap::new(w, h).unwrap();
    pix.fill(tiny_skia::Color::from_rgba8(24, 152, 188, 255));
    pix.encode_png().unwrap().into()
}

fn data_png(w: u32, h: u32) -> String {
    use base64::Engine;
    let bytes = encoded_png(w, h);
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    )
}

fn data_svg() -> String {
    use base64::Engine;
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="red"/></svg>"#;
    format!(
        "data:image/svg+xml;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(svg)
    )
}

fn data_animated_gif() -> String {
    use base64::Engine;
    // Minimal 1x1 2-frame GIF89a.
    let gif: &[u8] = &[
        b'G', b'I', b'F', b'8', b'9', b'a', 1, 0, 1, 0, 0x80, 0, 0, 0, 0, 0, 255, 255, 255, 0x21,
        0xF9, 4, 0, 10, 0, 0, 0, 0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 1, 0, 0x21, 0xF9, 4,
        0, 10, 0, 0, 0, 0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 1, 0, 0x3B,
    ];
    format!(
        "data:image/gif;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(gif)
    )
}

fn assets_from(f: impl Fn(&str) -> Arc<[u8]> + Send + Sync + 'static) -> Assets {
    Assets::selected(PathBuf::new(), Arc::new(move |name| Ok(Some(f(name)))))
}

fn find_id(p: &Presenter<()>, test_id: &str) -> ViewId {
    let k = p.host().kernel();
    let roots = p.host().roots();
    k.preorder_where(&roots, |_, props| {
        props.str(PropId::TestId) == Some(test_id)
    })
    .into_iter()
    .next()
    .unwrap_or_else(|| panic!("missing testId {test_id}"))
}

#[test]
fn discrete_press_reveal_waits_and_paints_sync_thumbnail_in_same_frame() {
    let thumb = data_png(4, 4);
    let source = format!(
        r#"component App
  state shown = false
  action reveal
    shown = true
  view
    column width=300 height=300
      button "Show" press=reveal testId="show" width=100 height=40
      box display=(shown ? "flex" : "none") width=200 height=200
        image "{thumb}" decoding="sync" width=48 height=48 testId="pic"
"#
    );
    let (mut p, err) = Presenter::boot_with_fixture_fonts(
        &crate::test_plan(&source),
        (),
        (300., 300.),
        1.,
        PathBuf::new(),
        PainterChoice::Cpu,
    )
    .unwrap();
    assert!(err.is_none(), "{err:?}");

    // First frame (boot) never waits.
    let _ = p.frame();
    let diag0 = p.images().diagnostics();
    assert_eq!(diag0["reveal"]["waits"], 0, "boot frame must not wait");

    // Discrete press reveals the `decoding="sync"` thumbnail: the reveal's wait
    // lands it before paint, so the very first frame draws it.
    p.images_mut().reveal.wait_limit = Some(HANG);
    let btn = find_id(&p, "show");
    p.tap(btn).unwrap();
    let frame = p.frame();
    let pic = find_id(&p, "pic");
    let diag1 = p.images().diagnostics();
    assert!(
        p.images().bitmaps.contains_key(&pic),
        "sync thumbnail should have pixels in the reveal frame; diag={diag1}"
    );
    let px = frame.pixel(24, 64).expect("painted thumbnail pixel");
    assert_eq!(
        (px.red(), px.green(), px.blue(), px.alpha()),
        (24, 152, 188, 255),
        "painted frame itself should contain the sync thumbnail pixels; diag={diag1}"
    );

    // Cold-start direct reveal wait (no prior sync_images head start) must arm
    // the barrier, decode on workers, and land pixels in-frame.
    let mut k = Kernel::with_monospace();
    let mut fixed = StyleProps::default();
    fixed.width = exact_kernel::Dimension::Points(16.);
    fixed.height = exact_kernel::Dimension::Points(16.);
    fixed.mask.set(StyleId::Width);
    fixed.mask.set(StyleId::Height);
    k.apply(
        0,
        1,
        &[
            Op::CreateView {
                id: 1,
                node_type: NodeType::View,
            },
            Op::CreateView {
                id: 2,
                node_type: NodeType::Image,
            },
            Op::SetProp {
                id: 2,
                prop: PropId::ImageSource,
                value: "cold-sync.png".into(),
            },
            Op::SetProp {
                id: 2,
                prop: PropId::Decoding,
                value: "sync".into(),
            },
            Op::SetStyle {
                id: 2,
                patch: Box::new(fixed),
            },
            Op::SetChildren {
                id: 1,
                children: vec![2],
            },
            Op::AttachRoot { id: 1 },
        ],
    )
    .unwrap();
    k.compute_layout(1, exact_kernel::Offer::definite(200., 200.))
        .unwrap();
    let tiny = encoded_png(4, 4);
    let mut images = Images::local(assets_from(move |_| tiny.clone()));
    images.reveal.wait_limit = Some(HANG);
    images.frame_submitted();
    images.begin_reveal(RevealCause::Key);
    let walk = crate::paint::reveal_walk::RevealWalk {
        pictures: vec![crate::paint::reveal_walk::VisiblePicture {
            id: 2,
            rect: (0., 0., 16., 16.),
            clip: None,
            on_screen: true,
            rank: 1,
            zoom: 1.0,
            decoding_sync: true,
            depends_on_natural_size: false,
        }],
        walk_us: 4.0,
    };
    let (_, _) = images.prepare_reveal_before_paint(&k, &walk, 1.0, false, false, false);
    assert!(
        images.bitmaps.contains_key(&2),
        "the reveal wait must take a cold sync thumbnail's pixels; diag={}",
        images.diagnostics()
    );
    assert_eq!(images.reveal.waits, 1);
    assert_eq!(images.reveal.last_landed, 1);
}

#[test]
fn first_frame_geometry_screenshot_timer_and_scroll_never_wait() {
    let thumb = data_png(32, 32);
    let source = format!(
        r#"component App
  state shown = false
  action reveal
    shown = true
  view
    column width=300 height=300
      button "Show" press=reveal testId="show" width=100 height=40
      image "{thumb}" decoding="sync" width=32 height=32 testId="boot_pic"
      box display=(shown ? "flex" : "none") width=100 height=100
        image "{thumb}" decoding="sync" width=32 height=32 testId="late_pic"
"#
    );
    let (mut p, err) = Presenter::boot_with_fixture_fonts(
        &crate::test_plan(&source),
        (),
        (300., 300.),
        1.,
        PathBuf::new(),
        PainterChoice::Cpu,
    )
    .unwrap();
    assert!(err.is_none(), "{err:?}");

    // Geometry query never waits and never marks first visible frame painted.
    let _ = p.frame_for(crate::paint::FrameTarget::Geometry);
    assert_eq!(p.images().diagnostics()["reveal"]["waits"], 0);
    assert!(!p.images().reveal.first_visible_frame_painted);

    // Screenshot on first frame takes ready pixels only and never waits.
    let tmp = std::env::temp_dir().join(format!("exact-d6-shot-{}.png", std::process::id()));
    let _ = p.screenshot(tmp.to_str().unwrap()).unwrap();
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(p.images().diagnostics()["reveal"]["waits"], 0);

    // First real frame never waits.
    let _ = p.frame();
    assert_eq!(p.images().diagnostics()["reveal"]["waits"], 0);
    assert!(p.images().reveal.first_visible_frame_painted);

    // Press followed by scroll start cancels the unpresented reveal before paint.
    let btn = find_id(&p, "show");
    p.tap(btn).unwrap();
    p.wheel_at(150., 150., 0., 20.);
    let _ = p.frame();
    assert_eq!(
        p.images().diagnostics()["reveal"]["waits"],
        0,
        "starting a scroll cancels an unpresented reveal"
    );
}

#[test]
fn read_only_walk_respects_display_none_clip_and_transform_without_mutating_painter() {
    let thumb = data_png(24, 24);
    let source = format!(
        r#"component App
  view
    column width=200 height=200
      image "{thumb}" decoding="sync" width=24 height=24 testId="vis"
      box display="none" width=24 height=24
        image "{thumb}" decoding="sync" width=24 height=24 testId="none"
      box width=40 height=40 overflow="hidden"
        box width=40 height=200
          image "{thumb}" decoding="sync" width=24 height=24 margin-top=100 testId="clipped"
      box transform="translateX(500px)" width=24 height=24
        image "{thumb}" decoding="sync" width=24 height=24 testId="offscreen_tx"
"#
    );
    let (p, err) = Presenter::boot_with_fixture_fonts(
        &crate::test_plan(&source),
        (),
        (200., 200.),
        1.,
        PathBuf::new(),
        PainterChoice::Cpu,
    )
    .unwrap();
    assert!(err.is_none(), "{err:?}");

    let rank_passes_before = p.brush.rank_passes;
    let roots = p.host().roots();
    let scroll = BTreeMap::new();
    let host = p.host();
    let hidden = |id: ViewId| host.route_visibility(id).0;
    let presented = |id: ViewId| host.presented(id);
    let clips = |id: ViewId| host.presented_clip(id);
    let scene = crate::paint::reveal_walk::RevealScene {
        kernel: host.kernel(),
        hidden: &hidden,
        roots: &roots,
        presented: &presented,
        clips: &clips,
        scroll: &scroll,
        page: (0.0, 0.0),
        viewport: (200.0, 200.0),
    };
    let walked = crate::paint::reveal_walk::walk(&p.brush, &scene);
    assert_eq!(
        p.brush.rank_passes, rank_passes_before,
        "read-only walk mutates no painter state"
    );

    let vis = find_id(&p, "vis");
    let none = find_id(&p, "none");
    let clipped = find_id(&p, "clipped");
    let offscreen_tx = find_id(&p, "offscreen_tx");

    let by_id: BTreeMap<ViewId, _> = walked.pictures.iter().map(|pic| (pic.id, *pic)).collect();
    assert!(by_id
        .get(&vis)
        .is_some_and(|pic| pic.on_screen && pic.decoding_sync));
    assert!(!by_id.contains_key(&none), "display:none skipped by walk");
    assert!(
        by_id.get(&clipped).is_some_and(|pic| !pic.on_screen),
        "overflow-clipped image is off screen"
    );
    assert!(
        by_id.get(&offscreen_tx).is_some_and(|pic| !pic.on_screen),
        "translated off-viewport image is off screen"
    );
}

#[test]
fn exclusions_caps_shared_allowance_and_expired_reserve_release() {
    // No thread reads a header or decodes for this test's sessions, so what a reveal
    // finds unread stays unread until the test reads it. The process's decoders would
    // read headers while the reveal still asks for them, each read freeing a header
    // place, at a pace that depends on the machine's load.
    let workers = Workers::isolated(Gate::with_limits(1, exact_raster::DELIVERY_CELLS));

    // 1. Ineligible formats, the 16-picture cap and the frame's one allowance.
    let mut k = Kernel::with_monospace();
    let mut ops = vec![Op::CreateView {
        id: 1,
        node_type: NodeType::View,
    }];
    let mut children = Vec::new();
    let mut fixed = StyleProps::default();
    fixed.width = exact_kernel::Dimension::Points(32.);
    fixed.height = exact_kernel::Dimension::Points(32.);
    fixed.mask.set(StyleId::Width);
    fixed.mask.set(StyleId::Height);

    let svg_src = data_svg();
    let gif_src = data_animated_gif();
    let http_src = "https://example.invalid/not-on-device.png".to_owned();
    let mut pic_walk = Vec::new();

    // Node 2: SVG, Node 3: animated GIF, Node 4: remote in-flight, Node 5: depends on natural size.
    for (id, src, dep_nat) in [
        (2u32, svg_src.as_str(), false),
        (3u32, gif_src.as_str(), false),
        (4u32, http_src.as_str(), false),
        (5u32, "a.png", true),
    ] {
        ops.push(Op::CreateView {
            id,
            node_type: NodeType::Image,
        });
        ops.push(Op::SetProp {
            id,
            prop: PropId::ImageSource,
            value: src.into(),
        });
        ops.push(Op::SetProp {
            id,
            prop: PropId::Decoding,
            value: "sync".into(),
        });
        ops.push(Op::SetStyle {
            id,
            patch: Box::new(fixed.clone()),
        });
        children.push(id);
        pic_walk.push(crate::paint::reveal_walk::VisiblePicture {
            id,
            rect: (0., 0., 32., 32.),
            clip: None,
            on_screen: true,
            rank: id,
            zoom: 1.0,
            decoding_sync: true,
            depends_on_natural_size: dep_nat,
        });
    }
    // Nodes 10..27: 17 small eligible sync pictures.
    for i in 0..17u32 {
        let id = 10 + i;
        let name = format!("small-{i}.png");
        ops.push(Op::CreateView {
            id,
            node_type: NodeType::Image,
        });
        ops.push(Op::SetProp {
            id,
            prop: PropId::ImageSource,
            value: name.as_str().into(),
        });
        ops.push(Op::SetProp {
            id,
            prop: PropId::Decoding,
            value: "sync".into(),
        });
        ops.push(Op::SetStyle {
            id,
            patch: Box::new(fixed.clone()),
        });
        children.push(id);
        pic_walk.push(crate::paint::reveal_walk::VisiblePicture {
            id,
            rect: (0., 0., 32., 32.),
            clip: None,
            on_screen: true,
            rank: id,
            zoom: 1.0,
            decoding_sync: true,
            depends_on_natural_size: false,
        });
    }
    ops.push(Op::SetChildren { id: 1, children });
    ops.push(Op::AttachRoot { id: 1 });
    k.apply(0, 1, &ops).unwrap();
    k.compute_layout(1, exact_kernel::Offer::definite(400., 400.))
        .unwrap();

    let png = encoded_png(16, 16);
    let backend = Backend::for_workers_local(&workers);
    let mut images = Images::make(assets_from(move |_| png.clone()), backend.clone());
    // Nothing lands for these reveals. Their clock stands still until a wait would
    // block, which moves it to that wait's deadline.
    let start = Instant::now();
    images.reveal.clock = Some(start);
    images.frame_submitted(); // past first frame
    let walk = crate::paint::reveal_walk::RevealWalk {
        pictures: pic_walk,
        walk_us: 12.0,
    };
    let natural = crate::paint::reveal_walk::RevealWalk {
        pictures: walk
            .pictures
            .iter()
            .copied()
            .filter(|pic| pic.id == 5)
            .collect(),
        walk_us: 12.0,
    };
    let reveal = |images: &mut Images, walk: &crate::paint::reveal_walk::RevealWalk| {
        images.begin_reveal(RevealCause::Key);
        let _ = images.prepare_reveal_before_paint(&k, walk, 1.0, false, false, false);
        std::mem::take(&mut images.reveal.misses)
    };
    let missed = |refused: &[(ViewId, &str)], waited: &[ViewId]| -> Vec<(ViewId, String)> {
        let refused = refused.iter().map(|(view, why)| (*view, (*why).to_owned()));
        let waited = waited.iter().map(|view| (*view, "deadline".to_owned()));
        refused.chain(waited).collect()
    };

    // Headers unread: the frame waits for the first 16 pictures whose headers may yet
    // show them eligible, the SVG and the GIF among them, and none lands. The picture
    // sized by its header comes after them all, so it costs none of them a header place.
    let waited: Vec<ViewId> = [2, 3].into_iter().chain(10..24).collect();
    let unread = missed(
        &[
            (4, "download in flight"),
            (24, "over 16 pictures"),
            (25, "over 16 pictures"),
            (26, "over 16 pictures"),
            (5, "over 16 pictures"),
        ],
        &waited,
    );
    assert_eq!(reveal(&mut images, &walk), unread);

    // That wait ran to the end of the frame's allowance, 4 ms from its start, and spent
    // it: a second reveal before the frame is submitted waits for nothing. Nor does one
    // in a frame whose deadline has come.
    let allowance_end = start + Duration::from_millis(REVEAL_WAIT_LIMIT_MS);
    assert_eq!(images.reveal.clock, Some(allowance_end));
    let spent: Vec<_> = walk
        .pictures
        .iter()
        .map(|pic| (pic.id, "allowance spent".to_owned()))
        .collect();
    assert_eq!(reveal(&mut images, &walk), spent);
    images.frame_submitted();
    images.set_frame_deadline(Some(allowance_end));
    assert_eq!(reveal(&mut images, &walk), spent);

    // Within the cap, the picture sized by its header has its header asked for, and is
    // not waited for.
    images.frame_submitted();
    let sized_by_header = missed(&[(5, "depends on natural size")], &[]);
    assert_eq!(reveal(&mut images, &natural), sized_by_header);

    // Headers read: they say which pictures are never waited for, and the picture sized
    // by its header is now waited for in its place in the walk.
    while backend.prepare() {}
    images.frame_submitted();
    let waited: Vec<ViewId> = [5].into_iter().chain(10..25).collect();
    assert_eq!(
        reveal(&mut images, &walk),
        missed(
            &[
                (2, "svg"),
                (3, "animated"),
                (4, "download in flight"),
                (25, "over 16 pictures"),
                (26, "over 16 pictures"),
            ],
            &waited,
        )
    );

    // 2. While ordinary header admission is full, a reveal has its header places, and
    //    gives them up to the next reveal as it ends.
    let backend = Backend::for_workers_local(&workers);
    let generation = backend.generation();
    let png = encoded_png(8, 8);
    let assets = Arc::new(assets_from(move |_| png.clone()));
    let ask = |name: String, for_reveal: bool| {
        backend.source_ranked_with_reveal(generation, &name, &assets, false, 1, for_reveal)
    };
    let ordinary: Vec<_> = (0..PENDING_JOBS)
        .map(|i| ask(format!("ordinary-{i}.png"), false).unwrap())
        .collect();
    assert!(matches!(
        ask("ordinary-over.png".to_owned(), false),
        Err(Refusal::QueueFull)
    ));
    // The reveal's places are apart from the ordinary queue's, and as bounded.
    let first: Vec<_> = (0..REVEAL_PENDING_JOBS)
        .map(|i| ask(format!("first-{i}.png"), true).unwrap())
        .collect();
    assert!(matches!(
        ask("first-over.png".to_owned(), true),
        Err(Refusal::QueueFull)
    ));
    // No ordinary place is free for its unread headers, so each goes back to ordinary
    // admission.
    let ejected: Vec<_> = first.iter().map(|source| source.id).collect();
    assert_eq!(backend.detach_all_reveals(), ejected);
    // A frame's reveal waits for the same pictures as with room in the ordinary queue.
    let png = encoded_png(16, 16);
    let mut images = Images::make(assets_from(move |_| png.clone()), backend.clone());
    images.reveal.clock = Some(start);
    images.frame_submitted();
    assert_eq!(reveal(&mut images, &walk), unread);
    // It gave its places up as it ended. With every place taken again, the picture
    // sized by its header is refused one, and its header stays unread.
    let second: Vec<_> = (0..REVEAL_PENDING_JOBS)
        .map(|i| ask(format!("second-{i}.png"), true).unwrap())
        .collect();
    images.frame_submitted();
    assert_eq!(reveal(&mut images, &natural), sized_by_header);
    drop((ordinary, first, second));
}
