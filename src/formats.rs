//! The rarer picture formats. Each function gets the whole file and gives pixels, or a message for the user.
use crate::img::{self, Img, Loaded, MAX_BYTES};
use moxcms::{ColorProfile, DataColorSpace, Layout};
use rayon::prelude::*;
use std::sync::Arc;

const BAD: &str = "The file looks damaged or cut off";
const BIG: &str = "The picture is too large";

/// `None` when the content is none of these formats.
pub fn decode(data: &[u8]) -> Option<Result<Loaded, String>> {
    let r = match data {
        [0xFF, 0x0A, ..] | [0, 0, 0, 12, b'J', b'X', b'L', b' ', ..] => jxl(data),
        [0, 0, 0, 12, b'j', b'P', b' ', b' ', ..] | [0xFF, 0x4F, 0xFF, 0x51, ..] => jp2(data),
        [b'8', b'B', b'P', b'S', ..] => psd(data),
        [b'i', b'c', b'n', b's', ..] => icns(data),
        [0x1F, 0x8B, ..] => svg(data),
        _ if is_svg(data) => svg(data),
        _ => return None,
    };
    Some(r)
}

fn done(img: Img, exif: Option<Vec<u8>>, data: &[u8], animated: bool) -> Result<Loaded, String> {
    Ok(Loaded { img: Arc::new(img), exif, bytes: data.len() as u64, animated })
}

fn check(w: u32, h: u32) -> Result<usize, String> {
    let n = w as u64 * h as u64;
    if n == 0 { Err(BAD.into()) } else if n * 4 > MAX_BYTES { Err(BIG.into()) } else { Ok(n as usize) }
}

/// Interleaved 8-bit samples to RGBA in sRGB. `ink` CMYK has 255 for full ink, as in colour profiles.
fn to_rgba(w: u32, h: u32, s: &[u8], ch: usize, ink: bool, icc: Option<Vec<u8>>) -> Result<Img, String> {
    let n = check(w, h)?;
    if ch == 0 || s.len() < n * ch {
        return Err(BAD.into());
    }
    if ink {
        if ch < 4 {
            return Err(BAD.into());
        }
        let mut px = vec![0; n * 4];
        px.par_chunks_mut(4).zip(s.par_chunks(ch)).for_each(|(p, s)| p.copy_from_slice(&s[..4]));
        return Ok(cmyk(w, h, px, icc));
    }
    let mut px = vec![255; n * 4];
    px.par_chunks_mut(4).zip(s.par_chunks(ch)).for_each(|(p, s)| match *s {
        [g] => p[..3].fill(g),
        [g, a] => (p[..3].fill(g), p[3] = a).0,
        [r, g, b] => p[..3].copy_from_slice(&[r, g, b]),
        _ => p.copy_from_slice(&s[..4]),
    });
    Ok(img::finish(Img::new(w, h, px), icc, 1))
}

/// Printing inks to screen colours, through the file's profile when it has one.
pub fn cmyk(w: u32, h: u32, mut px: Vec<u8>, icc: Option<Vec<u8>>) -> Img {
    let own = icc.and_then(|i| ColorProfile::new_from_slice(&i).ok()).filter(|p| p.color_space == DataColorSpace::Cmyk);
    let t = own.and_then(|p| p.create_transform_8bit(Layout::Rgba, &ColorProfile::new_srgb(), Layout::Rgba, Default::default()).ok());
    px.par_chunks_mut(w as usize * 4 * 16).for_each(|rows| {
        if let Some(t) = &t {
            let src = rows.to_vec();
            let _ = t.transform(&src, rows);
        } else {
            for p in rows.chunks_exact_mut(4) {
                let k = 255 - p[3] as u32;
                (0..3).for_each(|i| p[i] = ((255 - p[i] as u32) * k / 255) as u8);
            }
        }
        rows.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    });
    Img { w, h, px, alpha: false }
}

/// Linear light to an sRGB byte.
pub fn gamma(v: f32) -> u8 {
    let v = v.clamp(0., 1.); // NaN becomes 0 in the cast
    let s = if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1. / 2.4) - 0.055 };
    (s * 255. + 0.5) as u8
}

/// HDR, EXR: light values, not screen values. Anything brighter than white is folded in softly instead of cut off.
pub fn from_light(w: u32, h: u32, px: &[f32]) -> Img {
    let top = |p: &[f32]| p[0].max(p[1]).max(p[2]);
    let bright = px.par_chunks(4).any(|p| top(p) > 1.);
    let out = px.par_chunks(4).flat_map_iter(|p| {
        let m = top(p);
        let k = if !bright || m <= 0.7 { 1. } else { (0.7 + 0.3 * (1. - (-(m - 0.7) / 0.3).exp())) / m.min(1e9) };
        [gamma(p[0] * k), gamma(p[1] * k), gamma(p[2] * k), (p[3].clamp(0., 1.) * 255. + 0.5) as u8]
    });
    Img::new(w, h, out.collect())
}

// ---------------------------------------------------------------- JPEG XL

fn open_jxl(data: &[u8]) -> Result<jxl_oxide::JxlImage, String> {
    let limit = jxl_oxide::AllocTracker::with_limit(MAX_BYTES as usize * 3); // it works in 32-bit samples
    let mut i = jxl_oxide::JxlImage::builder().alloc_tracker(limit).read(data).map_err(|_| BAD)?;
    check(i.width(), i.height())?;
    if i.original_icc().is_none() {
        i.request_color_encoding(jxl_oxide::EnumColourEncoding::srgb(jxl_oxide::RenderingIntent::Relative));
    }
    Ok(i)
}

fn jxl_frame(i: &jxl_oxide::JxlImage, n: usize) -> Result<(Img, u32), String> {
    let r = i.render_frame(n).map_err(|_| BAD)?;
    let mut s = r.stream();
    let (w, h, ch) = (s.width(), s.height(), s.channels() as usize);
    let mut buf = vec![0u8; check(w, h)? * ch];
    s.write_to_buffer(&mut buf);
    let icc = i.original_icc().map(|_| i.rendered_icc());
    let black = i.pixel_format().has_black();
    if black {
        buf.par_iter_mut().for_each(|v| *v = 255 - *v); // JPEG XL has 0 for full ink
    }
    Ok((to_rgba(w, h, &buf, ch, black, icc)?, r.duration()))
}

fn jxl(data: &[u8]) -> Result<Loaded, String> {
    let i = open_jxl(data)?;
    let exif = match i.aux_boxes().first_exif() {
        Ok(jxl_oxide::AuxBoxData::Data(e)) => e.payload().get(e.tiff_header_offset() as usize..).map(<[u8]>::to_vec),
        _ => None,
    };
    done(jxl_frame(&i, 0)?.0, exif, data, i.num_loaded_keyframes() > 1)
}

/// Frames with their time in ms.
pub fn jxl_frames(data: &[u8]) -> impl Iterator<Item = (Img, u32)> {
    let i = open_jxl(data).ok();
    let n = i.as_ref().map_or(0, |i| i.num_loaded_keyframes());
    (0..n).map_while(move |k| {
        let i = i.as_ref()?;
        let a = i.image_header().metadata.animation.as_ref()?;
        let (img, t) = jxl_frame(i, k).ok()?;
        Some((img, (t as u64 * 1000 * a.tps_denominator as u64 / (a.tps_numerator as u64).max(1)) as u32))
    })
}

// ---------------------------------------------------------------- JPEG 2000

fn jp2(data: &[u8]) -> Result<Loaded, String> {
    use hayro_jpeg2000::{ColorSpace, DecodeSettings, DecoderContext, Image};
    let i = Image::new(data, &DecodeSettings::default()).map_err(|_| BAD)?;
    let (w, h) = (i.width(), i.height());
    // The decoder holds four bytes per pixel and channel, all at once.
    if check(w, h)? as u64 * 4 * jp2_channels(data) > MAX_BYTES {
        return Err(BIG.into());
    }
    let mut ctx = DecoderContext::default();
    let d = i.decode(&mut ctx).map_err(|_| BAD)?;
    let (ch, s) = (d.components().len(), d.data_u8().map_err(|_| BAD)?);
    let (ink, icc) = match i.color_space() {
        ColorSpace::CMYK => (true, None),
        ColorSpace::Icc { profile, num_channels } => (*num_channels == 4, Some(profile.clone())),
        _ => (false, None),
    };
    done(to_rgba(w, h, &s, ch, ink, icc)?, None, data, false)
}

/// Channels a JPEG 2000 file can grow to. The library does not tell, so every header that looks right counts and the biggest wins.
fn jp2_channels(data: &[u8]) -> u64 {
    let num = |at: usize, n: usize| data.get(at..at + n).map_or(0, |b| b.iter().fold(0, |n, b| n << 8 | *b as u64));
    let (mut stored, mut mapped, mut palette) = (1, 0, false);
    for (i, w) in data.windows(4).enumerate() {
        match w {
            [0xFF, 0x4F, 0xFF, 0x51] => stored = num(i + 40, 2).max(stored),
            // Without a "cmap" every palette column becomes a channel. Box size 1: eight more bytes of size come first.
            b"pclr" if i >= 4 => {
                palette = true;
                mapped = num(i + if num(i - 4, 4) == 1 { 14 } else { 6 }, 1).max(mapped);
            }
            // Four bytes per channel. An unusual box size (0, 1) wraps round to "too many".
            b"cmap" if i >= 4 => mapped = (num(i - 4, 4).wrapping_sub(8) / 4).min(1 << 20).max(mapped),
            _ => {}
        }
    }
    if palette { stored + mapped } else { stored }
}

// ---------------------------------------------------------------- SVG

fn is_svg(data: &[u8]) -> bool {
    let head = &data[..data.len().min(1 << 16)];
    let start = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head).trim_ascii_start();
    start.first() == Some(&b'<') && head.windows(4).any(|w| w == b"<svg")
}

fn svg(data: &[u8]) -> Result<Loaded, String> {
    use resvg::{render, tiny_skia, usvg};
    use std::io::Read;
    static FONTS: std::sync::LazyLock<usvg::FontdbResolver> = std::sync::LazyLock::new(usvg::FontdbResolver::system);
    let mut text = vec![];
    if data.starts_with(&[0x1F, 0x8B]) {
        // A few KB can unpack to gigabytes.
        flate2::read::GzDecoder::new(data).take(64 << 20).read_to_end(&mut text).map_err(|_| BAD)?;
        if !is_svg(&text) {
            return Err(BAD.into());
        }
    }
    let src = if text.is_empty() { data } else { &text };
    // Pictures inside the file are fine; a link must not make us read other files.
    let image_href = usvg::ImageHrefResolver { resolve_string: Box::new(|_, _, _| None), ..Default::default() };
    let look = usvg::Resolvers { image_href, font: &*FONTS };
    let tree = usvg::Tree::from_data(src, &Default::default(), &look).map_err(|_| BAD)?;
    // Drawn large, so a small icon stays sharp when it fills the window.
    let (sw, sh) = (tree.size().width(), tree.size().height());
    let k = (2560. / sw.max(sh)).max(1.).min(16384. / sw.max(sh));
    let (w, h) = (((sw * k).round() as u32).max(1), ((sh * k).round() as u32).max(1));
    let mut map = tiny_skia::Pixmap::new(w, h).ok_or(BIG)?;
    render(&tree, tiny_skia::Transform::from_scale(w as f32 / sw, h as f32 / sh), &mut map.as_mut());
    let mut px = map.take();
    px.par_chunks_mut(4).for_each(|p| {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            (0..3).for_each(|i| p[i] = ((p[i] as u32 * 255 + a / 2) / a).min(255) as u8);
        }
    });
    done(Img::new(w, h, px), None, data, false)
}

// ---------------------------------------------------------------- Apple sound

/// AIFF and CAF with plain samples, as the WAV that Windows plays. None: something else, or packed.
pub fn to_wav(d: &[u8]) -> Option<Vec<u8>> {
    let long = |i: usize| Some(u32::from_be_bytes(d.get(i..i + 4)?.try_into().ok()?));
    let short = |i: usize| Some(u16::from_be_bytes(d.get(i..i + 2)?.try_into().ok()?));
    // tag in the WAV (1 numbers, 3 floats, 6 A-law, 7 u-law), channels, rate, bits, little-endian
    let (mut look, mut sound) = (None, None);
    let caf = d.starts_with(b"caff");
    if !caf && !(d.starts_with(b"FORM") && matches!(d.get(8..12)?, b"AIFF" | b"AIFC")) {
        return None;
    }
    let mut i = if caf { 8 } else { 12 };
    while let Some(name) = d.get(i..i + 4) {
        let (at, len) = if caf { (i + 12, (long(i + 4)? as usize) << 32 | long(i + 8)? as usize) } else { (i + 8, long(i + 4)? as usize) };
        let end = at.saturating_add(len).min(d.len()); // CAF may say -1: up to the end
        match name {
            b"COMM" => {
                let rate = long(at + 10)? as f64 * 2f64.powi((short(at + 8)? & 0x7FFF) as i32 - 16383 - 31);
                let (tag, bits, little) = match if d[11] == b'C' { d.get(at + 18..at + 22)? } else { b"NONE" } {
                    b"NONE" | b"twos" | b"in24" | b"in32" => (1, short(at + 6)?.next_multiple_of(8), false),
                    b"sowt" => (1, short(at + 6)?.next_multiple_of(8), true),
                    b"fl32" | b"FL32" => (3, 32, false),
                    b"fl64" | b"FL64" => (3, 64, false),
                    b"alaw" | b"ALAW" => (6, 8, true),
                    b"ulaw" | b"ULAW" => (7, 8, true),
                    _ => return None,
                };
                look = Some((tag, short(at)? as u32, rate, bits as u32, little));
            }
            b"desc" => {
                let (rate, flags) = (f64::from_bits((long(at)? as u64) << 32 | long(at + 4)? as u64), long(at + 12)?);
                let tag = match d.get(at + 8..at + 12)? {
                    b"lpcm" => 1 + (flags & 1) * 2,
                    b"alaw" => 6,
                    b"ulaw" => 7,
                    _ => return None,
                };
                look = Some((tag, long(at + 24)?, rate, if tag > 3 { 8 } else { long(at + 28)? }, flags & 2 != 0));
            }
            b"SSND" => sound = d.get(at.checked_add(8 + long(at)? as usize)?..end),
            b"data" => sound = d.get(at + 4..end),
            _ => {}
        }
        i = end + (!caf && len % 2 == 1) as usize;
    }
    let ((tag, ch, rate, bits, little), sound) = (look?, sound?);
    if !(1..=8).contains(&ch) || !(1000. ..=768000.).contains(&rate) || !matches!(bits, 8 | 16 | 24 | 32 | 64) {
        return None;
    }
    let (rate, step, n) = (rate as u32, (bits / 8) as usize, bits / 8 * ch);
    let sound = &sound[..sound.len() / n as usize * n as usize];
    let len = u32::try_from(sound.len()).ok().filter(|l| *l < u32::MAX - 64)?;
    let mut w = Vec::with_capacity(sound.len() + 44);
    w.extend(b"RIFF");
    w.extend((len + 36).to_le_bytes());
    w.extend(b"WAVEfmt \x10\0\0\0");
    w.extend((tag as u16).to_le_bytes());
    w.extend((ch as u16).to_le_bytes());
    [rate, rate * n].iter().for_each(|v| w.extend(v.to_le_bytes()));
    w.extend((n as u16).to_le_bytes());
    w.extend((bits as u16).to_le_bytes());
    w.extend(b"data");
    w.extend(len.to_le_bytes());
    w.extend(sound);
    if tag == 1 && bits == 8 {
        w[44..].iter_mut().for_each(|b| *b ^= 0x80); // WAV counts small samples from 0
    } else if !little {
        w[44..].par_chunks_exact_mut(step).for_each(|s| s.reverse());
    }
    Some(w)
}

// ---------------------------------------------------------------- Photoshop

/// Reads big-endian numbers and blocks; running past the end is `None`.
struct Rd<'a>(&'a [u8]);
impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }
    fn num(&mut self, bytes: usize) -> Option<usize> {
        Some(self.take(bytes)?.iter().fold(0, |n, b| n << 8 | *b as usize))
    }
}

/// The merged picture Photoshop keeps next to the layers.
fn psd(data: &[u8]) -> Result<Loaded, String> {
    let (img, exif) = psd_merged(data).ok_or(BAD)??;
    done(img, exif, data, false)
}

type Merged = Result<(Img, Option<Vec<u8>>), String>;

fn psd_merged(data: &[u8]) -> Option<Merged> {
    let mut r = Rd(data);
    r.take(4)?;
    let long = if r.num(2)? == 2 { 8 } else { 4 }; // .psb has wider lengths
    r.take(6)?;
    let (ch, h, w, depth, mode) = (r.num(2)?, r.num(4)?, r.num(4)?, r.num(2)?, r.num(2)?);
    let n = match check(w as u32, h as u32) {
        Ok(n) if n as u64 * 4 * (depth as u64).div_ceil(8) <= MAX_BYTES => n,
        Ok(_) => return Some(Err(BIG.into())),
        Err(e) => return Some(Err(e)),
    };
    let len = r.num(4)?;
    let palette = r.take(len)?;
    let len = r.num(4)?;
    let mut res = Rd(r.take(len)?);
    let (mut icc, mut exif, mut small, mut merged) = (None, None, None, true);
    while res.take(4) == Some(b"8BIM") {
        let id = res.num(2)?;
        let name = res.num(1)?;
        res.take(name | 1)?; // name and its length byte fill an even number of bytes
        let len = res.num(4)?;
        let body = res.take(len)?;
        res.take(len & 1);
        match id {
            1039 => icc = Some(body.to_vec()),
            1058 => exif = Some(body.to_vec()),
            1036 => small = body.get(28..),
            1057 => merged = body.get(4) != Some(&0),
            _ => {}
        }
    }
    let len = r.num(long)?;
    let mut layers = Rd(r.take(len)?);
    // A negative layer count says that the first extra channel is the transparency.
    let clear = layers.num(long).is_some_and(|n| n > 0) && layers.num(2).is_some_and(|c| c >> 15 == 1);
    if !merged {
        // Saved without "Maximize compatibility": only the small preview is left.
        let p = small.filter(|s| s.starts_with(&[0xFF, 0xD8])).and_then(|s| img::decode_bytes(s, None).ok());
        return Some(p.map(|l| (Img::clone(&l.img), exif)).ok_or("This Photoshop file was saved without its merged picture".into()));
    }
    let colours = match mode {
        0 | 1 | 2 | 8 => 1,
        3 | 9 => 3,
        4 => 4,
        _ => return Some(Err("LeoView cannot show this Photoshop colour mode".into())),
    };
    let take = (colours + (clear && mode != 4) as usize).min(ch);
    if ch < colours || !matches!(depth, 1 | 8 | 16 | 32) {
        return None;
    }
    let row = (w * depth).div_ceil(8);
    if (row * h * take) as u64 > MAX_BYTES {
        return Some(Err(BIG.into()));
    }
    let packing = r.num(2)?;
    let raw: Vec<u8> = match packing {
        0 => r.take(row * h * take)?.to_vec(),
        1 => {
            let sizes = r.take(ch * h * long / 2)?;
            let mut out = Vec::with_capacity(row * h * take);
            for s in sizes.chunks_exact(long / 2).take(h * take) {
                let len = Rd(s).num(long / 2)?;
                unpack(r.take(len)?, &mut out, row);
            }
            out
        }
        _ => return Some(Err("LeoView cannot read this kind of Photoshop file".into())),
    };
    let sample = |c: usize, x: usize, y: usize| -> u8 {
        let at = (c * h + y) * row;
        match depth {
            1 => 255 * (raw[at + x / 8] >> (7 - x % 8) & 1 ^ 1), // 1 is black
            8 => raw[at + x],
            16 => raw[at + x * 2],
            _ => gamma(f32::from_be_bytes(raw[at + x * 4..at + x * 4 + 4].try_into().unwrap())),
        }
    };
    let mut s = vec![0u8; n * take];
    s.par_chunks_mut(w * take).enumerate().for_each(|(y, row)| {
        row.chunks_exact_mut(take).enumerate().for_each(|(x, p)| p.iter_mut().enumerate().for_each(|(c, v)| *v = sample(c, x, y)));
    });
    if mode == 2 && take == 1 {
        let table = palette.get(..768)?;
        s = s.iter().flat_map(|&i| [table[i as usize], table[i as usize + 256], table[i as usize + 512]]).collect();
        return Some(to_rgba(w as u32, h as u32, &s, 3, false, icc).map(|i| (i, exif)));
    }
    match mode {
        4 => s.par_iter_mut().for_each(|v| *v = 255 - *v), // stored as "no ink"
        9 => s.par_chunks_mut(take).for_each(lab),
        _ => {}
    }
    if take > colours {
        // The merged picture lies on white; take the white out again.
        s.par_chunks_mut(take).for_each(|p| {
            let a = p[colours] as i32;
            if a > 0 {
                p[..colours].iter_mut().for_each(|v| *v = ((*v as i32 - 255 + a) * 255 / a).clamp(0, 255) as u8);
            }
        });
    }
    let icc = icc.filter(|_| mode != 9 && depth != 32);
    Some(to_rgba(w as u32, h as u32, &s, take, mode == 4, icc).map(|i| (i, exif)))
}

/// PackBits: one row, always exactly `row` bytes long afterwards.
fn unpack(mut src: &[u8], out: &mut Vec<u8>, row: usize) {
    let end = out.len() + row;
    while let ([n, rest @ ..], true) = (src, out.len() < end) {
        src = rest;
        match *n as i8 {
            -128 => {}
            n if n >= 0 => {
                let (a, b) = src.split_at((n as usize + 1).min(src.len()));
                out.extend(a);
                src = b;
            }
            n => {
                let Some(v) = src.first() else { break };
                out.extend(std::iter::repeat_n(*v, 1 - n as isize as usize));
                src = &src[1..];
            }
        }
    }
    out.resize(end, 0);
}

/// Photoshop's Lab (D50) to sRGB, in place.
fn lab(p: &mut [u8]) {
    let l = (p[0] as f32 * 100. / 255. + 16.) / 116.;
    let f = |v: f32| if v > 6. / 29. { v * v * v } else { (v - 4. / 29.) * 3. * (6f32 / 29.).powi(2) };
    let (x, y, z) = (f(l + (p[1] as f32 - 128.) / 500.) * 0.9642, f(l), f(l - (p[2] as f32 - 128.) / 200.) * 0.8249);
    p[0] = gamma(3.1339 * x - 1.6169 * y - 0.4906 * z);
    p[1] = gamma(-0.9788 * x + 1.9161 * y + 0.0335 * z);
    p[2] = gamma(0.0719 * x - 0.2290 * y + 1.4052 * z);
}

// ---------------------------------------------------------------- Apple icons

/// The largest picture inside that can be read.
fn icns(data: &[u8]) -> Result<Loaded, String> {
    let mut r = Rd(data.get(8..).ok_or(BAD)?);
    let mut parts: Vec<(&[u8], &[u8])> = vec![];
    while let (Some(kind), Some(len)) = (r.take(4), r.num(4)) {
        let Some(body) = r.take(len.saturating_sub(8)) else { break };
        parts.push((kind, body));
    }
    let part = |k: &[u8]| parts.iter().find(|p| p.0 == k).map(|p| p.1);
    let planes = |body: &[u8], side: usize, n: usize| -> Vec<u8> {
        let (mut out, mut s) = (Vec::with_capacity(side * side * n), body);
        while let ([b, rest @ ..], true) = (s, out.len() < side * side * n) {
            let k = *b as usize;
            if k < 128 {
                let (a, b) = rest.split_at((k + 1).min(rest.len()));
                out.extend(a);
                s = b;
            } else {
                let Some(v) = rest.first() else { break };
                out.extend(std::iter::repeat_n(*v, k - 125));
                s = &rest[1..];
            }
        }
        out.resize(side * side * n, 0);
        out
    };
    let mut best: Option<Img> = None;
    let mut offer = |i: Img| {
        if best.as_ref().is_none_or(|b| i.w > b.w) {
            best = Some(i);
        }
    };
    for (kind, body) in &parts {
        let picture = body.starts_with(b"\x89PNG") || body.starts_with(&[0, 0, 0, 12, b'j', b'P']) || body.starts_with(&[0xFF, 0x4F, 0xFF, 0x51]);
        if picture {
            if let Ok(l) = img::decode_bytes(body, None) {
                offer(Img::clone(&l.img));
            }
            continue;
        }
        let (side, mask): (usize, &[u8]) = match *kind {
            b"is32" => (16, b"s8mk"),
            b"il32" => (32, b"l8mk"),
            b"ih32" => (48, b"h8mk"),
            b"it32" => (128, b"t8mk"),
            b"ic04" => (16, b""),
            b"ic05" => (32, b""),
            _ => continue,
        };
        let n = side * side;
        let px = if let Some(argb) = body.strip_prefix(b"ARGB") {
            let p = planes(argb, side, 4);
            (0..n).flat_map(|i| [p[n + i], p[2 * n + i], p[3 * n + i], p[i]]).collect()
        } else {
            let body = if *kind == b"it32" { body.get(4..).unwrap_or(&[]) } else { body };
            let p = if body.len() == n * 4 { (0..3).flat_map(|c| body.iter().skip(c + 1).step_by(4).copied()).collect() } else { planes(body, side, 3) };
            let m = part(mask);
            (0..n).flat_map(|i| [p[i], p[n + i], p[2 * n + i], m.and_then(|m| m.get(i)).copied().unwrap_or(255)]).collect()
        };
        offer(Img::new(side as u32, side as u32, px));
    }
    done(best.ok_or(BAD)?, None, data, false)
}

// ---------------------------------------------------------------- camera RAW

/// The biggest finished JPEG a camera put into its RAW file: what it showed on its own screen.
pub fn raw_preview(data: &[u8]) -> Option<Loaded> {
    use zune_core::{bytestream::ZCursor, options::DecoderOptions};
    let opt = DecoderOptions::default().set_max_width(65535).set_max_height(65535);
    let mut found: Vec<(usize, usize)> = vec![];
    let mut at = 0;
    while let Some(i) = data[at..].windows(3).position(|w| w == [0xFF, 0xD8, 0xFF]) {
        at += i;
        let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&data[at..]), opt);
        if d.decode_headers().is_ok() {
            found.extend(d.info().map(|i| (i.width as usize * i.height as usize, at)));
        }
        at += 3;
    }
    found.sort();
    let l = found.iter().rev().find_map(|&(_, at)| img::decode_bytes(&data[at..], None).ok())?;
    // The turn is in the preview itself or, more often, in the RAW file around it.
    let turned = l.exif.as_deref().and_then(image::metadata::Orientation::from_exif_chunk).is_some();
    let code = image::metadata::Orientation::from_exif_chunk(data).map_or(1, |o| o.to_exif());
    let img = if !turned && code > 1 { Arc::new(img::orient(&l.img, code)) } else { l.img };
    Some(Loaded { img, exif: l.exif, bytes: data.len() as u64, animated: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(d: &[u8]) -> Arc<Img> {
        decode(d).expect("known format").unwrap().img
    }

    /// A PSD of `w` x 1 pixels, planes given one after another; `layers` is the layer count.
    fn psd_file(mode: u16, ch: u16, w: u32, packed: bool, layers: i16, planes: &[u8]) -> Vec<u8> {
        let mut f = b"8BPS\0\x01\0\0\0\0\0\0".to_vec();
        f.extend(ch.to_be_bytes());
        f.extend(1u32.to_be_bytes());
        f.extend(w.to_be_bytes());
        f.extend([0, 8]);
        f.extend(mode.to_be_bytes());
        f.extend([0; 8]); // no palette, no resources
        f.extend(8u32.to_be_bytes());
        f.extend(4u32.to_be_bytes());
        f.extend(layers.to_be_bytes());
        f.extend([0, 0]);
        f.extend((packed as u16).to_be_bytes());
        if packed {
            (0..ch).for_each(|_| f.extend([0, 2]));
            planes.chunks(w as usize).for_each(|p| f.extend([(1 - w as i32) as i8 as u8, p[0]]));
        } else {
            f.extend(planes);
        }
        f
    }

    #[test]
    fn photoshop_modes() {
        assert_eq!(open(&psd_file(3, 3, 2, false, 0, &[10, 20, 30, 40, 50, 60])).px, [10, 30, 50, 255, 20, 40, 60, 255]);
        assert_eq!(open(&psd_file(3, 3, 3, true, 0, &[9, 9, 9, 8, 8, 8, 7, 7, 7])).px, [9, 8, 7, 255].repeat(3));
        // Half transparent red over the white Photoshop puts below it.
        assert_eq!(open(&psd_file(3, 4, 1, false, -1, &[255, 127, 127, 128])).px, [255, 0, 0, 128]);
        // The same extra channel is only a stored selection when no layer says so.
        assert_eq!(open(&psd_file(3, 4, 1, false, 1, &[255, 127, 127, 128])).px, [255, 127, 127, 255]);
        assert_eq!(open(&psd_file(4, 4, 1, false, 0, &[0, 255, 255, 255])).px, [0, 255, 255, 255]);
        let l = open(&psd_file(9, 3, 1, false, 0, &[255, 128, 128]));
        assert!(l.px.iter().all(|v| *v > 250), "{:?}", l.px);
        let whole = psd_file(3, 3, 3, true, 0, &[9; 9]);
        (0..whole.len()).for_each(|n| drop(decode(&whole[..n]))); // cut off anywhere: no panic
    }

    #[test]
    fn svg_is_sharp_and_reads_no_other_file() {
        let s = br##"<?xml version="1.0"?><!-- x --><svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="10" height="10" fill="#c81e3c"/></svg>"##;
        let i = open(s);
        assert_eq!((i.w, i.h, &i.px[..4], i.px[i.w as usize * 4 - 1]), (2560, 1280, &[200, 30, 60, 255][..], 0));
        assert!(!is_svg(b"<html><body>hello</body></html>") && !is_svg(b"plain <svg"));
        let link = br#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"><image width="9" height="9" href="C:/Windows/Web/Screen/img100.jpg"/></svg>"#;
        assert!(open(link).px.iter().all(|v| *v == 0));
    }

    #[test]
    fn apple_sound_becomes_wav() {
        let part = |k: &[u8], b: &[u8]| [k, &(b.len() as u32).to_be_bytes(), b].concat();
        let comm = [&[0u8, 2, 0, 0, 0, 1, 0, 16, 0x40, 0x0E, 0xAC, 0x44][..], &[0; 6]].concat();
        let f = [&b"FORM\0\0\0\0AIFF"[..], &part(b"COMM", &comm), &part(b"SSND", &[0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4])].concat();
        let w = to_wav(&f).unwrap();
        assert_eq!((&w[20..36], &w[44..]), (&[1, 0, 2, 0, 0x44, 0xAC, 0, 0, 0x10, 0xB1, 2, 0, 4, 0, 16, 0][..], &[2, 1, 4, 3][..]));
        for n in 0..f.len() {
            let _ = to_wav(&f[..n]); // cut short: no panic
        }
        let _ = to_wav(&[&f[..16], &[255; 60]].concat());
        assert!(to_wav(b"RIFF").is_none());
    }

    #[test]
    fn small_files_cannot_ask_for_endless_memory() {
        // 2 MB of "repeat 128 times" for a row of 10 bytes.
        let mut out = vec![];
        unpack(&[0x81, 7].repeat(1 << 20), &mut out, 10);
        assert_eq!(out, [7; 10]);
        assert!(out.capacity() < 1000);
        // A codestream header with 16384 channels, and a palette that maps 50000.
        let mut j = vec![0xFF, 0x4F, 0xFF, 0x51];
        j.resize(40, 0);
        j.extend([0x40, 0]);
        assert_eq!(jp2_channels(&j), 16384);
        // No "cmap": the 200 columns count, also behind a long box header.
        let short = [&j[..], &[0, 0, 0, 99], b"pclr", &[0, 1, 200]].concat();
        assert_eq!(jp2_channels(&short), 16584);
        let long = [&j[..], &[0, 0, 0, 1], b"pclr", &[0, 0, 0, 0, 0, 0, 0, 99, 0, 1, 200]].concat();
        assert_eq!(jp2_channels(&long), 16584);
        j.extend(b"\0\0\0\x0bpclr\0\x01\x03");
        j.extend((8 + 50000 * 4u32).to_be_bytes());
        j.extend(b"cmap");
        assert_eq!(jp2_channels(&j), 66384);
    }

    #[test]
    fn a_photoshop_preview_is_never_another_photoshop_file() {
        // No merged picture, and the "preview" is a Photoshop file that opens on its own.
        let inner = psd_file(3, 3, 4, false, 0, &[90; 4 * 4 * 3]);
        assert!(psd(&inner).is_ok());
        let res = |id: u16, b: &[u8]| [&b"8BIM"[..], &id.to_be_bytes(), &[0, 0], &(b.len() as u32).to_be_bytes(), b, &[0][..b.len() & 1]].concat();
        let all = [res(1057, &[0; 6]), res(1036, &[&[0; 28][..], &inner].concat())].concat();
        let f = [&b"8BPS\0\x01"[..], &[0; 6], &[0, 3, 0, 0, 0, 1, 0, 0, 0, 1, 0, 8, 0, 3, 0, 0, 0, 0], &(all.len() as u32).to_be_bytes(), &all, &[0; 4]].concat();
        assert_eq!(psd(&f).err().unwrap(), "This Photoshop file was saved without its merged picture");
    }

    #[test]
    fn old_apple_icon() {
        let mut body = vec![];
        [200u8, 30, 60].iter().for_each(|c| body.extend([255, *c, 251, *c])); // 130 + 126 = 256 pixels
        let part = |k: &[u8], b: &[u8]| [k, &(b.len() as u32 + 8).to_be_bytes(), b].concat();
        let f = [&b"icns\0\0\0\0"[..], &part(b"is32", &body), &part(b"s8mk", &[128; 256])].concat();
        let i = open(&f);
        assert_eq!((i.w, i.h, &i.px[..4], &i.px[1020..]), (16, 16, &[200, 30, 60, 128][..], &[200, 30, 60, 128][..]));
    }

    #[test]
    fn light_beyond_white_keeps_its_shades() {
        let i = from_light(3, 1, &[0.5, 0.5, 0.5, 1., 2., 2., 2., 1., 4., 0., 0., 1.]);
        assert_eq!(i.px[0], 188);
        assert!(i.px[4] > 240 && i.px[8] >= i.px[4] && i.px[9] == 0, "{:?}", i.px);
        assert_eq!(from_light(1, 1, &[1., 0., f32::NAN, 1.]).px, [255, 0, 0, 255]);
    }

    #[test]
    fn raw_files_show_the_camera_preview() {
        let jpg = |w: u32, h: u32| img::encode(&Img::new(w, h, vec![90; (w * h * 4) as usize]), "jpg", None).unwrap();
        // A TIFF head that says "turn right", then a small and a large preview.
        let head = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let l = raw_preview(&[&head[..], &jpg(16, 8), &[7; 99], &jpg(64, 32), &[7; 9]].concat()).unwrap();
        assert_eq!((l.img.w, l.img.h), (32, 64));
        assert!(raw_preview(&[7; 5000]).is_none());
    }
}
