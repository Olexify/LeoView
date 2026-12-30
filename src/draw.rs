//! A pixel buffer the size of the window, with the few shapes the overlays need.
use crate::img::Img;
use crate::shell::{dib_header, wide};
use rayon::prelude::*;
use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::core::PCWSTR;

pub const TEXT: u32 = 0xECECEE;
pub const MUTED: u32 = 0x9DA0A8;
pub const FAINT: u32 = 0x5A5D66;
pub const PANEL: u32 = 0x18191C;
pub const HOVER: u32 = 0x34363C;
pub const GOLD: u32 = 0xFFCD00;

#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub struct Rc {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub fn rc(x: i32, y: i32, w: i32, h: i32) -> Rc {
    Rc { x, y, w, h }
}

impl Rc {
    pub fn has(&self, p: (i32, i32)) -> bool {
        p.0 >= self.x && p.0 < self.x + self.w && p.1 >= self.y && p.1 < self.y + self.h
    }
    pub fn grow(&self, d: i32) -> Rc {
        rc(self.x - d, self.y - d, self.w + 2 * d, self.h + 2 * d)
    }
    /// The shared part. Without one it is empty but still inside `o`, so it is always safe to index pixels with.
    pub fn and(&self, o: Rc) -> Rc {
        let (x, y) = (self.x.max(o.x).min(o.x + o.w), self.y.max(o.y).min(o.y + o.h));
        rc(x, y, ((self.x + self.w).min(o.x + o.w) - x).max(0), ((self.y + self.h).min(o.y + o.h) - y).max(0))
    }
    pub fn mid(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Font {
    Normal,
    Bold,
    Small,
    /// Windows' own symbol font.
    Glyph,
}

pub struct Canvas {
    pub w: i32,
    pub h: i32,
    pub dc: HDC,
    bmp: HBITMAP,
    bits: *mut u32,
    fonts: [HFONT; 4],
}

impl Canvas {
    pub fn new(w: i32, h: i32, s: f32) -> Canvas {
        let (w, h) = (w.max(1), h.max(1));
        unsafe {
            let dc = CreateCompatibleDC(None);
            let info = BITMAPINFO { bmiHeader: dib_header(w, -h), ..Default::default() };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).expect("out of memory");
            SelectObject(dc, bmp.into());
            SetBkMode(dc, TRANSPARENT);
            let font = |px: f32, weight: i32, name: &str| {
                let n = wide(name);
                let (cs, q) = (DEFAULT_CHARSET, CLEARTYPE_QUALITY);
                CreateFontW(-(px * s).round() as i32, 0, 0, 0, weight, 0, 0, 0, cs, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, q, 0, PCWSTR(n.as_ptr()))
            };
            let fonts = [
                font(14., 400, "Segoe UI"),
                font(14., 600, "Segoe UI Semibold"),
                font(12., 400, "Segoe UI"),
                font(17., 400, "Segoe MDL2 Assets"),
            ];
            Canvas { w, h, dc, bmp, bits: bits as *mut u32, fonts }
        }
    }

    pub fn px(&mut self) -> &mut [u32] {
        unsafe {
            let _ = GdiFlush(); // text drawn through GDI must land before we touch the pixels
            std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize)
        }
    }

    pub fn fill(&mut self, r: Rc, color: u32, a: f32) {
        let (w, r) = (self.w as usize, r.and(rc(0, 0, self.w, self.h)));
        let a = (a * 256.) as u32;
        let px = self.px();
        for y in r.y..r.y + r.h {
            let i = y as usize * w;
            let row = &mut px[i + r.x as usize..i + (r.x + r.w) as usize];
            if a >= 256 { row.fill(color) } else { row.iter_mut().for_each(|p| *p = mix(*p, color, a)) }
        }
    }

    /// Smooth-edged rounded box; `line` > 0 draws only an outline that thick.
    pub fn round(&mut self, r: Rc, rad: f32, color: u32, a: f32, line: f32) {
        let clip = r.grow(1).and(rc(0, 0, self.w, self.h));
        let (cx, cy) = (r.x as f32 + r.w as f32 / 2., r.y as f32 + r.h as f32 / 2.);
        let rad = rad.min(r.w.min(r.h) as f32 / 2.);
        let (hw, hh) = (r.w as f32 / 2. - rad, r.h as f32 / 2. - rad);
        let w = self.w as usize;
        let px = self.px();
        for y in clip.y..clip.y + clip.h {
            let dy = (y as f32 + 0.5 - cy).abs() - hh;
            for x in clip.x..clip.x + clip.w {
                let dx = (x as f32 + 0.5 - cx).abs() - hw;
                let d = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - rad;
                let mut cov = (0.5 - d).clamp(0., 1.);
                if line > 0. {
                    cov = cov.min((d + line + 0.5).clamp(0., 1.));
                }
                if cov > 0. {
                    let p = &mut px[y as usize * w + x as usize];
                    *p = mix(*p, color, (cov * a * 256.) as u32);
                }
            }
        }
    }

    pub fn panel(&mut self, r: Rc, rad: f32) {
        self.round(r, rad, PANEL, 0.94, 0.);
        self.round(r, rad, 0xFFFFFF, 0.10, 1.);
    }

    /// A triangle pointing right, its weight on `at`.
    pub fn play_mark(&mut self, at: (i32, i32), side: i32, color: u32) {
        for y in 0..side {
            let len = (1. - (2 * y + 1 - side).abs() as f32 / side as f32) * side as f32 * 0.87;
            let (x, y) = (at.0 - side * 3 / 10, at.1 - side / 2 + y);
            self.fill(rc(x, y, len as i32, 1), color, 1.);
            self.fill(rc(x + len as i32, y, 1, 1), color, len.fract());
        }
    }

    pub fn image(&mut self, img: &Img, x: i32, y: i32, a: f32) {
        let r = rc(x, y, img.w as i32, img.h as i32).and(rc(0, 0, self.w, self.h));
        let (w, a) = (self.w as usize, (a * 256.) as u32);
        let px = self.px();
        for yy in r.y..r.y + r.h {
            for xx in r.x..r.x + r.w {
                let s = ((yy - y) as usize * img.w as usize + (xx - x) as usize) * 4;
                let p = &img.px[s..s + 4];
                let d = &mut px[yy as usize * w + xx as usize];
                *d = mix(*d, rgb(p), a * p[3] as u32 / 255);
            }
        }
    }

    /// Two-tone icon: red says how much of `ink` covers a pixel, green how much of `accent`.
    pub fn icon(&mut self, img: &Img, x: i32, y: i32, ink: u32, accent: u32) {
        let r = rc(x, y, img.w as i32, img.h as i32).and(rc(0, 0, self.w, self.h));
        let w = self.w as usize;
        let px = self.px();
        for yy in r.y..r.y + r.h {
            for xx in r.x..r.x + r.w {
                let s = ((yy - y) as usize * img.w as usize + (xx - x) as usize) * 4;
                let d = &mut px[yy as usize * w + xx as usize];
                *d = mix(mix(*d, ink, img.px[s] as u32 * 257 + 128 >> 8), accent, img.px[s + 1] as u32 * 257 + 128 >> 8);
            }
        }
    }

    /// The full-width rows of `r`.
    pub fn rows(&mut self, r: Rc) -> &mut [u32] {
        let (w, h) = (self.w as usize, self.h);
        let (a, b) = (r.y.clamp(0, h) as usize, (r.y + r.h).clamp(0, h) as usize);
        &mut self.px()[a * w..b * w]
    }

    /// Darkens everything except `keep`.
    pub fn dim(&mut self, area: Rc, keep: Rc) {
        let (w, k) = (self.w as usize, keep.and(area));
        let area = area.and(rc(0, 0, self.w, self.h));
        self.px().par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            let y = y as i32;
            if y < area.y || y >= area.y + area.h {
                return;
            }
            let hole = if y >= k.y && y < k.y + k.h { k.x..k.x + k.w } else { 0..0 };
            for x in area.x..area.x + area.w {
                if !hole.contains(&x) {
                    let p = &mut row[x as usize];
                    *p = (*p >> 1 & 0x7F7F7F) - (*p >> 3 & 0x1F1F1F); // 3/8 brightness
                }
            }
        });
    }

    pub fn width(&self, s: &str, f: Font) -> i32 {
        let t: Vec<u16> = s.encode_utf16().collect();
        let mut z = SIZE::default();
        unsafe {
            SelectObject(self.dc, self.fonts[f as usize].into());
            let _ = GetTextExtentPoint32W(self.dc, &t, &mut z);
        }
        z.cx
    }

    /// Too long for `w`: loses its middle, so a file name keeps its ending.
    fn shorten(&self, s: &str, w: i32, f: Font) -> String {
        let c: Vec<char> = s.chars().collect();
        let cut = |n: usize| c[..n.div_ceil(2)].iter().chain(&['…']).chain(&c[c.len() - n / 2..]).collect::<String>();
        (0..c.len()).rev().map(cut).find(|t| self.width(t, f) <= w).unwrap_or_default()
    }

    /// Text centred vertically in `r`; `align` 0 = left, 1 = centre, 2 = right.
    pub fn text(&mut self, s: &str, r: Rc, f: Font, color: u32, align: i32) {
        let short = if self.width(s, f) > r.w { Some(self.shorten(s, r.w, f)) } else { None };
        let t: Vec<u16> = short.as_deref().unwrap_or(s).encode_utf16().collect();
        let mut z = SIZE::default();
        unsafe {
            SelectObject(self.dc, self.fonts[f as usize].into());
            let _ = GetTextExtentPoint32W(self.dc, &t, &mut z);
            SetTextColor(self.dc, COLORREF(color.swap_bytes() >> 8));
            let _ = TextOutW(self.dc, r.x + (r.w - z.cx) * align / 2, r.y + (r.h - z.cy) / 2, &t);
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bmp.into());
            for f in self.fonts {
                let _ = DeleteObject(f.into());
            }
        }
    }
}

pub fn rgb(p: &[u8]) -> u32 {
    (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32
}

/// `a` runs 0..=256. Red+blue and green are blended two channels at a time.
#[inline]
pub fn mix(d: u32, s: u32, a: u32) -> u32 {
    let b = 256 - a;
    let rb = ((d & 0xFF00FF) * b + (s & 0xFF00FF) * a) >> 8 & 0xFF00FF;
    let g = ((d & 0x00FF00) * b + (s & 0x00FF00) * a) >> 8 & 0x00FF00;
    rb | g
}

#[test]
fn mix_hits_both_ends() {
    assert_eq!(mix(0x123456, 0xFFFFFF, 0), 0x123456);
    assert_eq!(mix(0x123456, 0xABCDEF, 256), 0xABCDEF);
    assert_eq!(mix(0, 0xFFFFFF, 128), 0x7F7F7F);
    assert_eq!(rc(0, 0, 10, 10).and(rc(20, 20, 5, 5)).w, 0);
    assert_eq!(rc(50, 0, 2, 10).and(rc(0, 0, 10, 10)), rc(10, 0, 0, 10));
    let mut c = Canvas::new(10, 10, 1.);
    c.fill(rc(50, 0, 2, 10), GOLD, 1.); // right of the window, down to its last row
    assert!(c.px().iter().all(|p| *p & 0xFFFFFF == 0));
}
