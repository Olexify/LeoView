//! Videos and music: Windows decodes (on the graphics card when it can) and plays the sound; each frame lands on our canvas,
//! so everything we draw over a picture works over a video too.
use crate::draw::{Rc, rc};
use crate::img::Img;
use crate::shell::{post, wide};
use std::path::PathBuf;
use std::sync::atomic::AtomicIsize;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_NOTIMPL, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Power::*;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::{BSTR, Interface, PCWSTR, Result, implement};

/// Opened players and what they report. The number says which `open` it belongs to.
pub static OPENED: Mutex<Vec<(u64, Player)>> = Mutex::new(Vec::new());
pub static SAID: Mutex<Vec<(u64, Said)>> = Mutex::new(Vec::new());

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Said {
    /// Something new is known: size, length, first frame.
    News,
    Seeked,
    Ended,
    Failed,
}

#[implement(IMFMediaEngineNotify)]
struct Ear {
    id: u64,
    window: &'static AtomicIsize,
    msg: u32,
}

impl IMFMediaEngineNotify_Impl for Ear_Impl {
    fn EventNotify(&self, event: u32, why: usize, code: u32) -> Result<()> {
        let said = match MF_MEDIA_ENGINE_EVENT(event as i32) {
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA | MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY | MF_MEDIA_ENGINE_EVENT_FORMATCHANGE => Said::News,
            MF_MEDIA_ENGINE_EVENT_SEEKED | MF_MEDIA_ENGINE_EVENT_FRAMESTEPCOMPLETED => Said::Seeked,
            MF_MEDIA_ENGINE_EVENT_ENDED => Said::Ended,
            MF_MEDIA_ENGINE_EVENT_ERROR | MF_MEDIA_ENGINE_EVENT_RESOURCELOST | MF_MEDIA_ENGINE_EVENT_STREAMRENDERINGERROR => Said::Failed,
            _ => return Ok(()),
        };
        if matches!(said, Said::Failed) {
            crate::trace(&format!("player said {event}: {why} {code:#x}"));
        }
        SAID.lock().unwrap().push((self.id, said));
        post(self.window, self.msg);
        Ok(())
    }
}

pub struct Player {
    engine: IMFMediaEngineEx,
    /// Music needs no graphics card.
    card: Option<(ID3D11Device, ID3D11DeviceContext)>,
    /// Size on screen, the frame on the graphics card, and the copy we can read.
    pic: Option<(i32, i32, ID3D11Texture2D, ID3D11Texture2D)>,
    /// A newer frame waits to be fetched.
    stale: bool,
    ready: bool,
    /// Where to go once the running seek is done.
    next: Option<f64>,
    asked: Instant,
}

// SAFETY: the engine is free-threaded and the device is set to multithread-protected; one thread owns the struct at a time.
unsafe impl Send for Player {}

/// The graphics card's side of the last video, kept for the next one.
static CARD: Mutex<Option<ID3D11Device>> = Mutex::new(None);

/// No video follows: give its 100 MB back, away from the window's thread.
pub fn rest() {
    std::thread::spawn(|| CARD.lock().unwrap_or_else(|e| e.into_inner()).take());
}

/// Opens and starts `p` on a thread of its own: slow drives and graphics drivers never hold the window up.
pub fn open(p: PathBuf, music: bool, id: u64, sound: f64, window: &'static AtomicIsize, msg: u32) {
    std::thread::spawn(move || {
        match unsafe { Player::start(&p, music, Ear { id, window, msg }, sound) } {
            Ok(v) => OPENED.lock().unwrap().push((id, v)),
            Err(_) => SAID.lock().unwrap().push((id, Said::Failed)),
        }
        post(window, msg);
    });
}

/// AIFF and CAF: Windows cannot read them, we can. Whole file in memory, so none above 1 GB.
fn apple(p: &std::path::Path) -> Option<Vec<u8>> {
    let ours = matches!(p.extension()?.to_ascii_lowercase().to_str()?, "aif" | "aiff" | "aifc" | "caf");
    let small = || std::fs::metadata(p).is_ok_and(|m| m.len() < 1 << 30);
    if ours && small() { crate::formats::to_wav(&std::fs::read(p).ok()?) } else { None }
}

impl Player {
    unsafe fn start(p: &std::path::Path, music: bool, ear: Ear, sound: f64) -> Result<Player> {
        static ONCE: Once = Once::new();
        unsafe {
            ONCE.call_once(|| {
                let _ = CoIncrementMTAUsage(); // the engine outlives this thread
                let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
            });
            let mut set = None;
            MFCreateAttributes(&mut set, 3)?;
            let set = set.unwrap();
            let (mut device, mut gpu) = (None, None);
            if !music {
                // Making one takes 40 ms, so the next video gets the same one, unless the driver dropped it.
                let mut card = CARD.lock().unwrap_or_else(|e| e.into_inner());
                device = card.take().filter(|d| d.GetDeviceRemovedReason().is_ok());
                if let Some(d) = &device {
                    gpu = Some(d.GetImmediateContext()?);
                } else {
                    let mut make = |kind, flags| D3D11CreateDevice(None, kind, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut gpu));
                    make(D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
                        .or_else(|_| make(D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT))?;
                    let _ = device.as_ref().unwrap().cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
                }
                card.clone_from(&device);
                drop(card);
                let device = device.as_ref().unwrap();
                let (mut token, mut share) = (0, None);
                MFCreateDXGIDeviceManager(&mut token, &mut share)?;
                let share = share.unwrap();
                share.ResetDevice(device, token)?;
                set.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &share)?;
            }
            let ear: IMFMediaEngineNotify = ear.into();
            set.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &ear)?;
            set.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
            let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let engine: IMFMediaEngineEx = factory.CreateInstance(if music { MF_MEDIA_ENGINE_AUDIOONLY.0 as u32 } else { 0 }, &set)?.cast()?;
            let v = Player { engine, card: device.zip(gpu), pic: None, stale: false, ready: false, next: None, asked: Instant::now() };
            // A stream, not an address: names with # or % stay names.
            let name = wide(p);
            let file = match apple(p).and_then(|wav| SHCreateMemStream(Some(&wav))) {
                Some(wav) => MFCreateMFByteStreamOnStream(&wav)?,
                None => MFCreateFile(MF_ACCESSMODE_READ, MF_OPENMODE_FAIL_IF_NOT_EXIST, MF_FILEFLAGS_ALLOW_WRITE_SHARING, PCWSTR(name.as_ptr()))?,
            };
            v.engine.SetSourceFromByteStream(&file, &BSTR::from_wide(&name[..name.len() - 1]))?;
            v.sound(sound);
            v.engine.Play()?;
            Ok(v)
        }
    }

    /// Has a new frame come up? Asked once per screen refresh.
    pub fn tick(&mut self) -> bool {
        if self.card.is_none() {
            let now = self.known();
            return now != std::mem::replace(&mut self.ready, now); // only its start is news
        }
        let mut at = 0;
        // S_FALSE means "nothing new" and the wrapper hides it, so this asks directly.
        let new = unsafe { (Interface::vtable(&self.engine).base__.OnVideoStreamTick)(self.engine.as_raw(), &mut at) }.0 == 0;
        self.stale |= new;
        self.ready |= new;
        new
    }
    /// Frames may still come: playing, starting, or a seek is on its way.
    pub fn rolling(&self) -> bool {
        !self.ready || self.card.is_some() && (!self.paused() || self.asked.elapsed() < Duration::from_millis(700))
    }
    pub fn music(&self) -> bool {
        self.card.is_none()
    }
    /// Length and tracks are known.
    fn known(&self) -> bool {
        unsafe { self.engine.GetReadyState() >= 1 }
    }
    /// The first frame is there. Music: it plays.
    pub fn ready(&self) -> bool {
        self.ready
    }
    /// The file opened, but Windows has no decoder for its picture (music: its sound).
    pub fn blind(&self) -> bool {
        self.known() && !unsafe { if self.music() { self.engine.HasAudio() } else { self.engine.HasVideo() } }.as_bool()
    }
    pub fn paused(&self) -> bool {
        unsafe { self.engine.IsPaused() }.as_bool()
    }
    pub fn toggle(&mut self) {
        let _ = unsafe { if self.paused() { self.engine.Play() } else { self.engine.Pause() } };
        self.asked = Instant::now();
    }
    pub fn length(&self) -> f64 {
        let d = unsafe { self.engine.GetDuration() };
        if d.is_finite() { d.max(0.) } else { 0. }
    }
    pub fn at(&self) -> f64 {
        self.next.unwrap_or_else(|| unsafe { self.engine.GetCurrentTime() })
    }
    /// One seek at a time; while it runs only the last wish counts, so dragging never piles up work.
    pub fn seek(&mut self, t: f64) {
        let t = t.clamp(0., (self.length() - 0.05).max(0.));
        self.asked = Instant::now();
        if unsafe { self.engine.IsSeeking() }.as_bool() {
            self.next = Some(t);
        } else {
            let _ = unsafe { self.engine.SetCurrentTime(t) };
        }
    }
    pub fn seeked(&mut self) {
        crate::trace("sought");
        self.asked = Instant::now();
        if let Some(t) = self.next.take() {
            self.seek(t);
        }
    }
    /// One frame on or back, paused.
    pub fn step(&mut self, on: bool) {
        unsafe {
            let _ = self.engine.Pause();
            self.asked = Instant::now();
            if !on || self.engine.FrameStep(true).is_err() {
                self.seek(self.at() + if on { 0.04 } else { -0.04 });
            }
        }
    }
    pub fn sound(&self, v: f64) {
        let _ = unsafe { self.engine.SetVolume(v * v) }; // squared: sounds even to the ear
    }
    pub fn speed(&self, v: f64) {
        let _ = unsafe { self.engine.SetDefaultPlaybackRate(v).and_then(|_| self.engine.SetPlaybackRate(v)) };
    }
    pub fn repeat(&self, on: bool) {
        let _ = unsafe { self.engine.SetLoop(on) };
    }

    /// Pixels in the file, and the shape it is meant to be seen in.
    pub fn size(&self) -> ((u32, u32), f64) {
        let (mut w, mut h, mut x, mut y) = (0, 0, 0, 0);
        unsafe {
            let _ = self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h));
            let _ = self.engine.GetVideoAspectRatio(Some(&mut x), Some(&mut y));
        }
        let (w, h) = (w.max(1), h.max(1));
        ((w, h), if x > 0 && y > 0 { x as f64 / y as f64 } else { w as f64 / h as f64 })
    }

    fn textures(&self, w: i32, h: i32) -> Result<(ID3D11Texture2D, ID3D11Texture2D)> {
        let make = |usage, bind: u32, cpu: u32| {
            let d = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: usage,
                BindFlags: bind,
                CPUAccessFlags: cpu,
                MiscFlags: 0,
            };
            let mut t = None;
            let (device, _) = self.card.as_ref().ok_or(E_NOTIMPL)?;
            unsafe { device.CreateTexture2D(&d, None, Some(&mut t)) }.map(|_| t.unwrap())
        };
        Ok((make(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0)?, make(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)?))
    }

    fn gpu(&self) -> Result<&ID3D11DeviceContext> {
        Ok(&self.card.as_ref().ok_or(E_NOTIMPL)?.1)
    }

    fn fetch(&self, w: i32, h: i32, tex: &ID3D11Texture2D, copy: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            self.engine.TransferVideoFrame(tex, None, &RECT { left: 0, top: 0, right: w, bottom: h }, None)?;
            self.gpu()?.CopyResource(copy, tex);
        }
        Ok(())
    }

    fn read(&self, w: i32, h: i32, copy: &ID3D11Texture2D, mut line: impl FnMut(usize, &[u32])) -> Result<()> {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            let gpu = self.gpu()?;
            gpu.Map(copy, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            for y in 0..h as usize {
                line(y, std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize) as *const u32, w as usize));
            }
            gpu.Unmap(copy, 0);
        }
        Ok(())
    }

    /// The current frame into `r` of a canvas `cw` wide. `r` must lie inside it.
    pub fn draw(&mut self, r: Rc, cw: i32, px: &mut [u32]) -> Result<()> {
        if self.pic.as_ref().is_none_or(|p| (p.0, p.1) != (r.w, r.h)) {
            let (a, b) = self.textures(r.w, r.h)?;
            self.pic = Some((r.w, r.h, a, b));
            self.stale = true;
        }
        let (w, h, tex, copy) = self.pic.as_ref().unwrap();
        if self.stale {
            self.fetch(*w, *h, tex, copy)?;
        }
        self.read(*w, *h, copy, |y, line| {
            let i = (r.y as usize + y) * cw as usize + r.x as usize;
            px[i..i + line.len()].copy_from_slice(line);
        })?;
        self.stale = false;
        Ok(())
    }

    /// The current frame in full size.
    pub fn grab(&self) -> Result<Img> {
        let ((w, h), shape) = self.size();
        let w = ((h as f64 * shape).round() as i32).clamp(1, 16384).max(w.min(1) as i32);
        let (tex, copy) = self.textures(w, h as i32)?;
        self.fetch(w, h as i32, &tex, &copy)?;
        let mut px = Vec::with_capacity(w as usize * h as usize * 4);
        self.read(w, h as i32, &copy, |_, line| px.extend(line.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255])))?;
        Ok(Img::new(w as u32, h, px))
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = unsafe { self.engine.Shutdown() };
    }
}

/// While a video runs the screen stays on; music only keeps the computer awake.
pub fn keep_awake(on: bool, screen: bool) {
    let what = if !on { ES_CONTINUOUS } else if screen { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS | ES_SYSTEM_REQUIRED };
    unsafe { SetThreadExecutionState(what) };
}

/// The biggest box of this shape inside `a`, centred.
pub fn fit(shape: f64, a: Rc) -> Rc {
    let w = (a.w as f64).min(a.h as f64 * shape);
    let (w, h) = ((w.round() as i32).clamp(1, a.w.max(1)), ((w / shape).round() as i32).clamp(1, a.h.max(1)));
    rc(a.x + (a.w - w) / 2, a.y + (a.h - h) / 2, w, h)
}

/// 0:07, 12:34, 1:02:03
pub fn clock(t: f64) -> String {
    let t = t.max(0.) as u64;
    let (h, m, s) = (t / 3600, t / 60 % 60, t % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_and_fit() {
        assert_eq!([0., 7.9, 754., 3723.].map(clock), ["0:00", "0:07", "12:34", "1:02:03"]);
        assert_eq!(fit(16. / 9., rc(0, 0, 1600, 1000)), rc(0, 50, 1600, 900));
        assert_eq!(fit(9. / 16., rc(10, 0, 1000, 1600)), rc(60, 0, 900, 1600));
        let r = fit(1e6, rc(0, 0, 5, 5));
        assert!(r.w == 5 && r.h == 1);
    }
}
