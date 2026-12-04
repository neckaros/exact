//! A picture larger than what shows of it (a zoomed photo in a stage that
//! clips it) is decoded as the part that shows, at the size it is drawn at,
//! past the whole decode's 2048 pixels, and asked again as what shows
//! leaves that part (#3221).
use super::*;
use crate::image::order::Placement;
use exact_kernel::{AxisOffer, Dimension, Offer, Op, StyleId, StyleProps};

const SETTLED: Duration = Duration::from_secs(60);

/// Image 1, a 2600×1600 picture, laid out at `box_size`.
fn zoomed(box_size: (f32, f32)) -> Kernel {
    let mut k = Kernel::with_monospace();
    let ops = [
        Op::CreateView {
            id: 1,
            node_type: NodeType::Image,
        },
        Op::SetProp {
            id: 1,
            prop: PropId::ImageSource,
            value: "photo.png".into(),
        },
        Op::AttachRoot { id: 1 },
    ];
    k.apply(0, 1, &ops).unwrap();
    resize(&mut k, box_size);
    k
}

fn resize(k: &mut Kernel, (width, height): (f32, f32)) {
    let mut style = StyleProps::default().with_rows(|r| {
        r.width = Dimension::Points(width);
        r.height = Dimension::Points(height);
    });
    style.mask.set(StyleId::Width);
    style.mask.set(StyleId::Height);
    let batch = k.epoch() + 1;
    k.apply(
        1,
        batch,
        &[Op::SetStyle {
            id: 1,
            patch: Box::new(style),
        }],
    )
    .unwrap();
    k.compute_layout(
        1,
        Offer {
            width: AxisOffer::Definite(width),
            height: AxisOffer::Definite(height),
        },
    )
    .unwrap();
}

fn photo() -> Images {
    let (w, h) = (2600, 1600);
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, w, h);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().unwrap();
    writer
        .write_image_data(&vec![120; (w * h * 4) as usize])
        .unwrap();
    writer.finish().unwrap();
    let bytes: Arc<[u8]> = data.into();
    Images::with_assets(Assets::selected(
        PathBuf::new(),
        Arc::new(move |_| Ok(Some(bytes.clone()))),
    ))
}

fn show(images: &mut Images, k: &Kernel, shown: Option<[f32; 4]>) {
    images.sync_placed(k, &[1], 1., &|_| Placement {
        visible: true,
        on_screen: true,
        rank: 1,
        zoom: 1.,
        shown,
    });
    images.wait(SETTLED);
}

/// The part asked for: where it starts, its size, and the whole's size.
fn asked(images: &Images) -> (u32, u32, (u32, u32), (u32, u32)) {
    let key = images.views[&1].requested_demand.unwrap().key;
    (
        key.crop.x,
        key.crop.y,
        (key.pixels.width, key.pixels.height),
        (key.crop.full.width, key.crop.full.height),
    )
}

#[test]
fn a_zoomed_picture_is_decoded_as_the_part_that_shows_at_full_resolution() {
    // Fitted: the whole picture, at about its drawn size.
    let mut k = zoomed((1300., 800.));
    let mut images = photo();
    show(&mut images, &k, None);
    assert!(!images.views[&1].region);
    let whole = images.bitmaps[&1].clone();
    assert!(whole.crop().whole());
    assert!(
        whole.width() < 2048 && whole.width() >= 1300,
        "{}",
        whole.width()
    );

    // Zoomed 2× in a stage that shows the middle half of it: the part that
    // shows at the picture's own resolution (2600 px wide, past the cap),
    // and a quarter more on each side for a pan.
    resize(&mut k, (5200., 3200.));
    show(&mut images, &k, Some([0.25, 0.25, 0.5, 0.5]));
    assert!(images.views[&1].region);
    assert_eq!(asked(&images), (323, 198, (1954, 1204), (2600, 1600)));
    let part = images.bitmaps[&1].clone();
    assert_eq!((part.width(), part.height()), (1954, 1204));
    assert_eq!(part.crop().full.width, 2600);
    // Drawn where the whole's pixels of it would be.
    let placed = part.placed((0., 0., 5200., 3200.));
    assert_eq!(placed, (646., 396., 3908., 2408.));
    let request = images.views[&1].request.unwrap().0;

    // A pan inside the margin asks for nothing.
    show(&mut images, &k, Some([0.3, 0.25, 0.5, 0.5]));
    assert_eq!(images.views[&1].request.unwrap().0, request);

    // One past it asks for the part that shows now.
    show(&mut images, &k, Some([0.45, 0.25, 0.5, 0.5]));
    assert_ne!(images.views[&1].request.unwrap().0, request);
    assert!(images.views[&1].region);
    assert_eq!(asked(&images).0, 842);

    // Fitted again: the whole picture.
    resize(&mut k, (1300., 800.));
    show(&mut images, &k, None);
    assert!(!images.views[&1].region);
    assert!(images.bitmaps[&1].crop().whole());
}

/// A picture no larger than the whole decode's cap, or one drawn small, is
/// decoded whole however little of it shows: the part would be no sharper.
#[test]
fn a_picture_the_whole_decode_serves_as_sharply_is_not_cut() {
    let k = zoomed((1300., 800.));
    let mut images = photo();
    show(&mut images, &k, Some([0., 0., 0.5, 0.5]));
    assert!(!images.views[&1].region);
}
