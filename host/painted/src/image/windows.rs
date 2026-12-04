//! WIC's frame decoder, scaler and premultiplied RGBA conversion. No COM
//! object or borrowed stream buffer leaves the raster worker.
#![allow(unsafe_code)]
use super::{read_all, DecodePlan, Pixmap, Read, Refusal, Seek};
use ::windows::core::Interface;
use ::windows::Win32::{Graphics::Imaging::*, System::Com::*};
use std::cell::RefCell;

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: paired with this thread's successful CoInitializeEx.
        unsafe { CoUninitialize() };
    }
}

/// A thread's multithreaded apartment and the imaging factory made in it.
/// Every WIC object of a decode is made, used and released on that thread.
struct Wic {
    // Declared first: the factory is released before the apartment closes.
    factory: IWICImagingFactory,
    _apartment: Apartment,
}
impl Wic {
    fn open() -> Result<Self, Refusal> {
        // SAFETY: the guard balances this thread's successful CoInitializeEx.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|_| Refusal::DecodeFailed)?;
            let apartment = Apartment;
            let factory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|_| Refusal::DecodeFailed)?;
            #[cfg(test)]
            OPENED.set(OPENED.get() + 1);
            Ok(Self {
                factory,
                _apartment: apartment,
            })
        }
    }
}

thread_local! {
    /// On a decode worker, its apartment and factory once a decode has
    /// opened them.
    static KEPT: RefCell<Option<Option<Wic>>> = const { RefCell::new(None) };
    /// The apartments this thread has opened.
    #[cfg(test)]
    static OPENED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The reduction requested by this thread's most recent decode, if any.
    #[cfg(test)]
    static REDUCED: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
}

/// Marks this thread a decode worker while it lives: its decodes share one
/// apartment and one imaging factory, opened by the first of them. Any
/// other thread opens and closes its own around each decode.
///
/// COM is initialized once for each thread that uses it, and
/// `CoUninitialize` must not be called from `DllMain`. A thread-local's
/// destructor runs as its thread detaches, under the same loader lock, so
/// the apartment closes when this is dropped, in the thread's own code:
/// https://learn.microsoft.com/windows/win32/api/combaseapi/nf-combaseapi-coinitializeex
pub(in crate::image) struct Worker(std::marker::PhantomData<*const ()>);
impl Worker {
    pub(in crate::image) fn enter() -> Self {
        KEPT.with_borrow_mut(|kept| *kept = Some(None));
        Self(std::marker::PhantomData)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        KEPT.with_borrow_mut(|kept| *kept = None);
    }
}

pub(in crate::image) fn decode<R: Read + Seek>(
    input: R,
    plan: &DecodePlan,
    cancelled: impl Fn() -> bool,
) -> Result<Pixmap, Refusal> {
    #[cfg(test)]
    REDUCED.set(None);
    let bytes = read_all(input, plan, &cancelled)?;
    // A source can change between admission and decode. Check the bytes WIC
    // will read before relying on a reservation for streaming rows.
    if plan.header.is_wic_baseline_jpeg() {
        let encoded_bytes = bytes.len() as u64;
        if encoded_bytes != plan.header.metadata.encoded_bytes || !super::is_jpeg(&bytes) {
            return Err(Refusal::ConflictingMetadata);
        }
        let current = super::inspect(&mut std::io::Cursor::new(&bytes), encoded_bytes)?;
        if current.format() != plan.header.format()
            || current.metadata.natural != plan.header.metadata.natural
            || current.orientation != plan.header.orientation
        {
            return Err(Refusal::ConflictingMetadata);
        }
    }
    KEPT.with_borrow_mut(|kept| match kept {
        Some(kept) => {
            let wic = match kept {
                Some(wic) => wic,
                None => kept.insert(Wic::open()?),
            };
            decode_in(&wic.factory, &bytes, plan, cancelled)
        }
        // Any other thread opens an apartment for this decode alone.
        None => decode_in(&Wic::open()?.factory, &bytes, plan, cancelled),
    })
}

fn decode_in(
    factory: &IWICImagingFactory,
    bytes: &[u8],
    plan: &DecodePlan,
    cancelled: impl Fn() -> bool,
) -> Result<Pixmap, Refusal> {
    // SAFETY: every interface made here is released before the caller's
    // apartment closes; the stream's borrowed bytes outlive the entire
    // decoder/transform chain.
    unsafe {
        let stream = factory.CreateStream().map_err(|_| Refusal::DecodeFailed)?;
        stream
            .InitializeFromMemory(bytes)
            .map_err(|_| Refusal::DecodeFailed)?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .map_err(|_| Refusal::DecodeFailed)?;
        let index = plan.header.icon.map_or(0, |entry| entry.index);
        let frame = decoder.GetFrame(index).map_err(|_| Refusal::DecodeFailed)?;
        let (mut width, mut height) = (0, 0);
        frame
            .GetSize(&mut width, &mut height)
            .map_err(|_| Refusal::DecodeFailed)?;
        let swaps_axes = plan.header.orientation >= 5;
        let natural = if swaps_axes {
            (height, width)
        } else {
            (width, height)
        };
        if natural != plan.natural() {
            return Err(Refusal::ConflictingMetadata);
        }
        let full = plan.full();
        let pixels = (full.width, full.height);
        let stored = plan.header.wic_stored_size(pixels);
        let whole: IWICBitmapSource = frame.cast().map_err(|_| Refusal::DecodeFailed)?;
        let colour_jpeg = decoder.GetContainerFormat() == Ok(GUID_ContainerFormatJpeg)
            && frame.GetPixelFormat() == Ok(GUID_WICPixelFormat24bppBGR);
        let scaled = if colour_jpeg {
            // No alpha to weigh the colours by: scaling the three stored
            // channels and converting the result gives the same pixels as
            // converting every source pixel first.
            let bitmap = plan
                .wic_reduction()
                .and_then(|size| reduced(factory, &frame, size));
            let source = match bitmap {
                Some(bitmap) => bitmap.cast().map_err(|_| Refusal::DecodeFailed)?,
                None => whole,
            };
            if cancelled() {
                return Err(Refusal::Stale);
            }
            premultiplied(factory, &scale(factory, &source, stored)?)?
        } else {
            scale(factory, &premultiplied(factory, &whole)?, stored)?
        };
        let transform = match plan.header.orientation {
            2 => WICBitmapTransformFlipHorizontal,
            3 => WICBitmapTransformRotate180,
            4 => WICBitmapTransformFlipVertical,
            5 => WICBitmapTransformOptions(
                WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0,
            ),
            6 => WICBitmapTransformRotate90,
            7 => WICBitmapTransformOptions(
                WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0,
            ),
            8 => WICBitmapTransformRotate270,
            _ => WICBitmapTransformRotate0,
        };
        let part = !plan.crop.whole();
        let source = if transform == WICBitmapTransformRotate0 {
            scaled
        } else if part {
            // A part of a turned picture (a zoomed photo's, #3221): its rows
            // in the stored grid, copied out and turned alone, so the turn
            // never holds the whole frame.
            let (x, y) = (plan.crop.x, plan.crop.y);
            let (w, h) = (plan.pixels.width, plan.pixels.height);
            let (fw, fh) = (full.width, full.height);
            let (sx, sy, sw, sh) = match plan.header.orientation {
                2 => (fw - x - w, y, w, h),
                3 => (fw - x - w, fh - y - h, w, h),
                4 => (x, fh - y - h, w, h),
                5 => (y, x, h, w),
                6 => (y, fw - x - w, h, w),
                7 => (fh - y - h, fw - x - w, h, w),
                8 => (fh - y - h, x, h, w),
                _ => (x, y, w, h),
            };
            let stored_part = factory
                .CreateBitmapFromSourceRect(&scaled, sx, sy, sw, sh)
                .map_err(|_| Refusal::DecodeFailed)?;
            let oriented = factory
                .CreateBitmapFlipRotator()
                .map_err(|_| Refusal::DecodeFailed)?;
            oriented
                .Initialize(&stored_part, transform)
                .map_err(|_| Refusal::DecodeFailed)?;
            oriented.cast().map_err(|_| Refusal::DecodeFailed)?
        } else {
            let oriented = factory
                .CreateBitmapFlipRotator()
                .map_err(|_| Refusal::DecodeFailed)?;
            oriented
                .Initialize(&scaled, transform)
                .map_err(|_| Refusal::DecodeFailed)?;
            oriented.cast().map_err(|_| Refusal::DecodeFailed)?
        };
        if cancelled() {
            return Err(Refusal::Stale);
        }
        let mut pixels =
            Pixmap::new(plan.pixels.width, plan.pixels.height).ok_or(Refusal::InvalidDimensions)?;
        // A turned part is its own bitmap already.
        let from = if part && transform != WICBitmapTransformRotate0 {
            (0, 0)
        } else {
            (plan.crop.x as i32, plan.crop.y as i32)
        };
        let rect = WICRect {
            X: from.0,
            Y: from.1,
            Width: plan.pixels.width as i32,
            Height: plan.pixels.height as i32,
        };
        source
            .CopyPixels(&rect, plan.pixels.width * 4, pixels.data_mut())
            .map_err(|_| Refusal::DecodeFailed)?;
        if cancelled() {
            return Err(Refusal::Stale);
        }
        for pixel in pixels.data_mut().as_chunks_mut::<4>().0 {
            let alpha = pixel[3];
            for channel in &mut pixel[..3] {
                *channel = (*channel).min(alpha);
            }
        }
        Ok(pixels)
    }
}

/// `source` as premultiplied RGBA.
///
/// # Safety
/// The caller is in the apartment `factory` was made in.
unsafe fn premultiplied(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
) -> Result<IWICBitmapSource, Refusal> {
    unsafe {
        let converted = factory
            .CreateFormatConverter()
            .map_err(|_| Refusal::DecodeFailed)?;
        converted
            .Initialize(
                source,
                &GUID_WICPixelFormat32bppPRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|_| Refusal::DecodeFailed)?;
        converted.cast().map_err(|_| Refusal::DecodeFailed)
    }
}

/// `source` at `size`.
///
/// # Safety
/// The caller is in the apartment `factory` was made in.
unsafe fn scale(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    size: (u32, u32),
) -> Result<IWICBitmapSource, Refusal> {
    unsafe {
        let scaled = factory
            .CreateBitmapScaler()
            .map_err(|_| Refusal::DecodeFailed)?;
        // HighQualityCubic widens the filter for reductions beyond 2x:
        // https://learn.microsoft.com/windows/win32/api/wincodec/ne-wincodec-wicbitmapinterpolationmode
        scaled
            .Initialize(
                source,
                size.0,
                size.1,
                WICBitmapInterpolationModeHighQualityCubic,
            )
            .map_err(|_| Refusal::DecodeFailed)?;
        scaled.cast().map_err(|_| Refusal::DecodeFailed)
    }
}

/// A colour JPEG's `frame` decoded at the size reserved by the plan, if
/// the codec supports that reduction.
///
/// The plan leaves at least twice the output for the scaler because the
/// decoder's filter differs. On a detailed photograph, reducing to the
/// output size moved a tenth of pixels more than 8/255 from the full-frame
/// result. At twice the size fewer than half a percent moved that much.
/// The plan also requires exact divisors so the decoder's rounding does
/// not shift the scaled picture.
///
/// `IWICBitmapSourceTransform` is how a decoder is asked for a size:
/// https://learn.microsoft.com/windows/win32/api/wincodec/nn-wincodec-iwicbitmapsourcetransform
///
/// # Safety
/// The caller is in the apartment `factory` was made in.
unsafe fn reduced(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    (width, height): (u32, u32),
) -> Option<IWICBitmap> {
    unsafe {
        let transform: IWICBitmapSourceTransform = frame.cast().ok()?;
        let mut closest = (width, height);
        transform
            .GetClosestSize(&mut closest.0, &mut closest.1)
            .ok()?;
        if closest != (width, height) {
            return None;
        }
        #[cfg(test)]
        REDUCED.set(Some((width, height)));
        let format = GUID_WICPixelFormat24bppBGR;
        let bitmap = factory
            .CreateBitmap(width, height, &format, WICBitmapCacheOnLoad)
            .ok()?;
        let all = WICRect {
            X: 0,
            Y: 0,
            Width: width as i32,
            Height: height as i32,
        };
        let lock = bitmap.Lock(&all, WICBitmapLockWrite.0 as u32).ok()?;
        let stride = lock.GetStride().ok()?;
        let (mut len, mut data) = (0, std::ptr::null_mut());
        lock.GetDataPointer(&mut len, &mut data).ok()?;
        // SAFETY: the lock holds `len` writable bytes at `data` until it is
        // released, after the decoder has filled them.
        let rows = std::slice::from_raw_parts_mut(data, len as usize);
        transform
            .CopyPixels(
                std::ptr::null(),
                width,
                height,
                &format,
                WICBitmapTransformRotate0,
                stride,
                rows,
            )
            .ok()?;
        drop(lock);
        Some(bitmap)
    }
}

/// The apartments this thread has opened and the last decode's DCT reduction.
#[cfg(test)]
pub(in crate::image) fn observed() -> (u32, Option<(u32, u32)>) {
    (OPENED.get(), REDUCED.take())
}
