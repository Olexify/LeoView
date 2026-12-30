//! Everything we ask Windows for: extra codecs, thumbnails, clipboard, dialogs, recycle bin, file types.
use crate::img::{self, Img, Loaded};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::Storage::EnhancedStorage::{PKEY_Music_AlbumTitle, PKEY_Music_Artist, PKEY_Title};
use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantToStringAlloc};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::ColorSystem::GetICMProfileW;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, PWSTR, w};

pub const EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "apng", "gif", "webp", "bmp", "dib", "ico", "tif", "tiff", "tga", "qoi", "pnm", "ppm", "pgm",
    "pbm", "hdr", "dds", "heic", "heif", "avif", "jxr", "wdp", "hdp", "dng", "cr2", "cr3", "nef", "nrw", "arw", "orf", "rw2", "raf",
    "pef", "srw", "jxl", "jp2", "j2k", "jpf", "jpx", "j2c", "psd", "psb", "svg", "svgz", "exr", "icns", "cur", "mpo", "pam", "hif", "heics",
    "avifs", "3fr", "erf", "kdc", "dcr", "mrw", "x3f", "srf", "sr2", "rwl", "iiq", "gpr", "mef", "mos",
];

/// Shown as a still in the folder until played. No "ts": in most folders that is source code.
const VIDEOS: &[&str] = &["mp4", "mkv", "webm", "mov", "avi", "m4v", "wmv", "flv", "mpg", "mpeg", "m2ts", "3gp", "ogv"];

/// Played with its cover on screen.
const MUSIC: &[&str] = &["mp3", "m4a", "m4b", "aac", "adts", "flac", "wav", "wma", "ogg", "oga", "opus", "weba", "mka", "ac3", "ec3", "amr", "mp2", "mpa", "aif", "aiff", "aifc", "caf"];

/// Everything we open, pictures first.
fn known() -> impl Iterator<Item = &'static str> {
    EXTS.iter().chain(VIDEOS).chain(MUSIC).copied()
}

/// A line of `types.txt`: what a file type looks like in Explorer and in the ribbon.
pub struct Kind {
    pub tag: &'static str,
    pub color: u32,
    /// Its file icon in the exe; the tag for thumbnails is the next one.
    icon: usize,
}

pub fn kind(ext: &str) -> Option<Kind> {
    let mut lines = include_str!("../assets/types/types.txt").lines().filter(|l| !l.starts_with('#'));
    let (i, line) = lines.by_ref().enumerate().find(|(_, l)| l.split_whitespace().skip(3).any(|e| e == ext))?;
    let mut w = line.split_whitespace();
    Some(Kind { tag: w.next()?, color: u32::from_str_radix(w.next()?, 16).ok()?, icon: 100 + i * 2 })
}

pub fn is_music(p: &Path) -> bool {
    MUSIC.contains(&ext_of(p).as_str())
}

/// Videos and music: a still or a cover on screen until it is started.
pub fn plays(p: &Path) -> bool {
    VIDEOS.contains(&ext_of(p).as_str()) || is_music(p)
}

pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

pub fn ext_of(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

pub fn is_image(p: &Path) -> bool {
    EXTS.contains(&ext_of(p).as_str())
}

pub fn natural_cmp(a: &Path, b: &Path) -> std::cmp::Ordering {
    let (a, b) = (wide(a.file_name().unwrap_or_default()), wide(b.file_name().unwrap_or_default()));
    unsafe { StrCmpLogicalW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr())) }.cmp(&0)
}

// ---------------------------------------------------------------- background loading

/// Worker threads that keep exactly the wanted files loaded, most wanted first.
/// Whatever is no longer wanted is dropped, so memory is bounded by the length of the list.
pub struct Pool<T> {
    inner: Arc<Inner<T>>,
}

struct Inner<T> {
    state: Mutex<PoolState<T>>,
    wake: Condvar,
    /// Window to notify, 0 until it exists.
    hwnd: AtomicIsize,
}

struct PoolState<T> {
    want: Vec<PathBuf>,
    done: HashMap<PathBuf, Arc<T>>,
    busy: HashSet<PathBuf>,
}

impl<T: Send + Sync + 'static> Pool<T> {
    pub fn new(threads: usize, msg: u32, load: fn(&Path) -> T) -> Pool<T> {
        let state = PoolState { want: vec![], done: HashMap::new(), busy: HashSet::new() };
        let inner = Arc::new(Inner { state: Mutex::new(state), wake: Condvar::new(), hwnd: AtomicIsize::new(0) });
        for _ in 0..threads {
            let i = inner.clone();
            std::thread::spawn(move || {
                let mut s = i.state.lock().unwrap();
                loop {
                    let next = s.want.iter().find(|p| !s.done.contains_key(*p) && !s.busy.contains(*p)).cloned();
                    let Some(p) = next else {
                        s = i.wake.wait(s).unwrap();
                        continue;
                    };
                    s.busy.insert(p.clone());
                    drop(s);
                    let r = Arc::new(load(&p));
                    s = i.state.lock().unwrap();
                    s.busy.remove(&p);
                    if s.want.contains(&p) {
                        s.done.insert(p, r);
                        i.wake.notify_all();
                        post(&i.hwnd, msg);
                    }
                }
            });
        }
        Pool { inner }
    }

    pub fn attach(&self, hwnd: HWND) {
        self.inner.hwnd.store(hwnd.0 as isize, Ordering::Release);
    }

    pub fn want(&self, list: Vec<PathBuf>) {
        let mut s = self.inner.state.lock().unwrap();
        if s.want == list {
            return;
        }
        s.done.retain(|p, _| list.contains(p));
        s.want = list;
        self.inner.wake.notify_all();
    }

    pub fn get(&self, p: &Path) -> Option<Arc<T>> {
        self.inner.state.lock().unwrap().done.get(p).cloned()
    }

    pub fn wait(&self, p: &Path, max: Duration) -> Option<Arc<T>> {
        let end = Instant::now() + max;
        let mut s = self.inner.state.lock().unwrap();
        loop {
            if let Some(v) = s.done.get(p) {
                return Some(v.clone());
            }
            let left = end.checked_duration_since(Instant::now())?;
            s = self.inner.wake.wait_timeout(s, left).unwrap().0;
        }
    }

    /// Drop a stale result; it loads again if still wanted.
    pub fn forget(&self, p: &Path) {
        self.inner.state.lock().unwrap().done.remove(p);
        self.inner.wake.notify_all();
    }
}

pub fn post(hwnd: &AtomicIsize, msg: u32) {
    let h = hwnd.load(Ordering::Acquire);
    if h != 0 {
        let _ = unsafe { PostMessageW(Some(HWND(h as *mut c_void)), msg, WPARAM(0), LPARAM(0)) };
    }
}

pub struct Photo {
    pub result: Result<Loaded, String>,
    /// Taken before reading, so a file changed since then is noticed.
    pub modified: Option<std::time::SystemTime>,
    /// Music: its title, then artist and album. Empty for everything else.
    pub song: Vec<String>,
}

pub fn modified(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).ok()?.modified().ok()
}

pub fn load_photo(p: &Path) -> Photo {
    let modified = modified(p);
    let load = || if plays(p) { Ok(still(p)) } else { img::decode(p) };
    let result = std::panic::catch_unwind(load).unwrap_or_else(|_| Err("The file looks damaged or cut off".into()));
    Photo { result, modified, song: if is_music(p) { song(p) } else { vec![] } }
}

/// The frame Explorer shows for a video, the cover of a song; without one a dark picture or a note.
fn still(p: &Path) -> Loaded {
    let dark = || Img { w: 1280, h: 720, px: [24, 25, 28, 255].repeat(1280 * 720), alpha: false };
    let img = shell_image(p, 1280, SIIGBF_THUMBNAILONLY).unwrap_or_else(|| if is_music(p) { NOTE.clone() } else { dark() });
    Loaded { img: Arc::new(img), exif: None, bytes: std::fs::metadata(p).map_or(0, |m| m.len()), animated: false }
}

static NOTE: LazyLock<Img> = LazyLock::new(|| {
    let l = crate::formats::decode(include_bytes!("../assets/note.svg")).and_then(Result::ok).expect("our own drawing");
    let whole = (0., 0., l.img.w as f64, l.img.h as f64);
    img::scale(&mut Default::default(), &l.img, whole, 800, 800, fast_image_resize::FilterType::Box)
});

/// What the file says about itself, read by Windows.
fn song(p: &Path) -> Vec<String> {
    let name = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let read = || unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let store: PropertiesSystem::IPropertyStore = PropertiesSystem::SHGetPropertyStoreFromParsingName(PCWSTR(wide(p).as_ptr()), None::<&IBindCtx>, PropertiesSystem::GPS_BESTEFFORT).ok()?;
        let get = |key: &PROPERTYKEY| {
            let v = store.GetValue(key).ok()?;
            let s = PropVariantToStringAlloc(&v).ok()?;
            let t = s.to_string().ok();
            CoTaskMemFree(Some(s.0 as *const c_void));
            t.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
        };
        let by: Vec<String> = [get(&PKEY_Music_Artist), get(&PKEY_Music_AlbumTitle)].into_iter().flatten().collect();
        Some((get(&PKEY_Title), by.join("   ·   ")))
    };
    let (title, by) = read().unwrap_or_default();
    [title.unwrap_or(name), by].into_iter().filter(|l| !l.is_empty()).collect()
}

/// The colour profile Windows has for the screen this window is on.
pub fn screen_profile(m: HMONITOR) -> Option<Vec<u8>> {
    if let Some(p) = std::env::var_os("LEOVIEW_ICC") {
        return std::fs::read(p).ok(); // for tests
    }
    unsafe {
        let mut i = MONITORINFOEXW::default();
        i.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(m, &mut i as *mut _ as *mut MONITORINFO).ok().ok()?;
        let dc = CreateDCW(None, PCWSTR(i.szDevice.as_ptr()), None, None);
        let (mut b, mut n) = ([0u16; 600], 600);
        let ok = GetICMProfileW(dc, &mut n, Some(PWSTR(b.as_mut_ptr()))).as_bool();
        let _ = DeleteDC(dc);
        let len = b.iter().position(|c| *c == 0)?;
        ok.then(|| std::fs::read(std::ffi::OsString::from_wide(&b[..len])).ok())?
    }
}

// ---------------------------------------------------------------- codecs and thumbnails

pub fn wic_decode(data: &[u8]) -> Result<Loaded, String> {
    wic(data).map_err(|e| e.message())
}

fn wic(data: &[u8]) -> windows::core::Result<Loaded> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED); // already initialised on this thread is fine
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let s = f.CreateStream()?;
        s.InitializeFromMemory(data)?;
        let frame = f.CreateDecoderFromStream(&s, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?.GetFrame(0)?;
        let code = frame.GetMetadataQueryReader().and_then(|q| {
            let mut v = PROPVARIANT::default();
            q.GetMetadataByName(w!("System.Photo.Orientation"), &mut v)?;
            u16::try_from(&v)
        });
        let conv = f.CreateFormatConverter()?;
        conv.Initialize(&frame, &GUID_WICPixelFormat32bppRGBA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut w, mut h) = (0u32, 0u32);
        conv.GetSize(&mut w, &mut h)?;
        let len = w as u64 * h as u64 * 4;
        if len == 0 || len > 4 << 30 {
            return Err(E_OUTOFMEMORY.into());
        }
        let mut px = vec![0u8; len as usize];
        // WIC takes the buffer size as u32, so copy in bands.
        let band = (1 << 28) / (w as usize * 4);
        for (i, rows) in px.chunks_mut(w as usize * 4 * band.max(1)).enumerate() {
            let y = (i * band.max(1)) as i32;
            let r = WICRect { X: 0, Y: y, Width: w as i32, Height: (rows.len() / (w as usize * 4)) as i32 };
            conv.CopyPixels(&r, w * 4, rows)?;
        }
        let icc = (|| {
            let c = f.CreateColorContext()?;
            let mut n = 0u32;
            frame.GetColorContexts(&mut [Some(c.clone())], &mut n)?;
            let mut buf = vec![0u8; 1 << 20];
            c.GetProfileBytes(&mut buf, &mut n)?;
            buf.truncate(n as usize);
            windows::core::Result::Ok(buf)
        })();
        let img = img::finish(Img::new(w, h, px), icc.ok().filter(|b| !b.is_empty()), code.unwrap_or(1) as u8);
        Ok(Loaded { img: Arc::new(img), exif: None, bytes: data.len() as u64, animated: false })
    }
}

/// Explorer's own cached thumbnail, cut to fill `TW` x `TH`.
pub const TW: u32 = 160;
pub const TH: u32 = 110;

pub fn thumbnail(p: &Path) -> Option<Img> {
    // Many formats have no thumbnail in Explorer, but a picture we can read ourselves.
    let own = || if is_music(p) { Some(NOTE.clone()) } else if plays(p) { None } else { std::panic::catch_unwind(|| img::decode(p).ok()).ok()?.map(|l| Img::clone(&l.img)) };
    let src = shell_image(p, 256, SIIGBF_BIGGERSIZEOK | SIIGBF_THUMBNAILONLY).or_else(own)?;
    let (w, h) = (src.w, src.h);
    let k = (w as f64 / TW as f64).min(h as f64 / TH as f64);
    let (cw, ch) = (TW as f64 * k, TH as f64 * k);
    let crop = ((w as f64 - cw) / 2., (h as f64 - ch) / 2., cw, ch);
    Some(img::scale(&mut Default::default(), &src, crop, TW, TH, fast_image_resize::FilterType::CatmullRom))
}

fn shell_image(p: &Path, side: i32, how: SIIGBF) -> Option<Img> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let name = wide(p);
        let item: IShellItemImageFactory = SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None::<&IBindCtx>).ok()?;
        let bmp = item.GetImage(SIZE { cx: side, cy: side }, how).ok()?;
        let mut b = BITMAP::default();
        GetObjectW(bmp.into(), size_of::<BITMAP>() as i32, Some(&mut b as *mut _ as *mut c_void));
        let (w, h) = (b.bmWidth.max(1), b.bmHeight.abs().max(1));
        let mut info = BITMAPINFO { bmiHeader: dib_header(w, -h), ..Default::default() };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let dc = GetDC(None);
        let rows = GetDIBits(dc, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut c_void), &mut info, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        let _ = DeleteObject(bmp.into());
        if rows == 0 {
            return None;
        }
        px.chunks_exact_mut(4).for_each(|p| (p[0], p[2], p[3]) = (p[2], p[0], 255));
        Some(Img { w: w as u32, h: h as u32, px, alpha: false })
    }
}

/// Negative height = top row first.
pub fn dib_header(w: i32, h: i32) -> BITMAPINFOHEADER {
    BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: h,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    }
}

// ---------------------------------------------------------------- clipboard

struct Clip;
impl Clip {
    fn open(hwnd: HWND) -> Option<Clip> {
        // Another program may hold the clipboard for a moment.
        for _ in 0..10 {
            if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
                return Some(Clip);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
    fn set(&self, format: u32, data: &[u8]) -> bool {
        unsafe {
            let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, data.len()) else { return false };
            let p = GlobalLock(g) as *mut u8;
            if p.is_null() {
                let _ = GlobalFree(Some(g));
                return false;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            let _ = GlobalUnlock(g);
            if SetClipboardData(format, Some(HANDLE(g.0))).is_err() {
                let _ = GlobalFree(Some(g)); // still ours when the call fails
                return false;
            }
            true
        }
    }
    fn get(&self, format: u32) -> Option<Vec<u8>> {
        unsafe {
            let g = HGLOBAL(GetClipboardData(format).ok()?.0);
            let p = GlobalLock(g) as *const u8;
            if p.is_null() {
                return None;
            }
            let v = std::slice::from_raw_parts(p, GlobalSize(g)).to_vec();
            let _ = GlobalUnlock(g);
            Some(v)
        }
    }
}
impl Drop for Clip {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn png_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("PNG")) }
}

/// `file` = the untouched original: offered as a file too, so pasting into a chat or folder gives the real thing.
pub fn copy_image(hwnd: HWND, img: &Img, file: Option<&Path>) -> bool {
    let head = dib_header(img.w as i32, img.h as i32);
    let mut dib = Vec::with_capacity(40 + img.px.len());
    dib.extend_from_slice(unsafe { std::slice::from_raw_parts(&head as *const _ as *const u8, 40) });
    for row in img.px.chunks_exact(img.w as usize * 4).rev() {
        dib.extend(row.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]));
    }
    let png = img.alpha.then(|| img::encode(img, "png", None).ok()).flatten();
    let Some(c) = Clip::open(hwnd) else { return false };
    let _ = unsafe { EmptyClipboard() };
    if let Some(p) = png {
        c.set(png_format(), &p);
    }
    if let Some(f) = file {
        let head = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
        let mut d = unsafe { std::slice::from_raw_parts(&head as *const _ as *const u8, size_of::<DROPFILES>()) }.to_vec();
        d.extend(wide(f).into_iter().chain([0]).flat_map(u16::to_le_bytes));
        c.set(CF_HDROP.0 as u32, &d);
    }
    c.set(CF_DIB.0 as u32, &dib)
}

pub fn copy_text(hwnd: HWND, s: &str) -> bool {
    let Some(c) = Clip::open(hwnd) else { return false };
    let _ = unsafe { EmptyClipboard() };
    c.set(CF_UNICODETEXT.0 as u32, &wide(s).into_iter().flat_map(u16::to_le_bytes).collect::<Vec<_>>())
}

pub enum Pasted {
    File(PathBuf),
    Image(Img),
}

pub fn paste(hwnd: HWND) -> Option<Pasted> {
    let c = Clip::open(hwnd)?;
    if let Ok(h) = unsafe { GetClipboardData(CF_HDROP.0 as u32) } {
        if let Some(p) = dropped(HDROP(h.0)).into_iter().find(|p| is_image(p)) {
            return Some(Pasted::File(p));
        }
    }
    let take = |l: Loaded| Pasted::Image(Arc::try_unwrap(l.img).unwrap_or_else(|a| (*a).clone()));
    if let Some(l) = c.get(png_format()).and_then(|b| img::decode_bytes(&b, None).ok()) {
        return Some(take(l));
    }
    let dib = c.get(CF_DIB.0 as u32)?;
    img::decode_bytes(&dib_to_bmp(&dib)?, None).ok().map(take)
}

/// A clipboard DIB is a .bmp without its 14-byte file header.
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    let u = |i: usize| Some(u32::from_le_bytes(dib.get(i..i + 4)?.try_into().ok()?));
    let (size, bits, comp, used) = (u(0)?, u(12)? >> 16, u(16)?, u(32)?);
    let masks = if size == 40 && comp == 3 { 12 } else { 0 };
    let colors = if used == 0 && bits <= 8 { 1u32 << bits } else { used.min(256) };
    let mut b = b"BM".to_vec();
    b.extend((14 + dib.len() as u32).to_le_bytes());
    b.extend([0; 4]);
    b.extend((14 + size + masks + colors * 4).to_le_bytes());
    b.extend_from_slice(dib);
    Some(b)
}

pub fn dropped(h: HDROP) -> Vec<PathBuf> {
    unsafe {
        (0..DragQueryFileW(h, u32::MAX, None))
            .map(|i| {
                let mut b = vec![0u16; DragQueryFileW(h, i, None) as usize + 1];
                let n = DragQueryFileW(h, i, Some(&mut b)) as usize;
                PathBuf::from(std::ffi::OsString::from_wide(&b[..n]))
            })
            .collect()
    }
}

// ---------------------------------------------------------------- dialogs, bin, explorer

pub fn open_dialog(hwnd: HWND) -> Option<PathBuf> {
    let pat: Vec<String> = known().map(|e| format!("*.{e}")).collect();
    let filter = wide(format!("Pictures, videos and music\0{}\0All files\0*.*\0", pat.join(";")));
    dialog(hwnd, &filter, None, false)
}

pub fn save_dialog(hwnd: HWND, suggest: &Path) -> Option<PathBuf> {
    let filter = wide("JPEG\0*.jpg;*.jpeg\0PNG\0*.png\0WebP (lossless)\0*.webp\0BMP\0*.bmp\0TIFF\0*.tif;*.tiff\0");
    dialog(hwnd, &filter, Some(suggest), true)
}

pub fn settings_dialog(hwnd: HWND, save: bool) -> Option<PathBuf> {
    let suggest = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join("Documents").join("LeoView settings.txt");
    dialog(hwnd, &wide("LeoView settings\0*.txt\0"), save.then_some(&*suggest), save)
}

fn dialog(hwnd: HWND, filter: &[u16], suggest: Option<&Path>, save: bool) -> Option<PathBuf> {
    const KINDS: [&str; 5] = ["jpg", "png", "webp", "bmp", "tif"];
    let mut buf = vec![0u16; 32768];
    let mut dir = vec![0u16];
    let mut index = 1;
    if let Some(s) = suggest {
        let name = wide(s.file_name()?);
        buf[..name.len()].copy_from_slice(&name);
        dir = wide(s.parent()?);
        index = KINDS.iter().position(|k| *k == ext_of(s)).map_or(1, |i| i as u32 + 1);
    }
    let mut o = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: index,
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrInitialDir: PCWSTR(dir.as_ptr()),
        Flags: OFN_NOCHANGEDIR | OFN_EXPLORER | if save { OFN_OVERWRITEPROMPT } else { OFN_FILEMUSTEXIST },
        lpstrDefExt: if save { w!("jpg") } else { PCWSTR::null() }, // Windows swaps in the chosen filter's type
        ..Default::default()
    };
    let ok = unsafe { if save { GetSaveFileNameW(&mut o) } else { GetOpenFileNameW(&mut o) } }.as_bool();
    let n = buf.iter().position(|&c| c == 0)?;
    ok.then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])))
}

/// To the Recycle Bin (where a drive has none, Windows itself asks before deleting for good), or `forever`.
/// `ask` first, in our own words: only a clear OK deletes.
pub fn delete(hwnd: HWND, p: &Path, forever: bool, ask: bool) -> bool {
    if forever && ask {
        let text = wide(format!("Delete {} for good?\n\nIt will not go to the Recycle Bin.", p.file_name().unwrap_or_default().display()));
        if unsafe { MessageBoxW(Some(hwnd), PCWSTR(text.as_ptr()), w!("LeoView"), MB_OKCANCEL | MB_ICONWARNING) } != IDOK {
            return false;
        }
    }
    let bin = if forever { FILEOPERATION_FLAGS(0) } else { FOF_ALLOWUNDO | FOF_WANTNUKEWARNING };
    let from: Vec<u16> = wide(p).into_iter().chain([0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (bin | FOF_NOCONFIRMATION | FOF_SILENT).0 as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() && !p.exists() }
}

/// Takes the newest copy of `p` out of the Recycle Bin again. False: not there, or its place is taken.
/// The bin keeps a pair per file: $R... is the file itself, $I... says where it came from.
/// Only this user's own part of the bin counts: other accounts could leave a false note in theirs.
pub fn restore(p: &Path) -> bool {
    let list = |d: PathBuf| std::fs::read_dir(d).into_iter().flatten().flatten();
    let Some(root) = p.ancestors().last().filter(|_| !p.exists()) else { return false };
    let Some(user) = user_id() else { return false };
    let mut notes: Vec<_> = list(root.join("$Recycle.Bin").join(user))
        .filter(|e| e.file_name().to_string_lossy().starts_with("$I") && e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.path()))
        .collect();
    notes.sort_by(|a, b| b.cmp(a));
    let Some(note) = notes.into_iter().map(|n| n.1).find(|n| std::fs::read(n).is_ok_and(|d| came_from(&d).is_some_and(|f| f == p))) else { return false };
    let file = note.with_file_name(note.file_name().unwrap().to_string_lossy().replacen("$I", "$R", 1));
    if !file.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let (from, to) = (wide(&file), wide(p));
    // Not std's rename: that one replaces a file that turned up in the meantime.
    let back = unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVE_FILE_FLAGS(0)) }.is_ok();
    if back {
        let _ = std::fs::remove_file(note);
    }
    back
}

/// This account's SID as text, the name of its folder in every Recycle Bin.
fn user_id() -> Option<String> {
    unsafe {
        let (mut token, mut buf, mut n) = (HANDLE::default(), [0u64; 32], 0); // u64: TOKEN_USER wants the alignment
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let got = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), size_of_val(&buf) as u32, &mut n);
        let _ = CloseHandle(token);
        got.ok()?;
        let mut text = PWSTR::null();
        ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text).ok()?;
        let id = text.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        id
    }
}

/// The path in a $I note: version, size and time (8 bytes each), then the path in UTF-16; since version 2 its length comes first.
fn came_from(d: &[u8]) -> Option<PathBuf> {
    let text = d.get(if *d.first()? >= 2 { 28 } else { 24 }..)?;
    let w: Vec<u16> = text.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).take_while(|c| *c != 0).collect();
    Some(std::ffi::OsString::from_wide(&w).into())
}

/// Date and time the way this Windows writes them.
pub fn date(t: std::time::SystemTime) -> Option<String> {
    let n = t.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let f = FILETIME { dwLowDateTime: n as u32, dwHighDateTime: (n >> 32) as u32 };
    let mut b = [0u16; 80];
    let len = unsafe { SHFormatDateTimeW(&f, None, &mut b) } as usize;
    // Windows mixes in invisible left-to-right marks.
    let s: String = String::from_utf16_lossy(&b[..len.min(80)]).chars().filter(|c| !matches!(c, '\0' | '\u{200e}' | '\u{200f}')).collect();
    (!s.is_empty()).then_some(s)
}

pub fn show_in_explorer(p: &Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
}

/// For videos Windows itself cannot decode: another program that can, by the name Windows shows for it.
/// Never just "the default program": that may be us, and then each window would open the next one.
pub fn open_elsewhere(p: &Path) -> Option<String> {
    let me = std::env::current_exe().ok()?;
    let own = |exe: &Path| [me.file_name(), Some("leoview.exe".as_ref())].iter().flatten().any(|n| exe.file_name().is_some_and(|e| e.eq_ignore_ascii_case(n)));
    // These use the same Windows decoders as we do.
    let same = |exe: &Path| exe.file_name().is_some_and(|e| e.eq_ignore_ascii_case("wmplayer.exe"));
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let ext = wide(format!(".{}", ext_of(p)));
        let all = SHAssocEnumHandlers(PCWSTR(ext.as_ptr()), ASSOC_FILTER_RECOMMENDED).ok()?;
        let take = |s: PWSTR| {
            let t = s.to_string().ok();
            CoTaskMemFree(Some(s.0 as *const c_void));
            t
        };
        // The default comes first. Store apps have no path here, and decode no more than we do.
        loop {
            let mut one = [None];
            all.Next(&mut one, None).ok()?;
            let h = one[0].take()?;
            let Some(exe) = h.GetName().ok().and_then(take).map(PathBuf::from) else { continue };
            if exe.is_absolute() && !own(&exe) && !same(&exe) && std::process::Command::new(&exe).arg(p).spawn().is_ok() {
                return Some(h.GetUIName().ok().and_then(take).unwrap_or_else(|| "another player".into()));
            }
        }
    }
}

// ---------------------------------------------------------------- the folder's order in Explorer

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Column {
    Name,
    Modified,
    Created,
    Size,
    Type,
}

/// How the open Explorer window on this folder is sorted; true = descending.
pub fn explorer_order(dir: &Path) -> Option<(Column, bool)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = dir.to_path_buf();
    std::thread::spawn(move || tx.send(ask_explorer(&dir)));
    rx.recv_timeout(Duration::from_millis(700)).ok()? // a stuck Explorer must not hold up the folder
}

fn ask_explorer(dir: &Path) -> Option<(Column, bool)> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let all: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
        (0..all.Count().ok()?).find_map(|i| {
            let tab: IServiceProvider = all.Item(&i.into()).ok()?.cast().ok()?;
            let view: IFolderView2 = tab.QueryService::<IShellBrowser>(&SID_STopLevelBrowser).ok()?.QueryActiveShellView().ok()?.cast().ok()?;
            let id = view.GetFolder::<IPersistFolder2>().ok()?.GetCurFolder().ok()?;
            let mut buf = [0u16; 1024];
            let real = SHGetPathFromIDListEx(id, &mut buf, GPFIDL_DEFAULT).as_bool();
            CoTaskMemFree(Some(id as *const c_void));
            let shown = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0)?]);
            if !real || shown.to_lowercase() != dir.to_string_lossy().to_lowercase() {
                return None;
            }
            let mut first = [SORTCOLUMN::default()];
            view.GetSortColumns(&mut first).ok()?;
            let by = match (first[0].propkey.fmtid.data1, first[0].propkey.pid) {
                (0xB725F130, 14) | (0xF7DB74B4, 100) => Column::Modified, // "Date modified", "Date"
                (0xB725F130, 15) => Column::Created,
                (0xB725F130, 12) => Column::Size,
                (0xB725F130, 4) => Column::Type,
                _ => Column::Name,
            };
            Some((by, first[0].direction == SORT_DESCENDING))
        })
    }
}

// ---------------------------------------------------------------- file types

const APP: &str = r"Software\LeoView";
/// One type for every format, as 0.1.0 and 0.1.1 had it. It stays, since people have picked it as their default.
const PROG: &str = r"Software\Classes\LeoView.Image";

fn thumbnails(ext: &str) -> String {
    format!(r"Software\Classes\SystemFileAssociations\.{ext}")
}

/// The tag lies over the thumbnail whichever program opens the file. Only touch it when it is ours or nobody's.
fn tag_is_foreign(ext: &str) -> bool {
    let (k, mut b, mut n) = (wide(thumbnails(ext)), [0u16; 600], 1200u32);
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), w!("TypeOverlay"), RRF_RT_REG_SZ, None, Some(b.as_mut_ptr() as *mut c_void), Some(&mut n)) };
    r.is_ok() && !String::from_utf16_lossy(&b).to_lowercase().contains("leoview")
}

/// Adds LeoView to "Open with" and to Windows' Default apps page, for this user only.
/// Windows does not let a program make itself the default: the user picks it there.
pub fn register() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = exe.display().to_string();
    let set = |key: &str, name: &str, val: &str| unsafe {
        let (k, n, v) = (wide(key), wide(name), wide(val));
        let data = Some(v.as_ptr() as *const c_void);
        RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), PCWSTR(n.as_ptr()), REG_SZ.0, data, v.len() as u32 * 2).is_ok()
    };
    let cap = format!(r"{APP}\Capabilities");
    let open = format!("\"{exe}\" \"%1\"");
    let mut ok = set(PROG, "", "Image")
        && set(&format!(r"{PROG}\DefaultIcon"), "", &format!("\"{exe}\",0"))
        && set(&format!(r"{PROG}\shell\open\command"), "", &open)
        && set(&cap, "ApplicationName", "LeoView")
        && set(&cap, "ApplicationDescription", "Fast image and video viewer with instant crop and filters")
        && set(r"Software\RegisteredApplications", "LeoView", &cap);
    for e in known() {
        let Some(k) = kind(e) else { continue };
        let (id, what) = (format!("LeoView.{e}"), if VIDEOS.contains(&e) { "video" } else if MUSIC.contains(&e) { "music" } else { "picture" });
        let prog = format!(r"Software\Classes\{id}");
        ok &= set(&prog, "", &format!("{} {what}", k.tag))
            && set(&format!(r"{prog}\DefaultIcon"), "", &format!("\"{exe}\",-{}", k.icon))
            && set(&format!(r"{prog}\shell\open\command"), "", &open)
            && set(&format!(r"{cap}\FileAssociations"), &format!(".{e}"), &id)
            && set(&format!(r"Software\Classes\.{e}\OpenWithProgids"), &id, "")
            && (tag_is_foreign(e) || set(&thumbnails(e), "TypeOverlay", &format!("{exe},-{}", k.icon + 1)));
        forget(&format!(r"Software\Classes\.{e}\OpenWithProgids"), "LeoView.Image");
    }
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    ok
}

fn forget(key: &str, name: &str) {
    let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(wide(key).as_ptr()), PCWSTR(wide(name).as_ptr())) };
}

/// Removes exactly what `register` wrote.
pub fn unregister() {
    unsafe {
        for k in [APP, PROG] {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide(k).as_ptr()));
        }
        forget(r"Software\RegisteredApplications", "LeoView");
        for e in known() {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide(format!(r"Software\Classes\LeoView.{e}")).as_ptr()));
            for id in ["LeoView.Image", &format!("LeoView.{e}")] {
                forget(&format!(r"Software\Classes\.{e}\OpenWithProgids"), id);
            }
            if !tag_is_foreign(e) {
                forget(&thumbnails(e), "TypeOverlay");
                let _ = SHDeleteEmptyKeyW(HKEY_CURRENT_USER, PCWSTR(wide(thumbnails(e)).as_ptr()));
            }
        }
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycle_bin_notes_and_dates_read_well() {
        let text = |s: &str| s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let p = r"C:\Bilder\Füchse 写真.jpg";
        let new = [2u64.to_le_bytes().as_slice(), &[0; 16], &(p.encode_utf16().count() as u32 + 1).to_le_bytes(), &text(p)].concat();
        let old = [1u64.to_le_bytes().as_slice(), &[0; 16], &text(p), &[0; 200]].concat();
        assert_eq!((came_from(&new), came_from(&old)), (Some(p.into()), Some(p.into())));
        assert_eq!((came_from(&[]), came_from(&[2, 0, 0])), (None, None));
        assert!(user_id().unwrap().starts_with("S-1-"));
        let d = date(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)).unwrap();
        assert!(d.contains("23") && !d.contains('\u{200e}'), "{d}");
    }

    #[test]
    fn every_format_has_its_own_look() {
        for e in known() {
            assert!(kind(e).is_some_and(|k| k.tag.len() <= 4 && k.color > 0), "{e}");
        }
        assert_eq!((kind("jpg").unwrap().icon, kind("png").unwrap().icon), (100, 102));
        assert!(kind("txt").is_none() && kind("picture").is_none());
    }

    /// On an empty stand-in for HKEY_CURRENT_USER, so the real one stays as it is.
    #[test]
    fn unregister_leaves_nothing_behind() {
        let mine = wide(r"Software\LeoViewTest");
        let mut root = HKEY::default();
        let keys = |root, sub: &str| unsafe {
            let (mut k, mut n, mut v) = (HKEY::default(), 0, 0);
            if RegOpenKeyExW(root, PCWSTR(wide(sub).as_ptr()), None, KEY_READ, &mut k).is_err() {
                return (0, 0);
            }
            let _ = RegQueryInfoKeyW(k, None, None, None, Some(&mut n), None, None, Some(&mut v), None, None, None, None);
            let _ = RegCloseKey(k);
            (n, v)
        };
        unsafe {
            assert!(RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(mine.as_ptr()), &mut root).is_ok());
            assert!(RegOverridePredefKey(HKEY_CURRENT_USER, Some(root)).is_ok());
            let on = register();
            let tagged = keys(root, r"Software\Classes\SystemFileAssociations\.mkv");
            unregister();
            let left = [r"Software\Classes\SystemFileAssociations", r"Software\RegisteredApplications", r"Software\Classes\.jpg\OpenWithProgids", APP, PROG, r"Software\Classes\LeoView.mkv"].map(|k| keys(root, k));
            let _ = RegOverridePredefKey(HKEY_CURRENT_USER, None);
            let _ = RegCloseKey(root);
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(mine.as_ptr()));
            assert!(on && tagged == (0, 1), "{tagged:?}");
            assert_eq!(left, [(0, 0); 6]);
        }
    }

    #[test]
    fn clipboard_bitmap_becomes_a_readable_bmp() {
        let head = dib_header(2, 1);
        let mut dib = unsafe { std::slice::from_raw_parts(&head as *const _ as *const u8, 40) }.to_vec();
        dib.extend([10, 20, 30, 0, 40, 50, 60, 0]); // BGR0, as most programs write it
        let l = img::decode_bytes(&dib_to_bmp(&dib).unwrap(), None).unwrap();
        assert_eq!((l.img.w, l.img.h), (2, 1));
        assert_eq!(&l.img.px[..], &[30, 20, 10, 255, 60, 50, 40, 255]);
        assert!(dib_to_bmp(&[1, 2, 3]).is_none());
    }

    #[test]
    fn pool_loads_wanted_and_forgets_the_rest() {
        let pool = Pool::new(2, 0, |p: &Path| p.display().to_string().len());
        let (a, b) = (PathBuf::from("a"), PathBuf::from("bb"));
        pool.want(vec![a.clone(), b.clone()]);
        assert_eq!(pool.wait(&b, Duration::from_secs(5)).as_deref(), Some(&2));
        assert_eq!(pool.wait(&a, Duration::from_secs(5)).as_deref(), Some(&1));
        pool.want(vec![b.clone()]);
        assert!(pool.get(&a).is_none() && pool.get(&b).is_some());
        assert!(pool.wait(&a, Duration::from_millis(20)).is_none());
    }

    #[test]
    fn windows_codec_agrees_with_ours() {
        let px: Vec<u8> = (0..32 * 8).flat_map(|i| [i as u8, 90, 200, 255]).collect();
        let png = img::encode(&Img::new(32, 8, px.clone()), "png", None).unwrap();
        let l = wic_decode(&png).unwrap();
        assert_eq!((l.img.w, l.img.h), (32, 8));
        assert!(l.img.px.iter().zip(&px).all(|(a, b)| a.abs_diff(*b) <= 1));
    }
}
