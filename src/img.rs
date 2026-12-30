//! Pixels: decode, edit, filter, resample, encode. No window code here, so all of it is testable.
use crate::formats;
use fast_image_resize as fir;
use image::{AnimationDecoder, ImageDecoder, ImageEncoder, ImageFormat};
use rayon::prelude::*;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Straight-alpha RGBA, 8 bit, sRGB.
#[derive(Clone)]
pub struct Img {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
    pub alpha: bool,
}

impl Img {
    pub fn new(w: u32, h: u32, px: Vec<u8>) -> Img {
        debug_assert_eq!(px.len(), w as usize * h as usize * 4);
        let alpha = px.par_chunks(1 << 16).any(|c| c.chunks_exact(4).any(|p| p[3] != 255));
        Img { w, h, px, alpha }
    }
}

pub struct Loaded {
    pub img: Arc<Img>,
    pub exif: Option<Vec<u8>>,
    pub bytes: u64,
    pub animated: bool,
}

// ---------------------------------------------------------------- decode

pub fn decode(path: &Path) -> Result<Loaded, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    if RAW.contains(&crate::shell::ext_of(path).as_str()) {
        // The camera's own full-size picture is there at once. Small ones only help if Windows has no RAW codec.
        let own = formats::raw_preview(&data);
        if own.as_ref().is_some_and(|l| l.img.w.max(l.img.h) >= 2400) {
            return Ok(own.unwrap());
        }
        return crate::shell::wic_decode(&data).ok().filter(|l| own.as_ref().is_none_or(|o| o.img.w < l.img.w)).or(own).ok_or(NO_CODEC.into());
    }
    let r = decode_bytes(&data, ImageFormat::from_path(path).ok());
    // Windows' own codecs cover JXR.
    r.or_else(|e| crate::shell::wic_decode(&data).map_err(|_| e))
}

const RAW: &[&str] = &[
    "dng", "cr2", "cr3", "nef", "nrw", "arw", "orf", "rw2", "raf", "pef", "srw", "3fr", "erf", "kdc", "dcr", "mrw", "x3f", "srf", "sr2",
    "rwl", "iiq", "gpr", "mef", "mos",
];

const NO_CODEC: &str = "Windows has no codec for this format\nCamera RAW has an add-on in the Microsoft Store";

pub fn decode_bytes(data: &[u8], by_name: Option<ImageFormat>) -> Result<Loaded, String> {
    if data.starts_with(&[0xFF, 0xD8]) {
        if let Some(l) = decode_jpeg(data) {
            return Ok(l);
        }
    }
    // HEIC and AVIF by content, not by name: messengers and phones often call a HEIC photo .jpg.
    if data.get(4..8) == Some(b"ftyp") {
        return decode_heif(data);
    }
    if let Some(r) = formats::decode(data) {
        return r;
    }
    // A plain TGA picture starts with the same bytes.
    if data.starts_with(&[0, 0, 2, 0]) && data.len() > 22 && by_name != Some(ImageFormat::Tga) {
        return decode_cursor(data);
    }
    let err = |e: image::ImageError| match e {
        image::ImageError::Unsupported(_) => NO_CODEC.to_string(),
        image::ImageError::Limits(_) => "The picture is too large".to_string(),
        _ => "The file looks damaged or cut off".to_string(),
    };
    let format = image::guess_format(data).ok().or(by_name).ok_or(NO_CODEC)?;
    if let Some(png) = ico_png(data).filter(|_| format == ImageFormat::Ico) {
        return decode_bytes(png, None).map(|l| Loaded { bytes: data.len() as u64, animated: false, ..l });
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(data), format);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_BYTES);
    reader.limits(limits);
    let mut dec = reader.into_decoder().map_err(err)?;
    let (w, h) = dec.dimensions();
    if dec.total_bytes().max(w as u64 * h as u64 * 4) > MAX_BYTES {
        return Err("The picture is too large".to_string());
    }
    let mut icc = dec.icc_profile().ok().flatten();
    let exif = dec.exif_metadata().ok().flatten();
    let code = dec.orientation().map(|o| o.to_exif()).unwrap_or(1);
    let img = image::DynamicImage::from_decoder(dec).map_err(err)?;
    let mut img = if matches!(format, ImageFormat::Hdr | ImageFormat::OpenExr) {
        formats::from_light(w, h, &img.into_rgba32f())
    } else {
        Img::new(w, h, img.into_rgba8().into_raw())
    };
    if format == ImageFormat::Png {
        png_colours(&mut img, data, &mut icc);
    }
    let img = finish(img, icc, code);
    let animated = match format {
        ImageFormat::Gif => true,
        ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(Cursor::new(data)).is_ok_and(|d| d.has_animation()),
        ImageFormat::Png => image::codecs::png::PngDecoder::new(Cursor::new(data)).is_ok_and(|d| d.is_apng().unwrap_or(false)),
        _ => false,
    };
    Ok(Loaded { img: Arc::new(img), exif, bytes: data.len() as u64, animated })
}

/// Most memory one decoded picture may take.
pub const MAX_BYTES: u64 = 4 << 30;

/// The biggest picture in an icon when it is a PNG: the crate and Windows both refuse those without transparency.
fn ico_png(data: &[u8]) -> Option<&[u8]> {
    let n = u16::from_le_bytes([*data.get(4)?, *data.get(5)?]) as usize;
    let side = |b: u8| (b as u32).wrapping_sub(1) & 255; // 0 stands for 256
    let e = data[6..].chunks_exact(16).take(n).max_by_key(|e| (side(e[0]) * side(e[1]), e[6]))?;
    let at = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
    data.get(at..).filter(|d| d.starts_with(b"\x89PNG"))
}

/// A mouse pointer is an icon with the hot spot where an icon has its colour depth.
fn decode_cursor(data: &[u8]) -> Result<Loaded, String> {
    let mut d = data.to_vec();
    d[2] = 1;
    let n = d[4] as usize;
    d[6..].chunks_exact_mut(16).take(n).for_each(|e| e[4..8].fill(0));
    decode_bytes(&d, None)
}

/// Straight to RGBA, skipping the RGB->RGBA copy the generic path needs.
fn decode_jpeg(data: &[u8]) -> Option<Loaded> {
    use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
    let opt = DecoderOptions::default()
        .set_max_width(65535)
        .set_max_height(65535)
        .set_strict_mode(false)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), opt);
    d.decode_headers().ok()?;
    let inks = matches!(d.input_colorspace(), Some(ColorSpace::CMYK | ColorSpace::YCCK));
    // A tiny file can claim a huge size. The generic path refuses it with a proper message.
    if d.info().is_none_or(|i| i.width as u64 * i.height as u64 * 4 > MAX_BYTES) {
        return None;
    }
    if inks {
        d.set_options(opt.jpeg_set_out_colorspace(ColorSpace::CMYK));
    }
    let mut px = d.decode().ok()?;
    let info = d.info()?;
    let (w, h) = (info.width as u32, info.height as u32);
    if px.len() != w as usize * h as usize * 4 {
        return None;
    }
    let exif = d.exif().cloned();
    let code = exif.as_deref().and_then(image::metadata::Orientation::from_exif_chunk).map_or(1, |o| o.to_exif());
    let mut icc = d.icc_profile();
    if inks {
        px.par_iter_mut().for_each(|v| *v = 255 - *v); // print programs store "no ink"
        px = formats::cmyk(w, h, px, icc.take()).px;
    }
    let img = finish(Img { w, h, px, alpha: false }, icc, code);
    Some(Loaded { img: Arc::new(img), exif, bytes: data.len() as u64, animated: false })
}

/// HEIC and AVIF without a Windows add-on, already turned and in sRGB, so the EXIF turn is not used.
fn decode_heif(data: &[u8]) -> Result<Loaded, String> {
    let opt = heifer::Options::new().with_fallback_to_coded_color(true).with_max_memory_bytes(MAX_BYTES);
    let i = heifer::decode_srgb_rgba8(data, &opt).map_err(|e| match e {
        heifer::Error::LimitExceeded(..) => "The picture is too large",
        heifer::Error::Container(_) | heifer::Error::Unsupported(_) => NO_CODEC,
        _ => "The file looks damaged or cut off",
    })?;
    let exif = heifer::read_metadata(data).ok().and_then(|m| m.exif);
    let img = Img::new(i.width, i.height, i.data);
    let animated = heifer::read_sequence(data).ok().flatten().is_some_and(|s| s.frames.len() > 1);
    Ok(Loaded { img: Arc::new(img), exif, bytes: data.len() as u64, animated })
}

pub fn finish(mut img: Img, icc: Option<Vec<u8>>, code: u8) -> Img {
    if let Some(icc) = icc {
        to_srgb(&mut img, &icc);
    }
    if code > 1 { orient(&img, code) } else { img }
}

/// Embedded profile -> sRGB (iPhone P3, Adobe RGB).
fn to_srgb(img: &mut Img, icc: &[u8]) {
    // By far the most common profile, and nothing to do for it.
    if icc.windows(17).any(|w| w == b"sRGB IEC61966-2.1") {
        return;
    }
    let Ok(p) = moxcms::ColorProfile::new_from_slice(icc) else { return };
    // Printing inks are already turned into RGB here; their profile no longer fits.
    if p.color_space == moxcms::DataColorSpace::Rgb {
        recolour(img, &p, &moxcms::ColorProfile::new_srgb());
    }
}

pub fn recolour(img: &mut Img, from: &moxcms::ColorProfile, to: &moxcms::ColorProfile) {
    let rgba = moxcms::Layout::Rgba;
    let Ok(t) = from.create_transform_8bit(rgba, to, rgba, Default::default()) else { return };
    img.px.par_chunks_mut(img.w as usize * 4 * 16).for_each(|rows| {
        let src = rows.to_vec();
        let _ = t.transform(&src, rows);
    });
}

/// From our sRGB to what the screen needs. None: it is an sRGB screen, or its profile makes no sense.
pub struct Screen(Arc<moxcms::Transform8BitExecutor>);

impl Screen {
    pub fn new(icc: &[u8]) -> Option<Screen> {
        if icc.windows(17).any(|w| w == b"sRGB IEC61966-2.1") {
            return None;
        }
        let p = moxcms::ColorProfile::new_from_slice(icc).ok().filter(|p| p.color_space == moxcms::DataColorSpace::Rgb)?;
        let rgba = moxcms::Layout::Rgba;
        moxcms::ColorProfile::new_srgb().create_transform_8bit(rgba, &p, rgba, Default::default()).ok().map(Screen)
    }

    /// Canvas pixels, 0xRRGGBB.
    pub fn apply(&self, px: &mut [u32]) {
        px.par_chunks_mut(1 << 14).for_each(|part| {
            let src: Vec<u8> = part.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255]).collect();
            let mut out = src.clone();
            if self.0.transform(&src, &mut out).is_ok() {
                part.iter_mut().zip(out.chunks_exact(4)).for_each(|(p, o)| *p = crate::draw::rgb(o));
            }
        });
    }
}

/// PNG can name its colours without a profile: by number (cICP), or only by its gamma.
fn png_colours(img: &mut Img, data: &[u8], icc: &mut Option<Vec<u8>>) {
    let (mut at, mut gamma, mut srgb) = (8, None, false);
    while let Some(head) = data.get(at..at + 8) {
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(body) = data.get(at + 8..).and_then(|d| d.get(..len)) else { break };
        match &head[4..] {
            b"cICP" if len == 4 => {
                let (Ok(color_primaries), Ok(transfer_characteristics)) = (body[0].try_into(), body[1].try_into()) else { return };
                let c = moxcms::CicpProfile { color_primaries, transfer_characteristics, matrix_coefficients: moxcms::MatrixCoefficients::Identity, full_range: true };
                *icc = None; // this one counts more
                return recolour(img, &moxcms::ColorProfile::new_from_cicp(c), &moxcms::ColorProfile::new_srgb());
            }
            b"gAMA" if len == 4 => gamma = Some(u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as f32 / 1e5),
            b"sRGB" => srgb = true,
            b"IDAT" => break,
            _ => {}
        }
        at += len + 12;
    }
    // 1/2.2 is what everyone writes for sRGB.
    if let Some(g) = gamma.filter(|g| icc.is_none() && !srgb && *g > 0.1 && *g < 10. && (g - 0.45455).abs() > 0.02) {
        let map: Vec<u8> = (0..256).map(|v| formats::gamma((v as f32 / 255.).powf(1. / g))).collect();
        img.px.par_chunks_exact_mut(4).for_each(|p| (0..3).for_each(|i| p[i] = map[p[i] as usize]));
    }
}

/// All frames with their delay in ms. ponytail: kept in RAM and cut off at 1 GB; stream them if long GIFs matter.
pub fn decode_frames(path: &Path) -> Vec<(Arc<Img>, u32)> {
    let Ok(data) = std::fs::read(path) else { return vec![] };
    let cur = Cursor::new(&data[..]);
    if data.get(4..8) == Some(b"ftyp") {
        let (Ok(Some(info)), Ok(frames)) = (heifer::read_sequence(&data), heifer::decode_sequence(&data)) else { return vec![] };
        let ms = info.frames.iter().map(|f| (f.duration * 1000.).round() as u32);
        return within_reason(frames.map_while(Result::ok).zip(ms).map(|(i, ms)| (Img::new(i.width, i.height, i.to_rgba8()), ms)));
    }
    let frames = match image::guess_format(&data) {
        Ok(ImageFormat::Gif) => image::codecs::gif::GifDecoder::new(cur).map(|d| d.into_frames()),
        Ok(ImageFormat::WebP) => image::codecs::webp::WebPDecoder::new(cur).map(|d| d.into_frames()),
        Ok(ImageFormat::Png) => image::codecs::png::PngDecoder::new(cur).and_then(|d| d.apng()).map(|d| d.into_frames()),
        _ => return within_reason(formats::jxl_frames(&data)),
    };
    within_reason(frames.into_iter().flatten().map_while(Result::ok).map(|f| {
        let (n, d) = f.delay().numer_denom_ms();
        let b = f.into_buffer();
        let (w, h) = b.dimensions();
        (Img::new(w, h, b.into_raw()), n / d.max(1))
    }))
}

fn within_reason(frames: impl Iterator<Item = (Img, u32)>) -> Vec<(Arc<Img>, u32)> {
    let mut used = 0;
    let fits = frames.take_while(|(i, _)| {
        used += i.px.len();
        used <= 1 << 30
    });
    // Browsers play "0 ms" GIF frames at 100 ms; do the same.
    fits.map(|(i, ms)| (Arc::new(i), if ms < 20 { 100 } else { ms })).collect()
}

// ---------------------------------------------------------------- geometry edits

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct R {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Op {
    Crop(R),
    /// EXIF orientation code: 6 = right, 8 = left, 2 = mirror, 4 = flip.
    Turn(u8),
    Pixelate(R),
}

pub fn apply_op(img: &Img, op: Op) -> Img {
    match op {
        Op::Crop(r) => crop(img, r),
        Op::Turn(c) => orient(img, c),
        Op::Pixelate(r) => pixelate(img, r),
    }
}

pub fn crop(img: &Img, r: R) -> Img {
    let (x, y) = (r.x.min(img.w - 1), r.y.min(img.h - 1));
    let (w, h) = (r.w.clamp(1, img.w - x), r.h.clamp(1, img.h - y));
    let mut px = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let i = (row as usize * img.w as usize + x as usize) * 4;
        px.extend_from_slice(&img.px[i..i + w as usize * 4]);
    }
    if img.alpha { Img::new(w, h, px) } else { Img { w, h, px, alpha: false } }
}

/// Every EXIF orientation is `src = base + x*sx + y*sy`; walk it in blocks so the cache stays warm.
pub fn orient(img: &Img, code: u8) -> Img {
    let (w, h) = (img.w as isize, img.h as isize);
    let (dw, dh, base, sx, sy) = match code {
        2 => (w, h, w - 1, -1, w),
        3 => (w, h, w * h - 1, -1, -w),
        4 => (w, h, (h - 1) * w, 1, -w),
        5 => (h, w, 0, w, 1),
        6 => (h, w, (h - 1) * w, -w, 1),
        7 => (h, w, w * h - 1, -w, -1),
        8 => (h, w, w - 1, w, -1),
        _ => (w, h, 0, 1, w),
    };
    const B: usize = 32;
    let (dw, dh) = (dw as usize, dh as usize);
    let mut px = vec![0u8; img.px.len()];
    px.par_chunks_mut(dw * 4 * B).enumerate().for_each(|(strip, out)| {
        for xb in (0..dw).step_by(B) {
            for (dy, row) in out.chunks_exact_mut(dw * 4).enumerate() {
                let y0 = base + (strip * B + dy) as isize * sy;
                for x in xb..(xb + B).min(dw) {
                    let s = (y0 + x as isize * sx) as usize * 4;
                    row[x * 4..x * 4 + 4].copy_from_slice(&img.px[s..s + 4]);
                }
            }
        }
    });
    Img { w: dw as u32, h: dh as u32, px, alpha: img.alpha }
}

/// Big flat blocks (about 10 across the short side), each one colour: hides faces and names.
fn pixelate(img: &Img, r: R) -> Img {
    let mut out = img.clone();
    let b = (r.w.min(r.h) / 10).max(8);
    let (x1, y1) = ((r.x + r.w).min(img.w), (r.y + r.h).min(img.h));
    for by in (r.y..y1).step_by(b as usize) {
        for bx in (r.x..x1).step_by(b as usize) {
            let (ex, ey) = ((bx + b).min(x1), (by + b).min(y1));
            let idx = |x: u32, y: u32| (y as usize * img.w as usize + x as usize) * 4;
            let (mut sum, mut n) = ([0u64; 4], 0u64);
            for y in by..ey {
                for p in img.px[idx(bx, y)..idx(ex, y)].chunks_exact(4) {
                    (0..4).for_each(|i| sum[i] += p[i] as u64);
                    n += 1;
                }
            }
            let avg = sum.map(|s| (s / n.max(1)) as u8);
            for y in by..ey {
                out.px[idx(bx, y)..idx(ex, y)].chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&avg));
            }
        }
    }
    out
}

// ---------------------------------------------------------------- filters

pub const SLIDERS: [&str; 8] = ["Light", "Contrast", "Color", "Warmth", "Shadows", "Highlights", "Sharpen", "Vignette"];

/// All zero = untouched. Sliders run -1..1.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Adjust {
    pub s: [f32; 8],
    pub fade: f32,
    pub sepia: f32,
    pub invert: bool,
    /// Levels set by Auto: how much to cut off the dark and bright ends.
    pub black: f32,
    pub white: f32,
}

const fn look(s: [f32; 8], fade: f32, sepia: f32, invert: bool) -> Adjust {
    Adjust { s, fade, sepia, invert, black: 0., white: 0. }
}

/// "Auto" is a placeholder here: it is worked out per photo by `auto`.
pub const PRESETS: [(&str, Adjust); 13] = [
    ("Original", look([0.; 8], 0., 0., false)),
    ("Auto", look([0.; 8], 0., 0., false)),
    ("Vivid", look([0.05, 0.35, 0.40, 0., 0.10, 0., 0.15, 0.], 0., 0., false)),
    ("Warm", look([0.05, 0.10, 0.10, 0.45, 0., 0., 0., 0.], 0., 0., false)),
    ("Cool", look([0.03, 0.12, 0.05, -0.45, 0., 0., 0., 0.], 0., 0., false)),
    ("Golden", look([0.10, 0.20, 0.15, 0.70, 0.15, -0.15, 0., 0.25], 0.15, 0.12, false)),
    ("Punch", look([-0.05, 0.75, 0.20, 0., 0.25, -0.20, 0.35, 0.15], 0., 0., false)),
    ("Soft", look([0.15, -0.20, -0.08, 0.10, 0.20, -0.10, -0.25, 0.], 0.20, 0., false)),
    ("Fade", look([0.05, -0.05, -0.30, 0.08, 0., 0., 0., 0.], 0.75, 0., false)),
    ("B&W", look([0.03, 0.25, -1., 0., 0., 0., 0.10, 0.], 0., 0., false)),
    ("Noir", look([-0.15, 0.95, -1., 0., 0., 0., 0.20, 0.65], 0., 0., false)),
    ("Sepia", look([0.05, 0.10, 0., 0., 0., 0., 0., 0.20], 0.20, 0.85, false)),
    ("Invert", look([0.; 8], 0., 0., true)),
];

/// Small copy of the photo: feeds the filter buttons, Auto, and the shadow/highlight mask.
pub struct Stats {
    pub thumb: Img,
    mask: (usize, usize, Vec<f32>),
}

pub fn stats(img: &Img) -> Stats {
    let k = 192.0 / img.w.max(img.h) as f64;
    let (w, h) = (((img.w as f64 * k) as u32).max(1), ((img.h as f64 * k) as u32).max(1));
    let thumb = scale(&mut fir::Resizer::new(), img, (0., 0., img.w as f64, img.h as f64), w, h, fir::FilterType::Bilinear);
    let (w, h) = (w as usize, h as usize);
    let mut m: Vec<f32> = thumb.px.chunks_exact(4).map(|p| luma(p) / 255.).collect();
    // Three box passes are close to a gaussian; radius ~4% of the photo keeps halos wide and invisible.
    for _ in 0..3 {
        m = blur_rows(&m, w, h, 7);
        m = blur_rows(&m, h, w, 7);
    }
    Stats { thumb, mask: (w, h, m) }
}

/// Box blur along rows, written out transposed: call twice for both directions.
fn blur_rows(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut out = vec![0f32; src.len()];
    for y in 0..h {
        for x in 0..w {
            let (a, b) = (x.saturating_sub(r), (x + r + 1).min(w));
            out[x * h + y] = src[y * w + a..y * w + b].iter().sum::<f32>() / (b - a) as f32;
        }
    }
    out
}

fn luma(p: &[u8]) -> f32 {
    0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32
}

/// One-press fix: stretch the levels to the photo's real range, then nudge the midtones.
pub fn auto(st: &Stats) -> Adjust {
    let at = |q: f32, f: fn(&[u8]) -> f32| {
        let mut v: Vec<f32> = st.thumb.px.chunks_exact(4).filter(|p| p[3] > 128).map(|p| f(p) / 255.).collect();
        v.sort_unstable_by(f32::total_cmp);
        v.get((v.len().saturating_sub(1) as f32 * q) as usize).copied()
    };
    // Darkest and brightest channel, not brightness: stretching must not crush a dark colour to black.
    let (Some(lo), Some(mid), Some(hi)) =
        (at(0.005, |p| p[0].min(p[1]).min(p[2]) as f32), at(0.5, |p| luma(p)), at(0.995, |p| p[0].max(p[1]).max(p[2]) as f32))
    else {
        return Adjust::default();
    };
    let black = (lo * 0.7).clamp(0., 0.20);
    let white = ((1. - hi) * 0.9).clamp(0., 0.40);
    let mid = ((mid - black) / (1. - black - white)).clamp(0.02, 0.98);
    // Gamma that would land the median on 0.46, applied at half strength.
    let light = ((mid.ln() / 0.46f32.ln()).log2() * 0.5).clamp(-0.10, 0.5);
    let mut a = Adjust { black, white, ..Default::default() };
    a.s = [light, 0.10, 0.10, 0., if mid < 0.35 { 0.25 } else { 0.10 }, 0., 0.10, 0.];
    a
}

/// `Adjust` boiled down to tables: one lookup per channel, one 3x3, optional local gain.
struct Look {
    lut: [[f32; 256]; 3],
    m: [[f32; 3]; 3],
    shadows: f32,
    highlights: f32,
    vignette: f32,
}

impl Look {
    fn new(a: &Adjust) -> Look {
        let [light, contrast, color, warmth, shadows, highlights, _, vignette] = a.s;
        let gain = [1. + 0.16 * warmth, 1. + 0.02 * warmth, 1. - 0.20 * warmth];
        let gamma = 2f32.powf(-light);
        let lut = gain.map(|g| {
            std::array::from_fn(|i| {
                let mut v = i as f32 / 255.;
                if a.invert {
                    v = 1. - v;
                }
                v = ((v - a.black) / (1. - a.black - a.white)).clamp(0., 1.).powf(gamma);
                v = (v * g).min(1.);
                v = if contrast >= 0. { v + contrast * (v * v * (3. - 2. * v) - v) } else { 0.5 + (v - 0.5) * (1. + 0.6 * contrast) };
                (v * (1. - 0.24 * a.fade) + 0.15 * a.fade) * 255.
            })
        });
        let k = 1. + color;
        let l = [0.299, 0.587, 0.114];
        const SEPIA: [[f32; 3]; 3] = [[0.393, 0.769, 0.189], [0.349, 0.686, 0.168], [0.272, 0.534, 0.131]];
        let m = std::array::from_fn(|r| {
            std::array::from_fn(|c| {
                let v = l[c] * (1. - k) + if r == c { k } else { 0. };
                v * (1. - a.sepia) + SEPIA[r][c] * 0.9 * a.sepia
            })
        });
        Look { lut, m, shadows, highlights, vignette }
    }
}

/// Filters RGBA pixels in place. `uv` = where this buffer sits inside the photo (x, y, w, h in 0..1),
/// so a zoomed-in preview and the full-size save come out the same.
pub fn apply_look(px: &mut [u8], w: usize, a: &Adjust, st: &Stats, uv: (f64, f64, f64, f64)) {
    if *a == Adjust::default() || px.is_empty() {
        return;
    }
    let look = Look::new(a);
    let h = px.len() / 4 / w;
    let local = look.shadows != 0. || look.highlights != 0.;
    let (mw, mh, mask) = (st.mask.0, st.mask.1, &st.mask.2);
    px.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
        let v = (uv.1 + uv.3 * (y as f64 + 0.5) / h as f64) as f32;
        let my = (v * mh as f32 - 0.5).clamp(0., (mh - 1) as f32);
        let (y0, fy) = (my as usize, my.fract());
        let y1 = (y0 + 1).min(mh - 1);
        for (x, p) in row.chunks_exact_mut(4).enumerate() {
            let c = [look.lut[0][p[0] as usize], look.lut[1][p[1] as usize], look.lut[2][p[2] as usize]];
            let mut g = 1f32;
            if local || look.vignette != 0. {
                let u = (uv.0 + uv.2 * (x as f64 + 0.5) / w as f64) as f32;
                if local {
                    let mx = (u * mw as f32 - 0.5).clamp(0., (mw - 1) as f32);
                    let (x0, fx) = (mx as usize, mx.fract());
                    let x1 = (x0 + 1).min(mw - 1);
                    let top = mask[y0 * mw + x0] * (1. - fx) + mask[y0 * mw + x1] * fx;
                    let bot = mask[y1 * mw + x0] * (1. - fx) + mask[y1 * mw + x1] * fx;
                    let own = (0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2]) / 255.;
                    let k = 0.6 * (top * (1. - fy) + bot * fy) + 0.4 * own;
                    let d = 1. - k;
                    g *= 1. + look.shadows * if look.shadows > 0. { 1.6 } else { 0.9 } * d * d * d;
                    g *= 1. + look.highlights * if look.highlights > 0. { 0.35 } else { 0.55 } * k * k;
                }
                let (dx, dy) = (u - 0.5, v - 0.5);
                let r2 = (dx * dx + dy * dy) * 2.;
                g *= (1. - look.vignette * r2 * r2.sqrt() * 1.1).max(0.);
            }
            for i in 0..3 {
                let m = &look.m[i];
                p[i] = ((c[0] * m[0] + c[1] * m[1] + c[2] * m[2]) * g + 0.5) as u8; // `as` saturates
            }
        }
    });
    if a.s[6] != 0. {
        sharpen(px, w, h, if a.s[6] > 0. { a.s[6] * 1.8 } else { a.s[6] });
    }
}

/// 3x3 unsharp mask; a negative amount blends towards the blur instead.
fn sharpen(px: &mut [u8], w: usize, h: usize, amt: f32) {
    if w < 3 || h < 3 {
        return;
    }
    let src = px.to_vec();
    let k = (amt * 256.) as i32;
    px.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
        if y == 0 || y == h - 1 {
            return;
        }
        let line = |yy: usize| &src[yy * w * 4..(yy + 1) * w * 4];
        let (a, b, c) = (line(y - 1), line(y), line(y + 1));
        for x in 1..w - 1 {
            for i in x * 4..x * 4 + 3 {
                let s = |l: &[u8], o: usize| l[o] as i32;
                let blur = s(a, i - 4) + 2 * s(a, i) + s(a, i + 4)
                    + 2 * s(b, i - 4) + 4 * s(b, i) + 2 * s(b, i + 4)
                    + s(c, i - 4) + 2 * s(c, i) + s(c, i + 4);
                let v = s(b, i);
                row[i] = (v + ((v * 16 - blur) * k + 2048) / 4096).clamp(0, 255) as u8;
            }
        }
    });
}

// ---------------------------------------------------------------- resample

pub fn scale(rs: &mut fir::Resizer, src: &Img, crop: (f64, f64, f64, f64), w: u32, h: u32, f: fir::FilterType) -> Img {
    let mut px = vec![0; w as usize * h as usize * 4];
    scale_into(rs, src, crop, w, h, fir::ResizeAlg::Convolution(f), &mut px);
    Img { w, h, px, alpha: src.alpha }
}

/// `crop` is in source pixels and may be fractional, which keeps slow pans and zooms from shimmering.
pub fn scale_into(rs: &mut fir::Resizer, src: &Img, crop: (f64, f64, f64, f64), w: u32, h: u32, alg: fir::ResizeAlg, out: &mut [u8]) {
    let ty = fir::PixelType::U8x4;
    let (sw, sh) = (src.w as f64, src.h as f64);
    let (x, y) = (crop.0.clamp(0., sw - 1e-3), crop.1.clamp(0., sh - 1e-3));
    let (cw, ch) = (crop.2.min(sw - x).max(1e-4), crop.3.min(sh - y).max(1e-4));
    let s = fir::images::ImageRef::new(src.w, src.h, &src.px, ty).expect("image size");
    let mut d = fir::images::Image::from_slice_u8(w, h, out, ty).expect("target size");
    let opt = fir::ResizeOptions::new().resize_alg(alg).crop(x, y, cw, ch).use_alpha(src.alpha);
    let _ = rs.resize(&s, &mut d, &opt);
}

// ---------------------------------------------------------------- save

/// Full-size result: the filter as seen on screen, cut to `part` if there is a selection.
pub fn bake(img: &Img, adj: &Adjust, part: Option<R>) -> Img {
    let r = part.unwrap_or(R { x: 0, y: 0, w: img.w, h: img.h });
    let mut o = crop(img, r);
    if *adj != Adjust::default() {
        // Measured on the whole photo, so a saved clip looks like it did inside the photo.
        let (w, h) = (img.w as f64, img.h as f64);
        let uv = (r.x as f64 / w, r.y as f64 / h, o.w as f64 / w, o.h as f64 / h);
        apply_look(&mut o.px, o.w as usize, adj, &stats(img), uv);
    }
    o
}

/// File bytes in the format `ext` names; anything unknown becomes JPEG.
pub fn encode(img: &Img, ext: &str, exif: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let exif = exif.and_then(clean_exif);
    let mut out = Vec::new();
    let (w, h) = (img.w, img.h);
    let rgb = || -> Vec<u8> {
        // JPEG and friends have no transparency: put see-through pixels on white, not on random colour.
        let mix = |c: u8, a: u8| ((c as u32 * a as u32 + 255 * (255 - a as u32) + 127) / 255) as u8;
        img.px.par_chunks_exact(4).flat_map_iter(|p| [mix(p[0], p[3]), mix(p[1], p[3]), mix(p[2], p[3])]).collect()
    };
    use image::ExtendedColorType::{Rgb8, Rgba8};
    let r = match ext {
        "png" => {
            use image::codecs::png::{CompressionType, FilterType, PngEncoder};
            let mut e = PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive);
            if let Some(x) = exif {
                let _ = e.set_exif_metadata(x);
            }
            if img.alpha { e.write_image(&img.px, w, h, Rgba8) } else { e.write_image(&rgb(), w, h, Rgb8) }
        }
        "webp" => {
            let mut e = image::codecs::webp::WebPEncoder::new_lossless(&mut out);
            if let Some(x) = exif {
                let _ = e.set_exif_metadata(x);
            }
            if img.alpha { e.write_image(&img.px, w, h, Rgba8) } else { e.write_image(&rgb(), w, h, Rgb8) }
        }
        "bmp" => image::codecs::bmp::BmpEncoder::new(&mut out).write_image(&rgb(), w, h, Rgb8),
        "tif" | "tiff" => {
            let e = image::codecs::tiff::TiffEncoder::new(Cursor::new(&mut out));
            if img.alpha { e.write_image(&img.px, w, h, Rgba8) } else { e.write_image(&rgb(), w, h, Rgb8) }
        }
        _ => {
            let mut e = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95);
            if let Some(x) = exif {
                let _ = e.set_exif_metadata(x);
            }
            e.write_image(&rgb(), w, h, Rgb8)
        }
    };
    r.map_err(|e| e.to_string())?;
    Ok(out)
}

/// Keep the photo's format when we can write it, otherwise JPEG (or PNG when there is transparency).
pub fn save_ext(src: &str, alpha: bool) -> &'static str {
    match src.to_ascii_lowercase().as_str() {
        "png" | "gif" | "ico" | "cur" | "icns" | "apng" | "tga" | "qoi" | "dds" | "svg" | "svgz" => "png",
        "webp" => "webp",
        "bmp" | "dib" if !alpha => "bmp",
        "tif" | "tiff" => "tif",
        _ if alpha => "png",
        _ => "jpg",
    }
}

/// `photo_crop.jpg`, then `photo_crop_2.jpg`... Never replaces a file: `create_new` fails if the name is taken,
/// even if another program grabs it between our check and our write.
pub fn save_tagged(dir: &Path, stem: &str, tag: &str, ext: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    let base = untag(stem);
    let mut n = 1u32;
    loop {
        let num = if n == 1 { String::new() } else { format!("_{n}") };
        let p = dir.join(format!("{base}_{tag}{num}.{ext}"));
        match std::fs::File::create_new(&p) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(data) {
                    drop(f);
                    let _ = std::fs::remove_file(&p); // our own half-written file
                    return Err(e);
                }
                return Ok(p);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// `photo_crop_2` -> `photo`, so a crop of a crop does not grow a tail of tags.
fn untag(stem: &str) -> &str {
    let s = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    let s = if s.len() < stem.len() { s.strip_suffix('_').unwrap_or(stem) } else { stem };
    match s.strip_suffix("_crop").or_else(|| s.strip_suffix("_edit")) {
        Some(b) if !b.is_empty() => b,
        _ => stem,
    }
}

/// Camera EXIF for a saved copy: upright orientation, and no embedded preview. The preview shows the
/// photo from BEFORE the crop, so copying it would leak what was cut away. Unreadable EXIF is dropped.
pub fn clean_exif(src: &[u8]) -> Option<Vec<u8>> {
    let mut b = src.to_vec();
    let le = match b.get(..4)? {
        [b'I', b'I', 42, 0] => true,
        [b'M', b'M', 0, 42] => false,
        _ => return None,
    };
    let u16at = |b: &[u8], i: usize| -> Option<usize> {
        let a: [u8; 2] = b.get(i..i.checked_add(2)?)?.try_into().ok()?;
        Some(if le { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) } as usize)
    };
    let u32at = |b: &[u8], i: usize| -> Option<usize> {
        let a: [u8; 4] = b.get(i..i.checked_add(4)?)?.try_into().ok()?;
        Some(if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) } as usize)
    };
    let find = |b: &[u8], ifd: usize, tag: usize| -> Option<usize> {
        (0..u16at(b, ifd)?).map(|i| ifd + 2 + i * 12).find(|&e| u16at(b, e) == Some(tag))
    };
    let ifd0 = u32at(&b, 4)?;
    let n0 = u16at(&b, ifd0)?;
    if let Some(e) = find(&b, ifd0, 0x0112) {
        let one = if le { [1, 0] } else { [0, 1] };
        b.get_mut(e + 8..e + 10)?.copy_from_slice(&one);
    }
    let next = ifd0 + 2 + n0 * 12;
    let ifd1 = u32at(&b, next)?;
    b.get_mut(next..next + 4)?.fill(0);
    if ifd1 != 0 {
        if let (Some(o), Some(l)) = (find(&b, ifd1, 0x0201), find(&b, ifd1, 0x0202)) {
            let (o, l) = (u32at(&b, o + 8)?, u32at(&b, l + 8)?);
            b.get_mut(o..o.checked_add(l)?)?.fill(0);
        } else {
            return None; // uncompressed or odd preview: do not risk it
        }
    }
    // Maker notes can hold a second, larger preview.
    if let Some(e) = find(&b, ifd0, 0x8769) {
        let sub = u32at(&b, e + 8)?;
        if let Some(m) = find(&b, sub, 0x927C) {
            let (len, off) = (u32at(&b, m + 4)?, u32at(&b, m + 8)?);
            if len > 4 {
                b.get_mut(off..off.checked_add(len)?)?.fill(0);
            }
        }
    }
    Some(b)
}

/// Lines for the info overlay: camera, lens, exposure, date.
pub fn exif_lines(raw: &[u8]) -> Vec<String> {
    let Ok(e) = exif::Reader::new().read_raw(raw.to_vec()) else { return vec![] };
    let get = |t: exif::Tag| {
        e.get_field(t, exif::In::PRIMARY)
            .map(|f| f.display_value().with_unit(&e).to_string().replace('"', "").trim().trim_end_matches(',').to_string())
            .filter(|s| !s.is_empty())
    };
    use exif::Tag;
    let shot: Vec<String> = [
        get(Tag::ExposureTime),
        get(Tag::FNumber),
        get(Tag::PhotographicSensitivity).map(|s| format!("ISO {s}")),
        get(Tag::FocalLength),
    ]
    .into_iter()
    .flatten()
    .collect();
    [get(Tag::Model), get(Tag::LensModel), (!shot.is_empty()).then(|| shot.join("   ")), get(Tag::DateTimeOriginal)]
        .into_iter()
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(w: u32, h: u32) -> Img {
        Img::new(w, h, (0..w * h).flat_map(|i| [(i % w) as u8, (i / w) as u8, 7, 255]).collect())
    }
    fn at(i: &Img, x: u32, y: u32) -> [u8; 2] {
        let k = ((y * i.w + x) * 4) as usize;
        [i.px[k], i.px[k + 1]]
    }
    #[test]
    fn a_wide_screen_gets_its_own_numbers() {
        let s = Screen::new(&moxcms::ColorProfile::new_display_p3().encode().unwrap()).unwrap();
        let mut px = vec![0xFF0000, 0xFFFFFF, 0, 0x808080];
        s.apply(&mut px);
        let near = |p: u32, want: [i32; 3]| [16, 8, 0].iter().zip(want).all(|(b, w)| ((p >> b & 255) as i32 - w).abs() <= 2);
        assert!(near(px[0], [234, 51, 35]) && near(px[1], [255; 3]) && near(px[2], [0; 3]) && near(px[3], [128; 3]), "{px:x?}");
        assert!(Screen::new(b"not a profile").is_none());
    }

    fn preset(name: &str) -> Adjust {
        PRESETS.iter().find(|p| p.0 == name).unwrap().1
    }

    #[test]
    fn turns_match_exif_and_undo_each_other() {
        let g = grid(70, 41);
        let r = orient(&g, 6);
        assert_eq!((r.w, r.h), (41, 70));
        assert_eq!(at(&r, 40, 0), [0, 0]); // turning right sends the top-left corner to the top-right
        assert_eq!(at(&orient(&g, 8), 0, 69), [0, 0]);
        assert_eq!(at(&orient(&g, 2), 69, 0), [0, 0]);
        assert_eq!(at(&orient(&g, 5), 3, 9), [9, 3]);
        assert_eq!(orient(&r, 8).px, g.px);
        for c in [2, 3, 4, 5, 7] {
            assert_eq!(orient(&orient(&g, c), c).px, g.px, "code {c}");
        }
    }

    #[test]
    fn crop_is_exact_and_clamped() {
        let c = crop(&grid(50, 40), R { x: 10, y: 5, w: 20, h: 10 });
        assert_eq!((c.w, c.h, at(&c, 0, 0), at(&c, 19, 9)), (20, 10, [10, 5], [29, 14]));
        let c = crop(&grid(50, 40), R { x: 45, y: 39, w: 99, h: 99 });
        assert_eq!((c.w, c.h), (5, 1));
    }

    #[test]
    fn untouched_look_changes_nothing_and_presets_do() {
        let g = grid(64, 64);
        let st = stats(&g);
        for (name, a) in PRESETS {
            let mut p = g.px.clone();
            apply_look(&mut p, 64, &a, &st, (0., 0., 1., 1.));
            assert_eq!(p == g.px, a == Adjust::default(), "{name}");
            assert!(p.chunks_exact(4).all(|p| p[3] == 255), "{name} touched alpha");
        }
        let mut p = g.px.clone();
        apply_look(&mut p, 64, &preset("B&W"), &st, (0., 0., 1., 1.));
        assert!(p.chunks_exact(4).all(|p| p[0].abs_diff(p[1]) <= 1 && p[1].abs_diff(p[2]) <= 1));
    }

    #[test]
    fn zoomed_preview_matches_full_filter() {
        // Same filter on the whole photo and on a cut-out of it must agree away from the edges.
        let g = grid(200, 120);
        let st = stats(&g);
        let a = preset("Punch");
        let mut whole = g.clone();
        apply_look(&mut whole.px, 200, &a, &st, (0., 0., 1., 1.));
        let r = R { x: 60, y: 30, w: 80, h: 50 };
        let mut part = crop(&g, r);
        apply_look(&mut part.px, 80, &a, &st, (0.3, 0.25, 0.4, 50. / 120.));
        let whole = crop(&whole, r);
        for y in 1..49 {
            for x in 1..79 {
                let (p, q) = (at(&part, x, y), at(&whole, x, y));
                assert!(p[0].abs_diff(q[0]) <= 1 && p[1].abs_diff(q[1]) <= 1, "{x},{y}: {p:?} {q:?}");
            }
        }
    }

    #[test]
    fn auto_stretches_a_flat_photo() {
        let flat = (0..64 * 64).flat_map(|i| [90 + (i % 64) as u8; 3].into_iter().chain([255])).collect();
        let g = Img::new(64, 64, flat);
        let st = stats(&g);
        let mut p = g.px.clone();
        apply_look(&mut p, 64, &auto(&st), &st, (0., 0., 1., 1.));
        let (lo, hi) = p.chunks_exact(4).fold((255, 0), |(l, h), p| (p[0].min(l), p[0].max(h)));
        assert!(hi - lo > 90, "range {lo}..{hi}");
    }

    #[test]
    fn pixelate_hides_only_the_box() {
        let g = grid(100, 100);
        let p = apply_op(&g, Op::Pixelate(R { x: 20, y: 20, w: 40, h: 40 }));
        assert_eq!(at(&p, 19, 19), at(&g, 19, 19));
        assert_eq!(at(&p, 60, 60), at(&g, 60, 60));
        assert_eq!(at(&p, 20, 20), at(&p, 27, 27));
        assert_ne!(at(&p, 20, 20), at(&g, 20, 20));
    }

    #[test]
    fn saving_never_overwrites() {
        let d = std::env::temp_dir().join(format!("leoview_test_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let save = |s: &str| save_tagged(&d, s, "crop", "jpg", s.as_bytes()).unwrap().file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(save("cat"), "cat_crop.jpg");
        assert_eq!(save("cat"), "cat_crop_2.jpg");
        assert_eq!(save("cat_crop"), "cat_crop_3.jpg");
        assert_eq!(std::fs::read(d.join("cat_crop.jpg")).unwrap(), b"cat");
        assert_eq!((untag("a_edit"), untag("a_crop_12"), untag("IMG_2041"), untag("_crop")), ("a", "a", "IMG_2041", "_crop"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn every_format_round_trips() {
        let mut g = grid(40, 30);
        for ext in ["png", "webp", "bmp", "tif", "jpg"] {
            let l = decode_bytes(&encode(&g, ext, None).unwrap(), None).unwrap();
            assert_eq!((l.img.w, l.img.h), (40, 30), "{ext}");
            assert!(l.img.px.iter().zip(&g.px).all(|(a, b)| a.abs_diff(*b) < 12), "{ext}");
        }
        g.px[3] = 0;
        let g = Img::new(40, 30, g.px);
        let l = decode_bytes(&encode(&g, "png", None).unwrap(), None).unwrap();
        assert!(l.img.alpha && l.img.px[3] == 0);
        // On JPEG the transparent pixel becomes white.
        let j = encode(&Img::new(16, 16, vec![0; 1024]), "jpg", None).unwrap();
        assert!(decode_bytes(&j, None).unwrap().img.px.iter().all(|&v| v > 250));
        // An icon holding a PNG without transparency.
        let mut ico = vec![0, 0, 1, 0, 1, 0, 9, 9, 0, 0, 1, 0, 24, 0, 0, 0, 0, 0, 22, 0, 0, 0];
        let mut png = vec![];
        image::DynamicImage::new_rgb8(9, 9).write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        ico.extend(png);
        assert_eq!(decode_bytes(&ico, None).unwrap().img.w, 9);
    }

    /// TIFF block with orientation 6, and a preview that must not survive.
    fn sample_exif() -> Vec<u8> {
        let mut b = b"II*\0\x08\0\0\0".to_vec();
        let entry = |t: u16, ty: u16, n: u32, v: u32| [&t.to_le_bytes()[..], &ty.to_le_bytes(), &n.to_le_bytes(), &v.to_le_bytes()].concat();
        b.extend(1u16.to_le_bytes());
        b.extend(entry(0x0112, 3, 1, 6));
        b.extend(26u32.to_le_bytes()); // IFD1 right after
        b.extend(2u16.to_le_bytes());
        b.extend(entry(0x0201, 4, 1, 56));
        b.extend(entry(0x0202, 4, 1, 6));
        b.extend(0u32.to_le_bytes());
        b.extend(b"SECRET");
        b
    }

    #[test]
    fn exif_copy_drops_the_old_preview() {
        let c = clean_exif(&sample_exif()).unwrap();
        assert!(!c.windows(6).any(|w| w == b"SECRET"));
        assert_eq!(image::metadata::Orientation::from_exif_chunk(&c).map(|o| o.to_exif()), Some(1));
        assert!(clean_exif(b"junk").is_none());
        for n in 0..sample_exif().len() {
            let _ = clean_exif(&sample_exif()[..n]); // truncated input must not panic
        }
        // And through a real JPEG: turned pixels are saved upright, not turned twice.
        let j = encode(&grid(32, 16), "jpg", Some(&sample_exif())).unwrap();
        let l = decode_bytes(&j, None).unwrap();
        assert_eq!((l.img.w, l.img.h), (32, 16));
        assert!(l.exif.is_some());
        assert!(!j.windows(6).any(|w| w == b"SECRET"));
    }

    #[test]
    fn a_tga_is_not_taken_for_a_mouse_pointer() {
        let mut f = Cursor::new(vec![]);
        image::RgbImage::from_pixel(9, 5, image::Rgb([200, 40, 10])).write_to(&mut f, ImageFormat::Tga).unwrap();
        let mut plain = vec![0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 0, 5, 0, 24, 0];
        plain.extend([10, 40, 200].repeat(45));
        for d in [f.into_inner(), plain] {
            let i = decode_bytes(&d, Some(ImageFormat::Tga)).unwrap().img;
            assert_eq!((i.w, i.h, &i.px[..4]), (9, 5, &[200, 40, 10, 255][..]));
        }
    }

    #[test]
    fn a_heic_named_jpg_opens() {
        let l = decode_bytes(include_bytes!("testdata/small.heic"), Some(ImageFormat::Jpeg)).unwrap();
        assert_eq!((l.img.w, l.img.h), (210, 130));
        let near = |x: usize, y: usize, want: [u8; 3]| {
            let at = (y * 210 + x) * 4;
            assert!(l.img.px[at..at + 3].iter().zip(want).all(|(a, b)| a.abs_diff(b) < 12), "{x},{y}: {:?}", &l.img.px[at..at + 4]);
        };
        near(20, 20, [200, 39, 60]);
        near(190, 110, [40, 215, 180]);
    }

    #[test]
    fn a_broken_heic_named_jpg_gets_a_message_and_no_crash() {
        let mut f = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic".to_vec();
        assert_eq!(decode_bytes(&f, Some(ImageFormat::Jpeg)).err().unwrap(), NO_CODEC);
        f.extend([0xFF; 64]);
        assert!(decode_bytes(&f, Some(ImageFormat::Jpeg)).is_err());
    }

    /// `LEO_DIR=folder cargo test --release -- --ignored whole_folder --nocapture`: opens every picture in it.
    /// With LEO_DUMP=folder every 25th (all, in a small folder) is also written there as raw RGBA.
    #[test]
    #[ignore]
    fn whole_folder() {
        let (dir, dump) = (std::env::var("LEO_DIR").unwrap(), std::env::var("LEO_DUMP").ok());
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| crate::shell::is_image(p) && !crate::shell::plays(p)).collect();
        files.sort();
        let (mut bad, mut ms) = (0, vec![]);
        for (i, p) in files.iter().enumerate() {
            let t = std::time::Instant::now();
            match decode(p) {
                Ok(l) => {
                    ms.push(t.elapsed().as_millis());
                    if l.animated {
                        println!("{} frames in {}", decode_frames(p).len(), p.display());
                    }
                    if let Some(d) = dump.as_ref().filter(|_| i % 25 == 0 || files.len() < 25) {
                        let name = format!("{}/{}_{}_{}.rgba", d, p.file_name().unwrap().to_string_lossy(), l.img.w, l.img.h);
                        std::fs::write(name, &l.img.px).unwrap();
                    }
                }
                Err(e) => (bad += 1, println!("BAD {} {e}", p.display())).1,
            }
        }
        ms.sort();
        println!("{} files, {bad} bad, median {} ms, slowest {} ms", files.len(), ms[ms.len() / 2], ms[ms.len() - 1]);
        assert_eq!(bad, 0);
    }

    #[test]
    fn huge_claimed_size_is_refused() {
        let mut f = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut f).encode(&[90; 16 * 16 * 3], 16, 16, image::ExtendedColorType::Rgb8).unwrap();
        let at = f.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap() + 5;
        f[at..at + 4].fill(0xFF); // 65535 x 65535
        assert!(decode_jpeg(&f).is_none());
        assert_eq!(decode_bytes(&f, None).err().unwrap(), "The picture is too large");
    }
}
