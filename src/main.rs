//! LeoView: one window, no modes. Drag to select, pick from the popup, Ctrl+S saves a tagged copy.
#![windows_subsystem = "windows"]

mod draw;
mod formats;
mod img;
mod player;
mod shell;

use draw::*;
use fast_image_resize as fir;
use img::{Adjust, Img, Op, PRESETS, R, SLIDERS, Stats};
use rayon::prelude::*;
use player::{Player, Said, clock};
use shell::{Photo, Pool, ext_of, modified, wide};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

// ---------------------------------------------------------------- messages from other threads

const WM_PHOTO: u32 = WM_APP + 1;
const WM_THUMB: u32 = WM_APP + 2;
const WM_SCAN: u32 = WM_APP + 3;
const WM_SAVED: u32 = WM_APP + 4;
const WM_FRAMES: u32 = WM_APP + 5;
const WM_VIDEO: u32 = WM_APP + 6;

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static SCANNED: Mutex<Option<(PathBuf, Vec<Entry>)>> = Mutex::new(None);
static SAVED: Mutex<Vec<Saved>> = Mutex::new(Vec::new());
static FRAMES: Mutex<Option<(PathBuf, Frames)>> = Mutex::new(None);

type Frames = Vec<(Arc<Img>, u32)>;

struct Saved {
    result: Result<PathBuf, String>,
    /// The edit this file holds; None when only a selection was saved.
    edit: Option<(Option<PathBuf>, Edit)>,
    /// Save As: the file it was told to write.
    to: Option<PathBuf>,
    clip: Option<Sel>,
}

// One-shot timers. Nothing here repeats, so an idle window costs nothing.
const T_TOAST: usize = 1;
const T_FRAME: usize = 2;
const T_CURSOR: usize = 3;
const T_HIDE: usize = 4;
/// Repeats, but only while Windows holds our loop (moving the window, a dialog) and a video runs.
const T_VIDEO: usize = 5;
const T_SLIDE: usize = 6;
/// Repeats while music plays: its time line moves on.
const T_SONG: usize = 7;
const T_RULER: usize = 8;

// ---------------------------------------------------------------- documents

#[derive(Clone, PartialEq, Default, Debug)]
struct Edit {
    ops: Vec<Op>,
    adj: Adjust,
}

#[derive(Clone, Default)]
struct History {
    now: Edit,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    saved: Option<(Edit, String)>,
    /// The edit last copied or being written right now: closing does not lose it.
    safe: Option<Edit>,
}

impl History {
    fn loose(&self) -> bool {
        self.now != Edit::default() && self.safe.as_ref() != Some(&self.now) && self.saved.as_ref().is_none_or(|s| s.0 != self.now)
    }
}

/// An open picture: the untouched pixels plus a list of edits replayed on top.
struct Doc {
    path: Option<PathBuf>,
    src: Arc<Img>,
    cur: Arc<Img>,
    exif: Option<Vec<u8>>,
    bytes: u64,
    modified: Option<SystemTime>,
    hist: History,
    stats: Option<Arc<Stats>>,
    /// Changes whenever `cur` does; caches compare it.
    stamp: u64,
    frames: Frames,
    frame: usize,
    song: Vec<String>,
}

impl Doc {
    fn set(&mut self, new: Edit) {
        if new.ops == self.hist.now.ops {
            self.hist.now = new;
            return;
        }
        let old = &self.hist.now.ops;
        let (mut img, rest) = match new.ops.strip_prefix(&old[..]) {
            Some(rest) => (self.cur.clone(), rest),
            None => (self.src.clone(), &new.ops[..]),
        };
        for op in rest {
            img = Arc::new(img::apply_op(&img, *op));
        }
        self.show(img);
        self.hist.now = new;
    }

    fn show(&mut self, img: Arc<Img>) {
        self.cur = img;
        self.stats = None;
        self.stamp = next_stamp();
    }

    fn stats(&mut self) -> Arc<Stats> {
        self.stats.get_or_insert_with(|| Arc::new(img::stats(&self.cur))).clone()
    }
}

fn next_stamp() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    modified: SystemTime,
    created: SystemTime,
    size: u64,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sort {
    /// Like the Explorer window showing this folder.
    Folder,
    Date,
    Name,
    Random,
}

fn like_explorer(v: &mut [Entry], by: shell::Column, down: bool) {
    use shell::Column::*;
    v.sort_by(|a, b| {
        let o = match by {
            Name => shell::natural_cmp(&a.path, &b.path),
            Modified => a.modified.cmp(&b.modified),
            Created => a.created.cmp(&b.created),
            Size => a.size.cmp(&b.size),
            Type => ext_of(&a.path).cmp(&ext_of(&b.path)),
        };
        if down { o.reverse() } else { o }.then_with(|| shell::natural_cmp(&a.path, &b.path))
    });
}

fn sort_files(v: &mut [Entry], by: Sort, flip: bool) {
    match by {
        Sort::Folder => {} // see `like_explorer`
        Sort::Date => v.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| shell::natural_cmp(&a.path, &b.path))),
        Sort::Name => v.sort_by(|a, b| shell::natural_cmp(&a.path, &b.path)),
        Sort::Random => {
            let mut s = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
            for i in (1..v.len()).rev() {
                (s ^= s << 13, s ^= s >> 7, s ^= s << 17);
                v.swap(i, (s % (i as u64 + 1)) as usize);
            }
        }
    }
    if flip {
        v.reverse();
    }
}

// ---------------------------------------------------------------- commands

#[derive(Clone, Copy, PartialEq, Debug)]
enum Cmd {
    Open,
    Paste,
    Prev,
    Next,
    First,
    Last,
    Fit,
    ZoomIn,
    ZoomOut,
    TurnRight,
    TurnLeft,
    Mirror,
    Flip,
    CropTool,
    SelectAll,
    Crop,
    Pixelate,
    ZoomSel,
    Unselect,
    Copy,
    CopyPath,
    Save,
    SaveAs,
    Undo,
    Redo,
    Filters,
    Preset(usize),
    Auto,
    Lift,
    Compare,
    Strip,
    Bars,
    Bar(usize),
    Import,
    Export,
    Play,
    Seek(i32),
    Volume(i32),
    Mute,
    Speed(i32),
    Step(bool),
    Repeat,
    Info,
    Backdrop,
    Lock,
    Slides,
    Explore,
    Delete,
    /// For good, not to the Recycle Bin.
    Erase,
    ByFolder,
    ByDate,
    ByName,
    ByRandom,
    Full,
    Help,
    Reload,
    Escape,
    Close,
}

/// Work that opens dialogs or resizes the window: Windows calls back into us while it runs,
/// so it waits until the app state is free again.
enum Todo {
    Open,
    SaveAs(PathBuf),
    /// The file, and whether it skips the Recycle Bin.
    Delete(PathBuf, bool),
    Restore(PathBuf),
    Full,
    Import,
    Export,
    Place(RECT),
    Quit,
}

/// Same order as the 6 x 5 sheet in assets/icons.png.
#[rustfmt::skip]
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ic {
    Prev, Next, Fit, Turn, Crop, Auto,
    Filters, Compare, Undo, Copy, Save, Strip,
    Info, Full, Help, Zoom, Pixelate, Cancel,
    Open, Paste, Link, SaveAs, Mirror, Flip,
    Date, Name, Shuffle, Backdrop, Explore, Delete,
}

type Item = (Cmd, Ic, &'static str, &'static str);

const TOOLS: &[Item] = &[
    (Cmd::Prev, Ic::Prev, "Previous", "Left"),
    (Cmd::Next, Ic::Next, "Next", "Right"),
    (Cmd::Fit, Ic::Fit, "Fit / 100%", "Space"),
    (Cmd::TurnRight, Ic::Turn, "Rotate", "R"),
    (Cmd::CropTool, Ic::Crop, "Select an area", "C"),
    (Cmd::Filters, Ic::Filters, "Filters", "E"),
    (Cmd::Auto, Ic::Auto, "Auto fix", "A"),
    (Cmd::Compare, Ic::Compare, "Hold to see the original", "O"),
    (Cmd::Undo, Ic::Undo, "Undo", "Ctrl+Z"),
    (Cmd::Copy, Ic::Copy, "Copy", "Ctrl+C"),
    (Cmd::Save, Ic::Save, "Save a copy", "Ctrl+S"),
    (Cmd::Strip, Ic::Strip, "Thumbnails", "T"),
    (Cmd::Info, Ic::Info, "Info", "I"),
    (Cmd::Full, Ic::Full, "Full screen", "F"),
    (Cmd::Help, Ic::Help, "All shortcuts", "F1"),
];

const SEL_MENU: &[Item] = &[
    (Cmd::Crop, Ic::Crop, "Crop", "Enter"),
    (Cmd::Save, Ic::Save, "Save clip", "Ctrl+S"),
    (Cmd::Copy, Ic::Copy, "Copy clip", "Ctrl+C"),
    (Cmd::ZoomSel, Ic::Zoom, "Zoom to it", "Z"),
    (Cmd::Pixelate, Ic::Pixelate, "Pixelate it", "P"),
    (Cmd::Unselect, Ic::Cancel, "Cancel", "Esc"),
];

const MAIN_MENU: &[Item] = &[
    (Cmd::Open, Ic::Open, "Open...", "Ctrl+O"),
    (Cmd::Paste, Ic::Paste, "Paste picture", "Ctrl+V"),
    (Cmd::Copy, Ic::Copy, "Copy picture", "Ctrl+C"),
    (Cmd::CopyPath, Ic::Link, "Copy file path", "Ctrl+Shift+C"),
    (Cmd::Save, Ic::Save, "Save a copy", "Ctrl+S"),
    (Cmd::SaveAs, Ic::SaveAs, "Save as...", "Ctrl+Shift+S"),
    (Cmd::Filters, Ic::Filters, "Filters", "E"),
    (Cmd::Mirror, Ic::Mirror, "Mirror", "H"),
    (Cmd::Flip, Ic::Flip, "Flip", "V"),
    (Cmd::ByFolder, Ic::Explore, "Sort like the folder", ""),
    (Cmd::ByDate, Ic::Date, "Sort by date", "M"),
    (Cmd::ByName, Ic::Name, "Sort by name", "N"),
    (Cmd::ByRandom, Ic::Shuffle, "Shuffle", ""),
    (Cmd::Slides, Ic::Next, "Slideshow", "S"),
    (Cmd::Backdrop, Ic::Backdrop, "Change backdrop", "B"),
    (Cmd::Bars, Ic::Strip, "Settings...", ""),
    (Cmd::Explore, Ic::Explore, "Show in folder", "W"),
    (Cmd::Delete, Ic::Delete, "Move to Recycle Bin", "Del"),
];

/// The settings: how the bars come and go. Each click on a row takes the next choice; the first one is the default.
const BARS: &[Item] = &[
    (Cmd::Bar(RIBBON), Ic::Strip, "Ribbon", ""),
    (Cmd::Bar(TOOLBAR), Ic::Filters, "Toolbar", ""),
    (Cmd::Bar(ZONE), Ic::Fit, "Hover area", ""),
    (Cmd::Bar(APPEAR), Ic::Compare, "Appear", ""),
    (Cmd::Bar(LEAVE), Ic::Cancel, "Disappear", ""),
    (Cmd::Bar(DEL), Ic::Delete, "Delete", ""),
    (Cmd::Bar(ERASE), Ic::Delete, "Shift+Delete", ""),
    (Cmd::Import, Ic::Open, "Import settings...", ""),
    (Cmd::Export, Ic::Save, "Export settings...", ""),
];
const CHOICES: [&[&str]; 7] = [
    &["On hover", "Always", "In a window", "Never"],
    &["On hover", "Always", "In a window", "Never"],
    &["Bottom edge", "Lower third"],
    &["Softly", "At once"],
    &["Softly", "After a second", "At once"],
    &["At once", "Press twice"],
    &["Ask first", "At once"],
];
const RIBBON: usize = 0;
const TOOLBAR: usize = 1;
const ZONE: usize = 2;
const APPEAR: usize = 3;
const LEAVE: usize = 4;
const DEL: usize = 5;
const ERASE: usize = 6;

/// Toolbar and main menu leave a gap with a thin line before these.
fn gaps(items: &[Item]) -> i32 {
    let first = |c| matches!(c, Cmd::Fit | Cmd::Filters | Cmd::Copy | Cmd::Strip | Cmd::ByFolder | Cmd::Explore | Cmd::Bar(DEL) | Cmd::Import);
    items.iter().filter(|i| first(i.0)).count() as i32
}

const RATIOS: [(&str, Option<f64>); 7] = [
    ("Free", None),
    ("1:1", Some(1.)),
    ("4:5", Some(0.8)),
    ("4:3", Some(4. / 3.)),
    ("3:2", Some(1.5)),
    ("16:9", Some(16. / 9.)),
    ("9:16", Some(9. / 16.)),
];

const HELP: &[(&str, &str)] = &[
    ("Drag", "Select an area"),
    ("Drag, zoomed in", "Move the picture"),
    ("Ctrl+drag, right-drag, C", "Select while zoomed in"),
    ("Shift while selecting", "Square"),
    ("Enter", "Crop to the selection"),
    ("P  /  Z", "Pixelate / zoom to the selection"),
    ("Ctrl+A", "Select all, then pull the edges"),
    ("Arrows  /  Shift+arrows", "Nudge / resize the selection"),
    ("", ""),
    ("Ctrl+S", "Save a copy (_crop, _edit), never overwrites"),
    ("Ctrl+Shift+S", "Save as..."),
    ("Ctrl+C  /  Ctrl+V", "Copy / paste a picture"),
    ("Ctrl+Z  /  Ctrl+Y", "Undo (also a Del) / redo"),
    ("Del  /  Shift+Del", "Recycle Bin / delete for good"),
    ("W", "Show in folder"),
    ("Left / Right, Ctrl+wheel", "Previous / next"),
    ("Home / End", "First / last"),
    ("Wheel, + / -", "Zoom at the cursor"),
    ("Space, double-click", "Fit / 100%  (also Ctrl+0 / Ctrl+1)"),
    ("Up / Down, R", "Rotate"),
    ("H  /  V", "Mirror / flip"),
    ("L", "Keep zoom and place on the next picture"),
    ("", ""),
    ("E", "Filters and sliders"),
    ("1 ... 9, 0", "Quick filters, 0 = original"),
    ("A or F5  /  F6", "Auto fix / lift shadows"),
    ("O (hold)", "See the original"),
    ("T  /  I", "Keep the ribbon up / photo info"),
    ("Right-click a bar", "How the bars appear and leave"),
    ("Space on a video or song", "Play / pause, Esc stops it"),
    ("Shift / Ctrl+Left, Right", "Jump 5 s / 10 s in a video, both 30 s"),
    ("Up / Down, wheel,  M", "Volume, mute"),
    ("[  /  ]     ,  /  .     L", "Speed, one frame back / on, repeat"),
    ("Ctrl+C  /  Ctrl+S in a video", "Copy / save this frame"),
    ("B", "Backdrop: checker, black, white, grey, magenta"),
    ("N  /  M", "Sort by name / date (again: reverse)"),
    ("F or F11  /  S", "Full screen / slideshow"),
    ("Esc  /  Ctrl+W", "Step back, then close / close"),
];

const SPEEDS: [f64; 8] = [0.25, 0.5, 0.75, 1., 1.25, 1.5, 2., 3.];
/// The buttons under a playing video; after them come the time line and the volume line.
const DECK: [(Cmd, &str); 6] = [
    (Cmd::Prev, "Previous file   Left"),
    (Cmd::Play, "Play / pause   Space"),
    (Cmd::Next, "Next file   Right"),
    (Cmd::Mute, "Mute   M"),
    (Cmd::Speed(1), "Speed   [  ]"),
    (Cmd::Full, "Full screen   F"),
];
const TIME: usize = 6;
const SOUND: usize = 7;
/// The speed ruler above the video controls, and the upright volume line at the right edge.
const RATE: usize = 8;
const LOUD: usize = 9;
/// The round buttons at the sides of a video: ten seconds back, ten on.
const BACK: usize = 10;
const ON: usize = 11;

/// Parts over a video that come and go on their own: `App::parts`.
const LOUDNESS: usize = 0;
const SIDES: usize = 1;
const RULER: usize = 2;

const BACKDROPS: [(&str, u32); 5] =
    [("Checkerboard", 0), ("Black", 0), ("White", 0xFFFFFF), ("Grey", 0x808080), ("Magenta", 0xFF00FF)];

// ---------------------------------------------------------------- app

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Picture,
    Tool(usize),
    /// A place on the video controls: `DECK`, `TIME`, `SOUND`, `RATE`, `LOUD`, `BACK` or `ON`.
    Deck(usize),
    Chip(usize),
    Slider(usize),
    Thumb(usize),
    Map,
    Item(usize),
    Ratio(usize),
    /// Bits: 1 left, 2 top, 4 right, 8 bottom.
    Edge(u8),
    Inside,
    /// Panel background: swallows clicks.
    Dead,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag {
    None,
    /// Button is down, not moved yet. `select` = what the drag will turn into.
    Maybe { from: (i32, i32), select: bool, right: bool },
    Select { anchor: (f64, f64) },
    Edge { edge: u8, start: Sel },
    Move { grab: (f64, f64), start: Sel },
    Pan { last: (i32, i32) },
    Map,
    Slider(usize),
    Deck(usize),
    /// The speed ruler. Let go without moving it: normal speed.
    Rate { from: i32, start: f64, moved: bool },
    Press(Hit),
}

/// Selection in picture pixels: left, top, right, bottom.
type Sel = [f64; 4];

struct Menu {
    at: (i32, i32),
    items: &'static [Item],
}

/// Zoom, then the picture point in the middle of the window.
type View = [f64; 3];

struct Glide {
    from: View,
    to: View,
    fit: bool,
}

/// What the cached backbuffer was made from. Equal keys = nothing to redo.
#[derive(Clone, Copy, PartialEq, Default)]
struct Geo {
    stamp: u64,
    full: Rc,
    vis: Rc,
    canvas: (i32, i32),
}

struct App {
    hwnd: HWND,
    c: Canvas,
    s: f32,
    photos: Pool<Photo>,
    thumbs: Pool<Option<Img>>,
    dir: PathBuf,
    dir_time: Option<SystemTime>,
    files: Vec<Entry>,
    idx: usize,
    step: isize,
    sort: Sort,
    flip: bool,
    /// The file we want on screen; the old picture stays up until it is ready.
    target: Option<PathBuf>,
    doc: Option<Doc>,
    error: Option<String>,
    kept: HashMap<PathBuf, History>,
    zoom: f64,
    cx: f64,
    cy: f64,
    fit: bool,
    lock: bool,
    glide: Option<Glide>,
    last_tick: Instant,
    sel: Option<Sel>,
    menu: Option<Menu>,
    drag: Drag,
    arm: bool,
    ratio: usize,
    mouse: (i32, i32),
    tracking: bool,
    wheel: f64,
    over: Hit,
    /// Bars that come on hover are up, or on their way.
    tools: bool,
    /// The mouse is where the bars live; `tools` may lag behind it.
    near: bool,
    /// How far the bars have faded in, 0..=1.
    fade: f32,
    filters: bool,
    /// One choice per row of `BARS`.
    bars: [usize; 7],
    info: bool,
    help: bool,
    help_y: i32,
    compare: bool,
    backdrop: usize,
    toast: Option<String>,
    delete_ready: Option<PathBuf>,
    /// The last file sent to the Recycle Bin, with its edits: Ctrl+Z brings it back until something newer can be undone.
    binned: Option<(PathBuf, History)>,
    /// Where each video was left, for coming back to it.
    left_at: HashMap<PathBuf, f64>,
    /// The slideshow runs. Each picture that arrives sets the timer for the next one.
    slides: bool,
    /// Told once that edits are not saved; the next close goes through.
    leaving: bool,
    full: Option<WINDOWPLACEMENT>,
    hide_cursor: bool,
    rs: fir::Resizer,
    scaled: Vec<u8>,
    base: Vec<u32>,
    geo: Geo,
    painted: Option<(Geo, Adjust, usize)>,
    monitor: HMONITOR,
    /// None on an sRGB screen: nothing to change.
    screen_colours: Option<img::Screen>,
    chips: Option<(u64, i32, Vec<Img>, Adjust)>,
    icons: Vec<Img>,
    map: Option<(u64, Adjust, Img)>,
    saves: Vec<std::thread::JoinHandle<()>>,
    /// Files being replaced right now. Editing them waits: the new file will already hold the edits.
    replacing: Vec<PathBuf>,
    /// A video is running or about to.
    playing: bool,
    player: Option<Player>,
    /// Counts starts, so news from a video we already left is ignored.
    play_id: u64,
    volume: i32,
    mute: bool,
    speed: f64,
    /// The volume line, the side buttons, the speed ruler: is each wanted, and how far has it faded in.
    parts: [(bool, f32); 3],
    /// The mouse is on the speed number or its ruler; the ruler itself may lag behind.
    near_rate: bool,
    repeat: bool,
    todo: Vec<Todo>,
    dirty: bool,
}

impl App {
    fn px(&self, v: i32) -> i32 {
        (v as f32 * self.s).round() as i32
    }

    // ------------------------------------------------------------ files

    fn open(&mut self, p: &Path) {
        if self.stay() {
            return;
        }
        let p = std::path::absolute(p).unwrap_or(p.to_path_buf());
        self.files.clear();
        self.idx = 0;
        if p.is_dir() {
            self.dir = p;
            self.target = None;
            self.doc.take_if(|d| d.path.is_none());
        } else {
            self.dir = p.parent().map(Path::to_path_buf).unwrap_or_default();
            self.aim(p.clone());
            // Opened on purpose: it plays. Only browsing past a video leaves it still.
            if shell::plays(&p) && !self.playing && p.exists() {
                self.start(p);
            }
        }
        self.scan();
    }

    fn scan(&mut self) {
        let (dir, sort, flip) = (self.dir.clone(), self.sort, self.flip);
        self.dir_time = modified(&dir);
        std::thread::spawn(move || {
            let list = std::fs::read_dir(&dir).into_iter().flatten().flatten();
            let mut v: Vec<Entry> = list
                .filter(|e| shell::is_image(&e.path()) || shell::plays(&e.path()))
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    let t = |t: std::io::Result<SystemTime>| t.unwrap_or(SystemTime::UNIX_EPOCH);
                    m.is_file().then(|| Entry { path: e.path(), modified: t(m.modified()), created: t(m.created()), size: m.len() })
                })
                .collect();
            if sort == Sort::Folder {
                let (by, down) = shell::explorer_order(&dir).unwrap_or((shell::Column::Name, false)); // Explorer's own default
                like_explorer(&mut v, by, down);
            } else {
                sort_files(&mut v, sort, flip);
            }
            *SCANNED.lock().unwrap() = Some((dir, v));
            shell::post(&WINDOW, WM_SCAN);
        });
    }

    fn scanned(&mut self) {
        let Some((dir, v)) = SCANNED.lock().unwrap().take() else { return };
        if dir != self.dir {
            return;
        }
        // Changed on disk since the last look: what we loaded early is old.
        let old: HashMap<PathBuf, SystemTime> = std::mem::replace(&mut self.files, v).into_iter().map(|e| (e.path, e.modified)).collect();
        for e in self.files.iter().filter(|e| old.get(&e.path).is_some_and(|m| *m != e.modified)) {
            self.thumbs.forget(&e.path);
        }
        match &self.target {
            Some(t) => {
                if let Some(i) = self.files.iter().position(|e| e.path == *t) {
                    self.idx = i;
                } else if let Some(i) = self.files.iter().position(|e| same(&e.path, t)) {
                    // Opened as PHOTO.JPG, listed as photo.jpg: go by the folder's spelling.
                    let (old, new) = (t.clone(), self.files[i].path.clone());
                    self.idx = i;
                    if let Some(h) = self.kept.remove(&old) {
                        self.kept.insert(new.clone(), h);
                    }
                    if let Some(d) = self.doc.as_mut().filter(|d| d.path.as_ref() == Some(&old)) {
                        d.path = Some(new.clone());
                    }
                    self.target = Some(new);
                }
                self.prefetch();
            }
            // A folder was opened. (A pasted picture has no path and stays.)
            None if self.doc.as_ref().is_none_or(|d| d.path.is_some()) => {
                if self.files.is_empty() {
                    self.say("Nothing to show in this folder");
                }
                self.jump(0);
            }
            None => {}
        }
        self.idx = self.idx.min(self.files.len().saturating_sub(1));
        self.retitle();
        self.dirty = true;
    }

    fn resort(&mut self, by: Sort) {
        self.flip = by == self.sort && matches!(by, Sort::Date | Sort::Name) && !self.flip;
        self.sort = by;
        if by == Sort::Folder {
            self.scan();
        }
        sort_files(&mut self.files, by, self.flip);
        if let Some(t) = &self.target {
            self.idx = self.files.iter().position(|e| e.path == *t).unwrap_or(0);
        }
        self.prefetch();
        self.retitle();
        self.say(match (by, self.flip) {
            (Sort::Folder, _) => "Same order as the folder in Explorer",
            (Sort::Date, false) => "Newest first",
            (Sort::Date, true) => "Oldest first",
            (Sort::Name, false) => "By name",
            (Sort::Name, true) => "By name, reversed",
            (Sort::Random, _) => "Shuffled",
        });
    }

    /// A pasted picture has no file to come back to: with unsaved edits, the first try to leave it only warns.
    fn stay(&mut self) -> bool {
        let stay = !self.leaving && self.doc.as_ref().is_some_and(|d| d.path.is_none() && d.hist.loose());
        if stay {
            self.say_for("Not saved yet. Ctrl+S keeps a copy, once more drops the edits", 5000);
            self.leaving = true;
        }
        stay
    }

    fn jump(&mut self, i: usize) {
        if self.stay() {
            return;
        }
        if let Some(e) = self.files.get(i) {
            let p = e.path.clone();
            self.idx = i;
            self.aim(p);
        } else {
            self.dirty = true;
        }
    }

    fn go(&mut self, step: isize) {
        if self.files.is_empty() {
            return;
        }
        self.step = step;
        // A pasted picture is not in the list: step back into it where we left.
        let step = if self.target.is_none() { 0 } else { step };
        let (to, n) = (self.idx as isize + step, self.files.len() as isize);
        self.jump(to.rem_euclid(n) as usize);
        if n > 1 && !(0..n).contains(&to) {
            self.say(if to < 0 { "Jumped to the last one" } else { "Back to the first one" });
        }
    }

    fn aim(&mut self, p: PathBuf) {
        if self.target.as_ref() != Some(&p) {
            self.error = None; // it belongs to the file we are leaving
            // From a playing video to the next it keeps playing; from a paused one, or to a picture, it just shows.
            let (was, on) = (self.playing, self.playing && !self.paused() && shell::plays(&p));
            self.stop();
            if on {
                self.start(p.clone());
            } else if was {
                player::rest();
            }
        }
        self.target = Some(p);
        self.prefetch();
        self.arrived();
    }

    /// Target first, then the pictures you are most likely to look at next.
    fn prefetch(&self) {
        let Some(t) = &self.target else { return };
        let n = self.files.len() as isize;
        let big = self.doc.as_ref().is_some_and(|d| d.src.px.len() > 240_000_000); // over 60 MP: go easy on RAM
        let mut want = vec![t.clone()];
        if self.files.get(self.idx).is_some_and(|e| e.path == *t) {
            for k in [1, -1, 2].into_iter().take(if big { 1 } else { 3 }) {
                let p = &self.files[(self.idx as isize + k * self.step).rem_euclid(n) as usize].path;
                if !want.contains(p) {
                    want.push(p.clone());
                }
            }
        }
        self.photos.want(want);
    }

    /// Show the target if it has finished loading.
    fn arrived(&mut self) {
        let Some(t) = self.target.clone() else { return };
        if self.shown() {
            return;
        }
        let Some(photo) = self.photos.get(&t) else { return };
        let now = modified(&t);
        if now.is_some() && now != photo.modified {
            return self.photos.forget(&t); // changed since it was loaded early: load it again
        }
        match &photo.result {
            Ok(l) => {
                let hist = self.kept.get(&t).cloned().unwrap_or_default();
                let doc = Doc {
                    modified: photo.modified,
                    path: Some(t.clone()),
                    src: l.img.clone(),
                    cur: l.img.clone(),
                    exif: l.exif.clone(),
                    bytes: l.bytes,
                    hist: History::default(),
                    stats: None,
                    stamp: next_stamp(),
                    frames: vec![],
                    frame: 0,
                    song: photo.song.clone(),
                };
                self.show(doc, hist);
                if l.animated {
                    std::thread::spawn(move || {
                        let f = img::decode_frames(&t);
                        if f.len() > 1 {
                            *FRAMES.lock().unwrap() = Some((t, f));
                            shell::post(&WINDOW, WM_FRAMES);
                        }
                    });
                }
            }
            Err(e) => {
                self.keep_edits();
                self.doc = None;
                self.error = Some(e.clone());
                self.next_slide();
                self.clear_sel();
                self.retitle();
                self.dirty = true;
            }
        }
    }

    /// The video or song on screen: a still with a play button until it plays.
    fn video(&self) -> Option<&Path> {
        self.target.as_deref().filter(|p| self.shown() && shell::plays(p))
    }

    /// The picture on screen is a video's still, also while the next file is loading.
    fn on_video(&self) -> bool {
        self.doc.as_ref().and_then(|d| d.path.as_deref()).is_some_and(shell::plays)
    }

    /// A cover is on screen.
    fn on_music(&self) -> bool {
        self.doc.as_ref().and_then(|d| d.path.as_deref()).is_some_and(shell::is_music)
    }

    /// Music is playing. Its controls stay up: there is nothing they could cover.
    fn music(&self) -> bool {
        self.player.as_ref().is_some_and(|v| v.music())
    }

    fn shown(&self) -> bool {
        self.target.is_some() && self.doc.as_ref().is_some_and(|d| d.path == self.target)
    }

    /// Nothing open and nothing on its way.
    fn blank(&self) -> bool {
        self.doc.is_none() && self.target.is_none()
    }

    fn keep_edits(&mut self) {
        if let Some(Doc { path: Some(p), hist, .. }) = &self.doc {
            if hist.now != Edit::default() || !hist.undo.is_empty() {
                self.kept.insert(p.clone(), hist.clone());
            } else {
                self.kept.remove(p);
            }
        }
    }

    fn show(&mut self, mut doc: Doc, hist: History) {
        self.keep_edits();
        let place = self.lock.then(|| self.doc.as_ref().map(|d| (self.zoom * d.cur.w as f64, self.cx / d.cur.w as f64, self.cy / d.cur.h as f64)));
        doc.set(hist.now.clone());
        doc.hist = hist;
        let (w, h) = (doc.cur.w as f64, doc.cur.h as f64);
        self.doc = Some(doc);
        self.error = None;
        self.clear_sel();
        self.glide = None;
        self.delete_ready = None;
        match place.flatten() {
            Some((zw, x, y)) if !self.fit => {
                (self.zoom, self.cx, self.cy) = (zw / w, x * w, y * h);
                self.clamp();
            }
            _ => self.refit(),
        }
        self.prefetch();
        self.retitle();
        self.next_slide();
        if self.full.is_some() && !self.leaving && !self.slides {
            self.say(&self.label());
        }
        self.dirty = true;
    }

    fn name(&self) -> String {
        let p = self.doc.as_ref().map_or(self.target.as_ref(), |d| d.path.as_ref());
        p.and_then(|p| p.file_name()).map_or("Clipboard picture".into(), |n| n.to_string_lossy().into_owned())
    }

    /// Name and place in the folder.
    fn label(&self) -> String {
        let mut t = self.name();
        if self.files.len() > 1 && self.target.is_some() {
            t += &format!("   {} / {}", self.idx + 1, self.files.len());
        }
        t
    }

    fn retitle(&self) {
        let mut t = String::from("LeoView");
        if self.target.is_some() || self.doc.is_some() {
            t = self.label();
            if let Some(d) = &self.doc {
                if self.video().is_none() {
                    t += &format!("   {} × {}", d.cur.w, d.cur.h);
                }
                if d.hist.now != Edit::default() && d.hist.saved.as_ref().is_none_or(|s| s.0 != d.hist.now) {
                    t += "   (not saved)";
                }
            }
        }
        let _ = unsafe { SetWindowTextW(self.hwnd, PCWSTR(wide(t).as_ptr())) };
    }

    fn reload(&mut self) {
        if let Some(t) = self.target.clone() {
            self.photos.forget(&t);
            self.thumbs.forget(&t);
            self.keep_edits();
            self.doc = None;
        }
        self.scan();
    }

    /// Coming back to the window: pick up files another program changed.
    fn refresh(&mut self) {
        if let Some(Doc { path: Some(p), modified: m, .. }) = &self.doc {
            let now = modified(p);
            if now.is_some() && now != *m {
                return self.reload();
            }
        }
        if !self.dir.as_os_str().is_empty() && modified(&self.dir) != self.dir_time {
            self.scan();
        }
    }

    // ------------------------------------------------------------ view

    fn filters_h(&self) -> i32 {
        if self.filters { self.px(154) } else { 0 }
    }
    fn strip_h(&self) -> i32 {
        if self.pinned(RIBBON) { self.px(88) } else { 0 }
    }
    fn bar_h(&self) -> i32 {
        if self.pinned(TOOLBAR) { self.px(74) } else { 0 }
    }
    /// Takes its own room below the picture.
    fn pinned(&self, bar: usize) -> bool {
        self.bars[bar] == 1 || self.bars[bar] == 2 && self.full.is_none()
    }
    /// Comes and goes with the mouse.
    fn floats(&self, bar: usize) -> bool {
        // While a video plays only its controls come up; the ribbon would cover the picture.
        !(bar == RIBBON && self.player.is_some() && !self.music()) && (self.bars[bar] != 3 && !self.pinned(bar) && (bar == TOOLBAR || self.files.len() > 1))
    }
    fn up(&self, bar: usize) -> bool {
        self.stays(bar) || self.tools && self.floats(bar)
    }
    fn stays(&self, bar: usize) -> bool {
        self.pinned(bar) || bar == TOOLBAR && self.music() && self.bars[bar] != 3
    }
    /// The bottom edge the bars stand on.
    fn floor(&self) -> i32 {
        self.c.h - self.filters_h() - self.strip_h()
    }
    /// Where the picture lives: the window minus pinned panels.
    fn area(&self) -> Rc {
        // A cover leaves room for its title and the controls.
        let song = if self.on_music() && self.c.h > self.px(320) { self.px(64) + self.px(74) - self.bar_h() } else { 0 };
        rc(0, 0, self.c.w, (self.floor() - self.bar_h() - song).max(1))
    }
    fn size(&self) -> (f64, f64) {
        self.doc.as_ref().map_or((1., 1.), |d| (d.cur.w as f64, d.cur.h as f64))
    }
    fn fit_zoom(&self) -> f64 {
        let ((w, h), a) = (self.size(), self.area());
        (a.w as f64 / w).min(a.h as f64 / h)
    }
    fn refit(&mut self) {
        let (w, h) = self.size();
        (self.fit, self.zoom, self.cx, self.cy) = (true, self.fit_zoom(), w / 2., h / 2.);
    }
    fn clamp(&mut self) {
        let ((w, h), a) = (self.size(), self.area());
        let axis = |c: f64, len: f64, view: i32| {
            let half = view as f64 / 2. / self.zoom;
            if len <= half * 2. { len / 2. } else { c.clamp(half, len - half) }
        };
        (self.cx, self.cy) = (axis(self.cx, w, a.w), axis(self.cy, h, a.h));
    }
    /// The whole picture in window pixels. Rounded once here, so panning never jitters.
    fn dest(&self) -> Rc {
        let ((w, h), a) = (self.size(), self.area());
        let at = |mid: i32, c: f64| (mid as f64 - c * self.zoom).round() as i32;
        let len = |v: f64| (v * self.zoom).round().max(1.) as i32;
        let (mx, my) = a.mid();
        rc(a.x + at(mx, self.cx), a.y + at(my, self.cy), len(w), len(h))
    }
    /// Bigger than the window: dragging moves it instead of selecting.
    fn zoomed(&self) -> bool {
        let (d, a) = (self.dest(), self.area());
        self.doc.is_some() && (d.w > a.w + 1 || d.h > a.h + 1)
    }
    fn to_img(&self, p: (i32, i32)) -> (f64, f64) {
        let (d, (w, h)) = (self.dest(), self.size());
        ((p.0 - d.x) as f64 * w / d.w as f64, (p.1 - d.y) as f64 * h / d.h as f64)
    }
    /// Zoom around a point of the window; `fit` ends centred instead.
    fn glide_to(&mut self, z: f64, at: (i32, i32), fit: bool) {
        let ((w, h), (mx, my)) = (self.size(), self.area().mid());
        let (ox, oy) = ((at.0 - mx) as f64, (at.1 - my) as f64);
        let to = if fit { [z, w / 2., h / 2.] } else { [z, self.cx + ox / self.zoom - ox / z, self.cy + oy / self.zoom - oy / z] };
        self.glide_view(to, fit);
    }
    fn glide_view(&mut self, to: View, fit: bool) {
        if self.doc.is_none() {
            return;
        }
        self.fit = false;
        self.last_tick = Instant::now();
        self.glide = Some(Glide { from: [self.zoom, self.cx, self.cy], to, fit });
        shell::post(&WINDOW, WM_NULL); // wakes the main loop even when a mouse tool sent the wheel directly
        self.say_for(&format!("{:.0}%", to[0] * 100.), 700);
    }
    fn zoom_by(&mut self, notches: f64, at: (i32, i32)) {
        let from = self.glide.as_ref().map_or(self.zoom, |g| g.to[0]);
        let fit = self.fit_zoom();
        let (to, fits) = zoom_step(from, notches, fit);
        self.glide_to(to, at, fits);
    }
    fn toggle_fit(&mut self, at: (i32, i32)) {
        if self.fit || self.glide.as_ref().is_some_and(|g| g.fit) {
            self.glide_to(1., at, false);
        } else {
            self.glide_to(self.fit_zoom(), at, true);
        }
    }

    fn moving(&self) -> bool {
        self.animating() || self.rolling()
    }
    fn animating(&self) -> bool {
        self.glide.is_some() || self.parts.iter().any(|p| p.1 != p.0 as u8 as f32) || self.fade != self.tools as u8 as f32 || self.edge_scroll() != (0., 0.)
    }
    fn rolling(&self) -> bool {
        self.player.as_ref().is_some_and(|v| v.rolling()) && !unsafe { IsIconic(self.hwnd) }.as_bool()
    }
    /// Selecting past the window edge while zoomed in pulls the picture along.
    fn edge_scroll(&self) -> (f64, f64) {
        if !matches!(self.drag, Drag::Select { .. } | Drag::Edge { .. }) || !self.zoomed() {
            return (0., 0.);
        }
        let (a, m) = (self.area(), self.px(14));
        let push = |p: i32, len: i32| if p < m { (p - m) as f64 } else if p > len - m { (p - len + m) as f64 } else { 0. };
        let d = self.dest();
        let mut v = (push(self.mouse.0, a.w).clamp(-80., 80.), push(self.mouse.1, a.h).clamp(-80., 80.));
        if (v.0 < 0. && d.x >= 0) || (v.0 > 0. && d.x + d.w <= a.w) {
            v.0 = 0.;
        }
        if (v.1 < 0. && d.y >= 0) || (v.1 > 0. && d.y + d.h <= a.h) {
            v.1 = 0.;
        }
        v
    }
    /// The mouse came near the bars or left them.
    fn reveal(&mut self, near: bool) {
        if near == std::mem::replace(&mut self.near, near) || near == self.tools {
            return;
        }
        if !near && self.bars[LEAVE] == 1 {
            unsafe { SetTimer(Some(self.hwnd), T_HIDE, 1000, None) };
        } else {
            self.raise(near);
        }
    }
    fn raise(&mut self, up: bool) {
        (self.tools, self.near) = (up, up);
        if self.bars[if up { APPEAR } else { LEAVE }] == if up { 1 } else { 2 } {
            self.fade = up as u8 as f32;
        }
        self.last_tick = Instant::now();
        self.dirty = true;
        shell::post(&WINDOW, WM_NULL); // the main loop draws the fade
    }
    /// One step of everything that moves. False: nothing to draw.
    fn tick(&mut self) -> bool {
        let mut draw = self.animating();
        if let Some(v) = &mut self.player {
            let first = !v.ready();
            let new = v.tick();
            draw |= new;
            if first && new {
                trace("video plays");
                if v.music() {
                    unsafe { SetTimer(Some(self.hwnd), T_SONG, 250, None) };
                }
                if let Some(t) = self.target.as_ref().and_then(|p| self.left_at.remove(p)) {
                    v.seek(t);
                    self.say_for(&format!("Goes on at {}. Home starts over", clock(t)), 3000);
                }
            }
        }
        let dt = self.last_tick.elapsed().as_secs_f64().min(0.05);
        self.last_tick = Instant::now();
        if let Some(g) = &self.glide {
            let (from, to, fit) = (g.from, g.to, g.fit);
            let z = self.zoom * (to[0] / self.zoom).powf(1. - (-dt / 0.04).exp());
            let done = (to[0] / z).ln().abs() < 0.003;
            [self.zoom, self.cx, self.cy] = if done { to } else { along(from, to, z) };
            self.clamp();
            if done {
                self.glide = None;
                if fit {
                    self.refit();
                }
            }
        }
        let step = dt as f32 / 0.12;
        for (on, at) in &mut self.parts {
            *at = if *on { (*at + step).min(1.) } else { (*at - step).max(0.) };
        }
        self.fade = if self.tools { (self.fade + step).min(1.) } else { (self.fade - step).max(0.) };
        let v = self.edge_scroll();
        if v != (0., 0.) {
            self.cx += v.0 * dt * 25. / self.zoom;
            self.cy += v.1 * dt * 25. / self.zoom;
            self.clamp();
            self.drag_to(self.mouse, false);
        }
        draw
    }

    // ------------------------------------------------------------ messages on screen

    fn say(&mut self, s: &str) {
        self.say_for(s, 2200);
    }
    fn next_slide(&self) {
        if self.slides {
            unsafe { SetTimer(Some(self.hwnd), T_SLIDE, 4000, None) };
        }
    }

    fn end_slides(&mut self) {
        if std::mem::take(&mut self.slides) {
            let _ = unsafe { KillTimer(Some(self.hwnd), T_SLIDE) };
            player::keep_awake(false, false);
            self.say("Slideshow stopped");
        }
    }

    fn say_for(&mut self, s: &str, ms: u32) {
        (self.toast, self.leaving) = (Some(s.to_string()), false);
        unsafe { SetTimer(Some(self.hwnd), T_TOAST, ms, None) };
        self.dirty = true;
    }

    // ------------------------------------------------------------ edits

    /// Says why the picture cannot be edited right now.
    fn locked(&mut self) -> bool {
        let path = self.doc.as_ref().and_then(|d| d.path.as_ref());
        let saving = path.is_some_and(|p| self.replacing.iter().any(|r| same(r, p)));
        if saving {
            self.say("Still saving this file, one moment");
        } else if self.on_video() {
            self.say("Editing is for pictures. Space plays this");
        } else {
            return false;
        }
        true
    }

    fn change(&mut self, f: impl FnOnce(&mut Edit)) {
        if self.locked() {
            return;
        }
        let Some(d) = &mut self.doc else { return };
        let mut e = d.hist.now.clone();
        f(&mut e);
        if e == d.hist.now {
            return;
        }
        d.hist.undo.push(d.hist.now.clone());
        d.hist.redo.clear();
        self.binned = None;
        self.apply(e);
    }

    fn apply(&mut self, e: Edit) {
        let Some(d) = &mut self.doc else { return };
        let before = (d.cur.w, d.cur.h);
        d.set(e);
        if before != (d.cur.w, d.cur.h) {
            self.glide = None;
            self.refit();
            self.clear_sel();
        }
        self.retitle();
        self.dirty = true;
    }

    fn op(&mut self, op: Op) {
        self.change(|e| e.ops.push(op));
    }

    fn look(&mut self, a: Adjust) {
        self.change(|e| e.adj = a);
    }

    fn step_history(&mut self, back: bool) {
        if self.locked() {
            return;
        }
        let Some(d) = &mut self.doc else { return };
        let h = &mut d.hist;
        let (from, to) = if back { (&mut h.undo, &mut h.redo) } else { (&mut h.redo, &mut h.undo) };
        let Some(e) = from.pop() else { return self.say(if back { "Nothing to undo" } else { "Nothing to redo" }) };
        to.push(h.now.clone());
        self.apply(e);
    }

    fn clear_sel(&mut self) {
        (self.sel, self.menu, self.arm) = (None, None, false);
        if !matches!(self.drag, Drag::Press(_) | Drag::Slider(_)) {
            self.drag = Drag::None;
        }
        self.dirty = true;
    }

    /// The selection snapped to whole pixels.
    fn sel_r(&self) -> Option<R> {
        Some(snap(self.sel?, self.size()))
    }

    fn save(&mut self, to: Option<PathBuf>) {
        let sel = self.sel_r();
        let clip = self.sel;
        let Some(d) = &self.doc else { return };
        let e = d.hist.now.clone();
        if sel.is_none() && to.is_none() {
            if e == Edit::default() && d.path.is_some() {
                return self.say("Nothing to save yet: crop, rotate or filter first");
            }
            if let Some((s, name)) = &d.hist.saved {
                if *s == e {
                    let m = format!("Already saved as {name}");
                    return self.say(&m);
                }
            }
        }
        let only_crops = e.adj == Adjust::default() && e.ops.iter().all(|o| matches!(o, Op::Crop(_)));
        let (img, adj, exif) = (d.cur.clone(), e.adj, d.exif.clone());
        let (dir, stem, tag, ext) = match &d.path {
            Some(p) => (
                p.parent().map(Path::to_path_buf).unwrap_or_default(),
                p.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
                if only_crops { "crop" } else { "edit" },
                img::save_ext(&ext_of(p), img.alpha),
            ),
            None => (pictures_dir(), "clipboard".into(), if sel.is_some() || !e.ops.is_empty() { "crop" } else { "edit" }, "png"),
        };
        let edit = sel.is_none().then(|| (d.path.clone(), e.clone()));
        if let Some(d) = self.doc.as_mut().filter(|_| sel.is_none()) {
            d.hist.safe = Some(e);
        }
        self.replacing.extend(to.clone());
        self.saves.retain(|t| !t.is_finished());
        self.saves.push(std::thread::spawn(move || {
            let target = to.clone();
            let work = || -> Result<PathBuf, String> {
                let out = img::bake(&img, &adj, sel);
                let fail = |e: std::io::Error| e.to_string();
                if let Some(p) = to {
                    let data = img::encode(&out, &ext_of(&p), exif.as_deref())?;
                    // Write beside it, then swap in: a crash or full disk cannot eat the old file.
                    let tmp = p.with_extension(format!("leoview-{}.tmp", std::process::id()));
                    std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, &p)).map_err(|e| {
                        let _ = std::fs::remove_file(&tmp);
                        fail(e)
                    })?;
                    return Ok(p);
                }
                let data = img::encode(&out, ext, exif.as_deref())?;
                std::fs::create_dir_all(&dir).map_err(fail)?;
                img::save_tagged(&dir, &stem, tag, ext, &data).map_err(fail)
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or(Err("out of memory".into()));
            SAVED.lock().unwrap().push(Saved { result, edit, to: target, clip });
            shell::post(&WINDOW, WM_SAVED);
        }));
        self.say_for("Saving...", 60_000);
    }

    fn saved(&mut self) {
        for s in std::mem::take(&mut *SAVED.lock().unwrap()) {
            if let Some(i) = self.replacing.iter().position(|r| Some(r) == s.to.as_ref()) {
                self.replacing.swap_remove(i);
            }
            let p = match s.result {
                Ok(p) => p,
                Err(e) => {
                    if let Some(h) = s.edit.and_then(|(from, _)| self.hist_of(&from)) {
                        h.safe = None;
                    }
                    self.say_for(&format!("Not saved: {e}. Try Ctrl+Shift+S for another folder"), 6000);
                    continue;
                }
            };
            let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if s.clip.is_some() && self.sel == s.clip {
                self.clear_sel(); // kept until now: after a failed save it is still there
            }
            if let Some((from, edit)) = s.edit {
                if let Some(h) = self.hist_of(&from) {
                    h.saved = Some((edit, name.clone()));
                }
            }
            if s.to.is_some() {
                // Replaced on purpose: whatever we remember about that file belongs to its old pixels.
                self.photos.forget(&p);
                self.thumbs.forget(&p);
                self.kept.retain(|k, _| !same(k, &p));
                if let Some(old) = self.doc.take_if(|d| d.path.as_ref().is_some_and(|o| same(o, &p))) {
                    self.photos.forget(old.path.as_ref().unwrap());
                    self.clear_sel();
                    self.prefetch();
                }
            }
            self.say_for(&format!("Saved {name}"), 3000);
            if p.parent().is_some_and(|d| same(d, &self.dir)) {
                self.scan();
            }
            self.retitle();
        }
    }

    fn hist_of(&mut self, p: &Option<PathBuf>) -> Option<&mut History> {
        match &mut self.doc {
            Some(d) if d.path == *p => Some(&mut d.hist),
            _ => self.kept.get_mut(p.as_ref()?),
        }
    }

    /// Closing drops edits, so the first try shows the unsaved picture and says so.
    fn leave(&mut self) {
        let here = self.doc.as_ref().is_some_and(|d| d.hist.loose());
        let on = self.doc.as_ref().and_then(|d| d.path.as_ref());
        let other = self.kept.iter().find(|(p, h)| h.loose() && Some(*p) != on).map(|k| k.0.clone());
        if self.leaving || !here && other.is_none() {
            return self.todo.push(Todo::Quit);
        }
        if let Some(p) = other.filter(|_| !here) {
            match self.files.iter().position(|e| e.path == p) {
                Some(i) => self.jump(i),
                None => self.aim(p),
            }
        }
        self.say_for("Not saved yet. Ctrl+S keeps a copy, closing again drops the edits", 5000);
        self.leaving = true;
    }

    /// Switched on right now: shown in gold.
    fn lit(&self, c: Cmd) -> bool {
        match c {
            Cmd::Filters => self.filters,
            Cmd::Strip => self.pinned(RIBBON),
            Cmd::Info => self.info,
            Cmd::Full => self.full.is_some(),
            Cmd::CropTool => self.arm,
            Cmd::ByFolder => self.sort == Sort::Folder,
            Cmd::ByDate => self.sort == Sort::Date,
            Cmd::ByName => self.sort == Sort::Name,
            Cmd::ByRandom => self.sort == Sort::Random,
            _ => false,
        }
    }

    /// Would do nothing right now: shown dimmed.
    fn asleep(&self, c: Cmd) -> bool {
        let h = self.doc.as_ref().map(|d| &d.hist);
        match c {
            Cmd::Undo => self.binned.is_none() && h.is_none_or(|h| h.undo.is_empty()),
            Cmd::TurnRight | Cmd::Mirror | Cmd::Flip | Cmd::CropTool | Cmd::Filters | Cmd::Auto | Cmd::SaveAs => h.is_none() || self.on_video(),
            Cmd::Save => h.is_none() || self.on_video() && !self.playing || self.on_music(),
            Cmd::Copy | Cmd::Fit => h.is_none(),
            Cmd::CopyPath | Cmd::Explore | Cmd::Delete => self.target.is_none(),
            Cmd::Slides => self.files.len() < 2,
            Cmd::Prev | Cmd::Next => self.files.len() < 2 && self.target.is_some() || self.files.is_empty(),
            Cmd::Compare => h.is_none_or(|h| h.now.adj == Adjust::default()),
            _ => false,
        }
    }

    // ------------------------------------------------------------ commands

    fn run(&mut self, c: Cmd) {
        if c != Cmd::Delete {
            self.delete_ready = None;
        }
        #[rustfmt::skip]
        let edits = matches!(c, Cmd::CropTool | Cmd::SelectAll | Cmd::Filters | Cmd::Preset(_) | Cmd::Auto | Cmd::Lift | Cmd::Save | Cmd::SaveAs);
        if edits && !(self.playing && c == Cmd::Save && !self.on_music()) && self.on_video() && self.locked() {
            return;
        }
        let mid = self.area().mid();
        match c {
            Cmd::Open => self.todo.push(Todo::Open),
            Cmd::Paste if self.stay() => {}
            Cmd::Paste => match shell::paste(self.hwnd) {
                Some(shell::Pasted::File(p)) => self.open(&p),
                Some(shell::Pasted::Image(i)) => {
                    let i = Arc::new(i);
                    let doc = Doc {
                        path: None,
                        src: i.clone(),
                        cur: i,
                        exif: None,
                        bytes: 0,
                        modified: None,
                        hist: History::default(),
                        stats: None,
                        stamp: next_stamp(),
                        frames: vec![],
                        frame: 0,
                        song: vec![],
                    };
                    self.keep_edits();
                    self.target = None;
                    self.show(doc, History::default());
                    self.say("Pasted. Drag to crop, Ctrl+S saves to Pictures\\LeoView");
                }
                None => self.say("No picture on the clipboard"),
            },
            Cmd::Prev => self.go(-1),
            Cmd::Next => self.go(1),
            Cmd::First => self.jump(0),
            Cmd::Last => self.jump(self.files.len().saturating_sub(1)),
            Cmd::Fit => self.toggle_fit(mid),
            Cmd::ZoomIn => self.zoom_by(1., mid),
            Cmd::ZoomOut => self.zoom_by(-1., mid),
            Cmd::TurnRight => self.op(Op::Turn(6)),
            Cmd::TurnLeft => self.op(Op::Turn(8)),
            Cmd::Mirror => self.op(Op::Turn(2)),
            Cmd::Flip => self.op(Op::Turn(4)),
            Cmd::CropTool => {
                self.arm = self.doc.is_some();
                self.say("Drag to select");
            }
            Cmd::SelectAll => {
                if self.doc.is_some() {
                    let (w, h) = self.size();
                    self.sel = Some([0., 0., w, h]);
                    self.menu = None;
                    self.say("Pull the edges in, then Enter to crop");
                }
            }
            Cmd::Crop => {
                if let Some(r) = self.sel_r() {
                    self.op(Op::Crop(r));
                    self.clear_sel();
                    self.say(&format!("{} × {}.  Ctrl+S saves a copy, Ctrl+Z undoes", r.w, r.h));
                }
            }
            Cmd::Pixelate => {
                if let Some(r) = self.sel_r() {
                    self.op(Op::Pixelate(r));
                    self.clear_sel();
                }
            }
            Cmd::ZoomSel => {
                if let Some(s) = self.sel {
                    let a = self.area();
                    let z = (a.w as f64 / (s[2] - s[0])).min(a.h as f64 / (s[3] - s[1])).min(32.);
                    self.clear_sel();
                    self.glide_view([z, (s[0] + s[2]) / 2., (s[1] + s[3]) / 2.], false);
                }
            }
            Cmd::Unselect => self.clear_sel(),
            Cmd::Copy | Cmd::Save if self.player.as_ref().is_some_and(|v| v.ready() && !v.music()) => match self.player.as_ref().unwrap().grab() {
                Ok(i) if c == Cmd::Save => self.save_frame(i),
                Ok(i) => {
                    let ok = shell::copy_image(self.hwnd, &i, None);
                    self.say(if ok { "Frame copied" } else { "The clipboard is busy, try again" });
                }
                Err(_) => self.say("This frame can't be read"),
            },
            Cmd::Save if self.playing => {} // no frame yet
            Cmd::Copy => {
                let sel = self.sel_r();
                let Some(d) = &mut self.doc else { return };
                let file = d.path.as_deref().filter(|_| sel.is_none() && d.hist.now == Edit::default());
                let ok = shell::copy_image(self.hwnd, &img::bake(&d.cur, &d.hist.now.adj, sel), file);
                if sel.is_some() {
                    self.clear_sel();
                } else if ok {
                    d.hist.safe = Some(d.hist.now.clone());
                }
                self.say(if !ok { "The clipboard is busy, try again" } else if sel.is_some() { "Clip copied" } else { "Picture copied" });
            }
            Cmd::CopyPath => {
                if let Some(p) = &self.target {
                    let ok = shell::copy_text(self.hwnd, &p.display().to_string());
                    self.say(if ok { "File path copied" } else { "The clipboard is busy, try again" });
                }
            }
            Cmd::Save => self.save(None),
            Cmd::SaveAs => {
                if let Some(d) = &self.doc {
                    let p = d.path.clone().unwrap_or_else(|| pictures_dir().join("clipboard.png"));
                    let ext = img::save_ext(&ext_of(&p), d.cur.alpha);
                    let stem = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                    self.todo.push(Todo::SaveAs(p.with_file_name(format!("{stem}_{}.{ext}", if self.sel.is_some() { "crop" } else { "edit" }))));
                }
            }
            Cmd::Undo if self.binned.is_some() => self.todo.extend(self.binned.as_ref().map(|b| Todo::Restore(b.0.clone()))),
            Cmd::Undo => self.step_history(true),
            Cmd::Redo => self.step_history(false),
            Cmd::Filters => {
                self.filters = !self.filters;
                self.relayout();
            }
            Cmd::Preset(i) => {
                let a = if i == 1 { self.doc.as_mut().map(|d| img::auto(&d.stats())) } else { Some(PRESETS[i].1) };
                if let Some(a) = a {
                    self.look(a);
                    self.say_for(PRESETS[i].0, 900);
                }
            }
            Cmd::Auto => {
                let Some(d) = &mut self.doc else { return };
                let a = img::auto(&d.stats());
                let on = d.hist.now.adj != a;
                self.look(if on { a } else { Adjust::default() });
                self.say_for(if on { "Auto fix on" } else { "Auto fix off" }, 900);
            }
            Cmd::Lift => self.change(|e| {
                let on = e.adj.s[4] != 0.5;
                (e.adj.s[4], e.adj.s[5]) = if on { (0.5, -0.35) } else { (0., 0.) };
            }),
            Cmd::Compare => {}
            Cmd::Strip => {
                self.bars[RIBBON] = !self.pinned(RIBBON) as usize;
                self.relayout();
                self.say_for(if self.pinned(RIBBON) { "The ribbon stays" } else { "The ribbon comes when the mouse is near" }, 1200);
            }
            Cmd::Bars => {
                self.menu = Some(Menu { at: self.mouse, items: BARS });
                self.raise(true); // so every choice shows its effect at once
            }
            Cmd::Bar(i) => {
                self.bars[i] = (self.bars[i] + 1) % CHOICES[i].len();
                self.relayout();
            }
            Cmd::Import => self.todo.push(Todo::Import),
            Cmd::Export => self.todo.push(Todo::Export),
            Cmd::Play => {
                if let Some(v) = &mut self.player {
                    v.toggle();
                    player::keep_awake(!v.paused(), !v.music());
                } else if let Some(p) = self.video().map(Path::to_path_buf).filter(|_| !self.playing) {
                    self.start(p);
                }
            }
            Cmd::Seek(by) => {
                if let Some(v) = &mut self.player {
                    v.seek(v.at() + by as f64);
                    let t = format!("{} / {}", clock(v.at()), clock(v.length()));
                    self.say_for(&t, 900);
                }
            }
            Cmd::Volume(by) => {
                (self.volume, self.mute) = ((self.volume + by).clamp(0, 100), false);
                self.sound();
                self.say_for(&format!("Volume {}%", self.volume), 900);
            }
            Cmd::Mute => {
                self.mute = !self.mute;
                self.sound();
                self.say_for(if self.mute { "Muted" } else { "Sound on" }, 900);
            }
            Cmd::Speed(by) => {
                // The button goes round; the keys stop at the ends.
                let next = if by > 0 { SPEEDS.iter().find(|v| **v > self.speed) } else { SPEEDS.iter().rev().find(|v| **v < self.speed) };
                let end = if self.over == Hit::Deck(4) { SPEEDS[0] } else { self.speed };
                self.rate(next.copied().unwrap_or(end));
                self.say_for(&format!("Speed {}×", self.speed), 900);
            }
            Cmd::Step(on) => {
                if let Some(v) = self.player.as_mut().filter(|v| !v.music()) {
                    v.step(on);
                    player::keep_awake(false, false);
                }
            }
            Cmd::Repeat => {
                self.repeat = !self.repeat;
                if let Some(v) = &self.player {
                    v.repeat(self.repeat);
                }
                self.say_for(if self.repeat { "Repeats until you stop it" } else { "Plays once" }, 1200);
            }
            Cmd::Info => self.info = !self.info,
            Cmd::Backdrop => {
                self.backdrop = (self.backdrop + 1) % BACKDROPS.len();
                self.say_for(BACKDROPS[self.backdrop].0, 900);
            }
            Cmd::Lock => {
                self.lock = !self.lock;
                self.say(if self.lock { "Zoom and place stay put between pictures" } else { "Every picture opens fitted" });
            }
            Cmd::Explore => {
                if let Some(p) = &self.target {
                    shell::show_in_explorer(p);
                }
            }
            Cmd::Delete => {
                let Some(p) = self.target.clone().filter(|_| self.shown() || self.error.is_some()) else { return };
                if self.bars[DEL] == 0 || self.delete_ready.as_ref() == Some(&p) {
                    self.delete_ready = None;
                    self.todo.push(Todo::Delete(p, false));
                } else {
                    self.say_for(&format!("Press Del again to move {} to the Recycle Bin", self.name()), 3000);
                    self.delete_ready = Some(p);
                }
            }
            Cmd::Erase => {
                let p = self.target.clone().filter(|_| self.shown() || self.error.is_some());
                self.todo.extend(p.map(|p| Todo::Delete(p, true)));
            }
            Cmd::ByFolder => self.resort(Sort::Folder),
            Cmd::ByDate => self.resort(Sort::Date),
            Cmd::ByName => self.resort(Sort::Name),
            Cmd::ByRandom => self.resort(Sort::Random),
            Cmd::Slides if self.files.len() < 2 => self.say("A slideshow needs more than one picture in the folder"),
            Cmd::Slides => {
                self.slides = true;
                if self.full.is_none() {
                    self.todo.push(Todo::Full);
                }
                player::keep_awake(true, true);
                self.next_slide();
                self.say("Slideshow. Any key stops it, arrows go on by hand");
            }
            Cmd::Full => self.todo.push(Todo::Full),
            Cmd::Help => (self.help, self.help_y) = (!self.help, 0),
            Cmd::Reload => self.reload(),
            Cmd::Escape => {
                if self.help {
                    self.help = false;
                } else if self.playing && self.menu.is_none() {
                    // Full screen first: the video plays on in the window.
                    if self.full.is_some() { self.todo.push(Todo::Full) } else { self.stop() }
                } else if self.sel.is_some() || self.menu.is_some() || self.arm || self.drag != Drag::None {
                    self.clear_sel();
                } else if self.filters {
                    self.filters = false;
                    self.relayout();
                } else if self.full.is_some() {
                    self.todo.push(Todo::Full);
                } else {
                    self.leave();
                }
            }
            Cmd::Close => self.leave(),
        }
        self.play();
        self.dirty = true;
    }

    fn relayout(&mut self) {
        if self.fit {
            self.refit();
        } else {
            self.clamp();
        }
        self.dirty = true;
    }

    // ------------------------------------------------------------ videos and music

    fn start(&mut self, p: PathBuf) {
        self.clear_sel();
        self.glide = None;
        if std::mem::take(&mut self.filters) {
            self.relayout();
        }
        self.playing = true;
        self.play_id += 1;
        trace("video asked");
        let music = shell::is_music(&p);
        player::open(p, music, self.play_id, self.loudness(), &WINDOW, WM_VIDEO);
        player::keep_awake(true, !music);
    }

    fn stop(&mut self) {
        if std::mem::take(&mut self.playing) {
            if let (Some(v), Some(p)) = (self.player.take().filter(|v| v.ready()), &self.target) {
                let (at, len) = (v.at(), v.length());
                // A song starts over; an audiobook goes on.
                if at > 10. && at < len - 10. && (!v.music() || len > 1200.) { self.left_at.insert(p.clone(), at) } else { self.left_at.remove(p) };
            }
            self.play_id += 1;
            player::keep_awake(false, false);
            self.dirty = true;
        }
    }

    fn paused(&self) -> bool {
        self.player.as_ref().is_some_and(|v| v.paused())
    }

    fn loudness(&self) -> f64 {
        if self.mute { 0. } else { self.volume as f64 / 100. }
    }
    fn sound(&self) {
        if let Some(v) = &self.player {
            v.sound(self.loudness());
        }
    }

    fn rate(&mut self, v: f64) {
        let v = (v.clamp(SPEEDS[0], SPEEDS[SPEEDS.len() - 1]) * 20.).round() / 20.;
        if v != std::mem::replace(&mut self.speed, v) {
            if let Some(p) = &self.player {
                p.speed(v);
            }
            self.dirty = true;
        }
    }

    fn video_said(&mut self) {
        let opened = std::mem::take(&mut *player::OPENED.lock().unwrap());
        if let Some((_, v)) = opened.into_iter().find(|o| o.0 == self.play_id && self.playing) {
            v.sound(self.loudness());
            v.speed(self.speed);
            v.repeat(self.repeat);
            self.player = Some(v);
        }
        let said = std::mem::take(&mut *player::SAID.lock().unwrap());
        let blind = self.player.as_ref().is_some_and(|v| v.blind()).then_some((self.play_id, Said::Failed));
        for (_, s) in said.into_iter().chain(blind).filter(|s| s.0 == self.play_id).collect::<Vec<_>>() {
            match s {
                _ if !self.playing => {}
                Said::News => {}
                Said::Seeked => self.player.iter_mut().for_each(|v| v.seeked()),
                Said::Ended => {
                    let music = self.music();
                    self.stop();
                    self.refresh();
                    let next = self.files.get(self.idx + 1).map(|e| e.path.clone()).filter(|p| music && shell::is_music(p));
                    if let Some(p) = next {
                        self.jump(self.idx + 1);
                        self.start(p);
                    }
                }
                Said::Failed => {
                    let began = self.player.as_ref().is_some_and(|v| v.ready());
                    self.stop();
                    self.target.as_ref().map(|p| self.left_at.remove(p)); // not back to the broken spot
                    if began {
                        self.say_for("It broke off here. Space starts it again", 4000);
                    } else if let Some(p) = self.target.clone().filter(|_| self.speed != 1.) {
                        // Now and then Windows refuses the speed, not the file (MF_E_UNSUPPORTED_RATE).
                        trace(&format!("again at 1x, not {}x", self.speed));
                        self.speed = 1.;
                        self.start(p);
                    } else if let Some(p) = &self.target {
                        trace("video opened elsewhere");
                        let music = shell::is_music(p);
                        let why = if music { "Windows can't play this kind of music" } else { "Windows has no decoder for this video" };
                        match shell::open_elsewhere(p) {
                            Some(who) => self.say_for(&format!("{why}, opening {who}"), 5000),
                            None if music => self.say_for(why, 5000),
                            None => self.say_for(&format!("{why}. The HEVC or AV1 extension from the Microsoft Store adds one"), 8000),
                        }
                    }
                }
            }
        }
        self.dirty = true;
    }

    fn save_frame(&mut self, i: Img) {
        let Some(p) = self.target.clone() else { return };
        self.saves.retain(|t| !t.is_finished());
        self.saves.push(std::thread::spawn(move || {
            let (dir, stem) = (p.parent().unwrap_or(Path::new("")), p.file_stem().unwrap_or_default().to_string_lossy());
            let result = img::encode(&i, "png", None).and_then(|d| img::save_tagged(dir, &stem, "frame", "png", &d).map_err(|e| e.to_string()));
            SAVED.lock().unwrap().push(Saved { result, edit: None, to: None, clip: None });
            shell::post(&WINDOW, WM_SAVED);
        }));
        self.say_for("Saving...", 60_000);
    }

    /// Where the running video is drawn; None until its first frame is there.
    fn screen(&self) -> Option<Rc> {
        self.player.as_ref().filter(|v| v.ready() && !v.music()).map(|v| player::fit(v.size().1, self.area()))
    }

    /// The video controls: their panel, the places of `DECK`, `TIME` and `SOUND` (empty when there is no room), the two clocks.
    fn deck(&self) -> (Rc, [Rc; 8], [Rc; 2]) {
        let (t, gap, b) = (self.tools_layout().0, self.px(8), self.px(40));
        let w = (self.c.w - self.px(24)).min(self.px(1100));
        let r = rc((self.c.w - w) / 2, t.y, w, t.h);
        let roomy = w >= self.px(560);
        let (mut x, mut end) = (r.x + self.px(6), r.x + r.w - self.px(6));
        let y = r.y + (r.h - b) / 2;
        let mut left = |w: i32| (x, x += w).0;
        let mut right = |w: i32| (end -= w, end).1;
        let (extra, line) = (if roomy { b } else { 0 }, self.px(4));
        let (prev, play, next) = (left(extra), left(b), left(extra));
        let now = left(self.px(58));
        let (full, speed) = (right(b), right(self.px(50)));
        let sound = if roomy { right(self.px(86)) } else { 0 };
        let mute = right(b);
        let all = right(if roomy { self.px(58) } else { 0 });
        let (from, to) = (left(0) + gap, right(0) - gap);
        let mid = r.y + (r.h - line) / 2;
        let places = [
            rc(prev, y, extra, b),
            rc(play, y, b, b),
            rc(next, y, extra, b),
            rc(mute, y, b, b),
            rc(speed, y, self.px(50), b),
            rc(full, y, b, b),
            rc(from, mid, (to - from).max(1), line),
            rc(sound + self.px(4), mid, if roomy { self.px(70) } else { 0 }, line),
        ];
        (r, places, [rc(now, r.y, self.px(58), r.h), rc(all, r.y, if roomy { self.px(58) } else { 0 }, r.h)])
    }

    /// The speed ruler: centred above the controls of a video. Empty when there is no room.
    fn ruler(&self) -> Rc {
        let (r, w, h) = (self.deck().0, self.px(280), self.px(48));
        if self.player.as_ref().is_none_or(|v| v.music()) || r.w < w || r.y < h + self.px(80) {
            return Rc::default();
        }
        rc((self.c.w - w) / 2, r.y - self.px(8) - h, w, h)
    }
    /// The volume at the right edge: its panel and its line.
    fn louder(&self) -> (Rc, Rc) {
        let room = self.deck().0.y - self.px(32);
        let (w, h) = (self.px(44), room.min(self.px(230)));
        if self.player.is_none() || h < self.px(100) || self.c.w < self.px(200) {
            return Default::default();
        }
        let r = rc(self.c.w - w - self.px(12), self.px(16) + (room - h) / 2, w, h);
        (r, rc(r.x + (w - self.px(4)) / 2, r.y + self.px(38), self.px(4), h - self.px(56)))
    }
    /// The side buttons, left and right. Empty when there is no room.
    fn sides(&self) -> [Rc; 2] {
        let (room, k) = (self.deck().0.y - self.px(32), self.px(60));
        if self.player.is_none() || room < k + self.px(20) || self.c.w < self.px(400) {
            return Default::default();
        }
        // Right of the right one the volume line has its place.
        let (y, edge) = (self.px(16) + (room - k) / 2, self.px(72));
        [rc(edge, y, k, k), rc(self.c.w - edge - k, y, k, k)]
    }
    /// The ruler comes with the speed number and leaves shortly after the mouse did: time enough to walk over to it.
    fn reach_rate(&mut self, near: bool) {
        if near != std::mem::replace(&mut self.near_rate, near) {
            if near {
                self.show_part(RULER, true);
            } else {
                unsafe { SetTimer(Some(self.hwnd), T_RULER, 400, None) };
            }
        }
    }
    fn show_part(&mut self, part: usize, on: bool) {
        if on != std::mem::replace(&mut self.parts[part].0, on) {
            self.last_tick = Instant::now();
            self.dirty = true;
            shell::post(&WINDOW, WM_NULL); // the main loop draws the fade
        }
    }

    /// The time or volume line follows the mouse.
    fn deck_to(&mut self, i: usize, p: (i32, i32)) {
        let r = if i == LOUD { self.louder().1 } else { self.deck().1[i] };
        let v = if i == LOUD { (r.y + r.h - p.1) as f64 / r.h.max(1) as f64 } else { (p.0 - r.x) as f64 / r.w.max(1) as f64 }.clamp(0., 1.);
        if i != TIME {
            (self.volume, self.mute) = ((v * 100.).round() as i32, false);
            self.sound();
        } else if let Some(p) = &mut self.player {
            p.seek(v * p.length());
        }
        self.dirty = true;
    }

    fn paint_deck(&mut self) {
        let (r, place, [now, all]) = self.deck();
        let Some(v) = &self.player else { return };
        let (at, len, paused) = (v.at(), v.length(), v.paused());
        self.c.panel(r, 12. * self.s);
        let on = if let Drag::Deck(i) = self.drag { Hit::Deck(i) } else { self.over };
        for (i, b) in place[..6].iter().enumerate().filter(|b| b.1.w > 0) {
            let lit = on == Hit::Deck(i);
            if lit {
                self.c.round(b.grow(-self.px(2)), 8. * self.s, HOVER, 1., 0.);
            }
            match i {
                0 => self.icon(Ic::Prev, *b, TEXT, GOLD),
                2 => self.icon(Ic::Next, *b, TEXT, GOLD),
                5 => self.icon(Ic::Full, *b, if self.full.is_some() { GOLD } else { TEXT }, GOLD),
                4 => self.c.text(&format!("{}×", self.speed), *b, Font::Small, if self.speed == 1. { TEXT } else { GOLD }, 1),
                1 => self.c.text(if paused { "\u{E768}" } else { "\u{E769}" }, *b, Font::Glyph, GOLD, 1),
                _ => {
                    let quiet = self.mute || self.volume == 0;
                    self.c.text(if quiet { "\u{E74F}" } else { "\u{E767}" }, *b, Font::Glyph, if quiet { MUTED } else { TEXT }, 1);
                }
            }
        }
        self.c.text(&clock(at), now, Font::Small, TEXT, 1);
        self.c.text(&clock(len), all, Font::Small, MUTED, 1);
        let loud = self.loudness();
        for (i, part) in [(TIME, if len > 0. { at / len } else { 0. }), (SOUND, loud)] {
            let b = place[i];
            if b.w == 0 {
                continue;
            }
            let (h, full) = (b.h as f32, (b.w as f64 * part.clamp(0., 1.)).round() as i32);
            self.c.round(b, h, 0xFFFFFF, 0.2, 0.);
            self.c.round(rc(b.x, b.y, full, b.h), h, GOLD, 1., 0.);
            let k = self.px(if on == Hit::Deck(i) { 14 } else { 10 });
            self.c.round(rc(b.x + full - k / 2, b.y + (b.h - k) / 2, k, k), k as f32, GOLD, 1., 0.);
        }
        let Hit::Deck(i @ 0..=SOUND) = on else { return };
        let (tip, x) = if i == TIME {
            let b = place[TIME];
            let x = self.mouse.0.clamp(b.x, b.x + b.w);
            (clock((x - b.x) as f64 / b.w as f64 * len), x)
        } else if i == SOUND {
            (format!("{}%", (loud * 100.).round()), place[SOUND].mid().0)
        } else {
            (DECK[i].1.to_string(), place[i].mid().0)
        };
        // Over the ruler, not on it.
        let ruler = self.ruler();
        let above = self.parts[RULER].0 && (x - ruler.mid().0).abs() < ruler.w / 2 + self.px(60);
        self.tip(&tip, x, if above { ruler.y } else { r.y });
    }

    /// Draws a part that fades, over what is there already.
    fn paint_part(&mut self, part: usize, r: Rc, draw: impl FnOnce(&mut Self)) {
        let seen = self.parts[part].1;
        if seen == 0. || r.w == 0 {
            return;
        }
        let under = (seen < 1.).then(|| self.c.rows(r).to_vec());
        draw(self);
        if let Some(u) = under {
            let a = 256 - (seen * 256.) as u32;
            self.c.rows(r).iter_mut().zip(u).for_each(|(p, u)| *p = mix(*p, u, a));
        }
    }

    fn paint_side(&mut self, i: usize, r: Rc) {
        self.c.panel(r, r.w as f32);
        if self.over == Hit::Deck(BACK + i) {
            self.c.round(r.grow(-self.px(2)), r.w as f32, HOVER, 1., 0.);
        }
        self.c.text(["\u{E76B}", "\u{E76C}"][i], rc(r.x, r.y + self.px(8), r.w, self.px(24)), Font::Glyph, GOLD, 1);
        self.c.text("10 s", rc(r.x, r.y + self.px(32), r.w, self.px(18)), Font::Small, TEXT, 1);
    }

    fn paint_ruler(&mut self, r: Rc) {
        let lit = self.over == Hit::Deck(RATE) || matches!(self.drag, Drag::Rate { .. });
        self.c.panel(r, 12. * self.s);
        let (mid, step, half) = (r.x + r.w / 2, self.px(10), r.w / 2 - self.px(10));
        let (thin, foot) = (self.px(1).max(1), r.y + r.h - self.px(8));
        let now = (self.speed * 20.).round() as i32;
        for n in (SPEEDS[0] * 20.) as i32..=(SPEEDS[SPEEDS.len() - 1] * 20.) as i32 {
            let off = (n - now) * step;
            if off.abs() <= half {
                let h = self.px(if n % 10 == 0 { 14 } else if n % 5 == 0 { 10 } else { 5 });
                let a = (1. - off.abs() as f32 / half as f32) * if lit { 0.9 } else { 0.6 };
                self.c.fill(rc(mid + off, foot - h, thin, h), if n == 20 { GOLD } else { 0xFFFFFF }, a);
            }
        }
        self.c.round(rc(mid - self.px(1), foot - self.px(16), self.px(3), self.px(18)), 2. * self.s, GOLD, 1., 0.);
        let (t, ink) = (format!("{}×", self.speed), if self.speed == 1. { TEXT } else { GOLD });
        self.c.text(&t, rc(r.x, r.y + self.px(3), r.w, self.px(20)), Font::Small, ink, 1);
    }

    fn paint_loud(&mut self) {
        let ((r, b), v) = (self.louder(), self.loudness());
        self.c.panel(r, 12. * self.s);
        self.c.text(&format!("{}", (v * 100.).round()), rc(r.x, r.y + self.px(6), r.w, self.px(22)), Font::Small, if v == 0. { MUTED } else { TEXT }, 1);
        let (rad, full) = (b.w as f32, (b.h as f64 * v).round() as i32);
        let k = self.px(if self.over == Hit::Deck(LOUD) || self.drag == Drag::Deck(LOUD) { 16 } else { 12 });
        self.c.round(b, rad, 0xFFFFFF, 0.2, 0.);
        self.c.round(rc(b.x, b.y + b.h - full, b.w, full), rad, GOLD, 1., 0.);
        self.c.round(rc(b.x + (b.w - k) / 2, b.y + b.h - full - k / 2, k, k), k as f32, GOLD, 1., 0.);
    }

    fn deleted(&mut self, p: &Path, forever: bool) {
        let name = self.name();
        self.keep_edits();
        let hist = self.kept.remove(p).unwrap_or_default();
        self.binned = (!forever).then(|| (p.to_path_buf(), hist));
        self.files.retain(|e| e.path != p);
        self.doc = None;
        self.target = None;
        self.error = None;
        self.dir_time = modified(&self.dir);
        if !self.files.is_empty() {
            self.jump(self.idx.min(self.files.len() - 1));
        }
        self.retitle();
        if forever { self.say(&format!("{name} is deleted")) } else { self.say_for(&format!("{name} is in the Recycle Bin. Ctrl+Z brings it back"), 4000) }
    }

    fn restored(&mut self, ok: bool) {
        let Some((p, hist)) = self.binned.take() else { return };
        if !ok {
            return self.say(&format!("{} can't be brought back from here. Look in the Recycle Bin", p.file_name().unwrap_or_default().display()));
        }
        self.keep_edits();
        self.kept.insert(p.clone(), hist);
        self.dir = p.parent().map(Path::to_path_buf).unwrap_or_default();
        self.aim(p);
        self.scan();
        self.say(&format!("{} is back", self.target.as_ref().unwrap().file_name().unwrap_or_default().display()));
    }

    fn key(&mut self, vk: VIRTUAL_KEY, repeat: bool) -> bool {
        let down = |k: VIRTUAL_KEY| unsafe { GetKeyState(k.0 as i32) } < 0;
        let (ctrl, shift) = (down(VK_CONTROL), down(VK_SHIFT));
        let ch = if (0x30..=0x5A).contains(&vk.0) { vk.0 as u8 as char } else { '\0' };
        let sel = self.sel.is_some();
        // Arrows walk on in a slideshow; every other key only stops it.
        if self.slides && !matches!(vk, VK_LEFT | VK_RIGHT | VK_PRIOR | VK_NEXT | VK_SHIFT | VK_CONTROL | VK_MENU) {
            self.end_slides();
            return true;
        }
        // Help and menus take the keys that move around in them; the picture behind stays as it is.
        if self.help {
            let rows = match vk {
                VK_UP => -1,
                VK_DOWN => 1,
                VK_PRIOR => -10,
                VK_NEXT | VK_SPACE => 10,
                VK_HOME => -1000,
                VK_END => 1000,
                _ => 0,
            };
            if rows != 0 {
                self.help_y += rows * self.px(26); // paint_help keeps it in range
                self.dirty = true;
                return true;
            }
        }
        if let Some(items) = self.menu.as_ref().map(|m| m.items).filter(|m| *m != SEL_MENU) {
            let n = items.len() as isize;
            let on = if let Hit::Item(i) = self.over { Some(i as isize) } else { None };
            let step = match vk {
                VK_UP => -1,
                VK_DOWN => 1,
                VK_RETURN | VK_SPACE => {
                    if let (Some(i), false) = (on, repeat) {
                        self.pick(i as usize);
                    }
                    return true;
                }
                _ => 0,
            };
            if step != 0 {
                let from = on.unwrap_or(if step > 0 { -1 } else { n });
                let to = (1..=n).map(|k| (from + step * k).rem_euclid(n) as usize).find(|&i| !self.asleep(items[i].0));
                self.over = to.map_or(self.over, Hit::Item);
                self.dirty = true;
                return true;
            }
        }
        if vk == VK_APPS {
            self.menu_by_key();
            return true;
        }
        let arrow = match vk {
            VK_LEFT => (-1., 0.),
            VK_RIGHT => (1., 0.),
            VK_UP => (0., -1.),
            VK_DOWN => (0., 1.),
            _ => (0., 0.),
        };
        if sel && !ctrl && arrow != (0., 0.) {
            self.nudge(arrow, shift);
            return true;
        }
        let film = |on: bool| match vk {
            VK_MEDIA_PLAY_PAUSE if on => Some(Cmd::Play),
            VK_MEDIA_PREV_TRACK if on => Some(Cmd::Prev),
            VK_MEDIA_NEXT_TRACK if on => Some(Cmd::Next),
            // Alone they go to the previous / next file, as on a picture.
            VK_LEFT | VK_RIGHT if on && (shift || ctrl) => Some(Cmd::Seek(arrow.0 as i32 * if !ctrl { 5 } else if !shift { 10 } else { 30 })),
            _ if ctrl || !on => None,
            VK_UP | VK_ADD | VK_OEM_PLUS => Some(Cmd::Volume(5)),
            VK_DOWN | VK_SUBTRACT | VK_OEM_MINUS => Some(Cmd::Volume(-5)),
            VK_HOME => Some(Cmd::Seek(i32::MIN)),
            VK_SPACE | VK_RETURN => Some(Cmd::Play),
            VK_M => Some(Cmd::Mute),
            VK_L => Some(Cmd::Repeat),
            VK_OEM_4 => Some(Cmd::Speed(-1)),
            VK_OEM_6 => Some(Cmd::Speed(1)),
            VK_OEM_COMMA => Some(Cmd::Step(false)),
            VK_OEM_PERIOD => Some(Cmd::Step(true)),
            _ => None,
        };
        let c = match (ctrl, shift, ch, vk) {
            _ if film(self.playing).is_some() => film(true).unwrap(),
            (true, false, 'O', _) => Cmd::Open,
            (true, false, 'V', _) => Cmd::Paste,
            (true, false, 'C', _) => Cmd::Copy,
            (true, true, 'C', _) => Cmd::CopyPath,
            (true, false, 'S', _) => Cmd::Save,
            (true, true, 'S', _) => Cmd::SaveAs,
            (true, false, 'Z', _) => Cmd::Undo,
            (true, true, 'Z', _) | (true, _, 'Y', _) => Cmd::Redo,
            (true, _, 'A', _) => Cmd::SelectAll,
            (true, _, 'R', _) => Cmd::Reload,
            (true, _, 'W', _) => Cmd::Close,
            (true, _, _, VK_UP) => Cmd::ZoomIn,
            (true, _, _, VK_DOWN) => Cmd::ZoomOut,
            (_, _, _, VK_ADD | VK_OEM_PLUS) => Cmd::ZoomIn,
            (_, _, _, VK_SUBTRACT | VK_OEM_MINUS) => Cmd::ZoomOut,
            (true, _, '0', _) if !self.playing => {
                self.glide_to(self.fit_zoom(), self.area().mid(), true);
                return true;
            }
            (true, _, '1', _) if !self.playing => {
                self.glide_to(1., self.area().mid(), false);
                return true;
            }
            (true, ..) => return false,
            (_, _, 'P', _) if sel => Cmd::Pixelate,
            (_, _, 'Z', _) if sel => Cmd::ZoomSel,
            (_, _, _, VK_RETURN) if sel => Cmd::Crop,
            (_, _, _, VK_RETURN | VK_SPACE) if self.video().is_some() => Cmd::Play,
            (_, _, _, VK_RETURN) => {
                self.glide_to(self.fit_zoom(), self.area().mid(), true);
                return true;
            }
            (_, _, 'O', _) => {
                self.compare = true;
                self.dirty = true;
                return true;
            }
            (_, _, 'C', _) => Cmd::CropTool,
            (_, _, 'R', _) | (_, _, _, VK_DOWN) => Cmd::TurnRight,
            (_, _, _, VK_UP) => Cmd::TurnLeft,
            (_, _, 'H', _) => Cmd::Mirror,
            (_, _, 'V', _) => Cmd::Flip,
            (_, _, 'E', _) => Cmd::Filters,
            (_, _, 'A', _) | (_, _, _, VK_F5) => Cmd::Auto,
            (_, _, _, VK_F6) => Cmd::Lift,
            (_, _, 'T', _) => Cmd::Strip,
            (_, _, 'I', _) | (_, _, _, VK_F2) => Cmd::Info,
            (_, _, 'S', _) => Cmd::Slides,
            (_, _, 'B', _) => Cmd::Backdrop,
            (_, _, 'L', _) => Cmd::Lock,
            (_, _, 'W', _) => Cmd::Explore,
            (_, _, 'N', _) => Cmd::ByName,
            (_, _, 'M', _) => Cmd::ByDate,
            (_, _, 'F', _) | (_, _, _, VK_F11) => Cmd::Full,
            (_, _, d @ '0'..='9', _) => Cmd::Preset(d as usize - '0' as usize),
            (_, _, _, VK_LEFT | VK_PRIOR | VK_BACK) => Cmd::Prev,
            (_, _, _, VK_RIGHT | VK_NEXT) => Cmd::Next,
            (_, _, _, VK_HOME) => Cmd::First,
            (_, _, _, VK_END) => Cmd::Last,
            (_, _, _, VK_SPACE) => Cmd::Fit,
            (_, true, _, VK_DELETE) => Cmd::Erase,
            (_, _, _, VK_DELETE) => Cmd::Delete,
            (_, _, _, VK_F1 | VK_OEM_2) => Cmd::Help,
            (_, _, _, VK_ESCAPE) => Cmd::Escape,
            _ => return false,
        };
        // Held keys: keep walking and zooming, but wait for each picture, and never repeat anything else.
        let walk = matches!(c, Cmd::Prev | Cmd::Next);
        if repeat && !(matches!(c, Cmd::ZoomIn | Cmd::ZoomOut | Cmd::Seek(_) | Cmd::Volume(_) | Cmd::Step(_)) || walk && (self.shown() || self.error.is_some())) {
            return true;
        }
        if repeat && walk && self.playing {
            self.stop(); // leafing: no player for each video on the way
            player::rest();
        }
        self.run(c);
        true
    }

    /// Arrow keys on a selection: one screen pixel, or one picture pixel when zoomed in.
    fn nudge(&mut self, (x, y): (f64, f64), resize: bool) {
        let (Some(s), (w, h)) = (self.sel, self.size()) else { return };
        let k = (1. / self.zoom).round().max(1.);
        self.sel = Some(if resize {
            let to = ((s[2] + x * k).max(s[0] + 1.), (s[3] + y * k).max(s[1] + 1.));
            pull(s, if x != 0. { 4 } else { 8 }, to, RATIOS[self.ratio].1, (w, h))
        } else {
            shift_by(s, (x * k, y * k), (w, h))
        });
        self.dirty = true;
    }

    // ------------------------------------------------------------ overlay layout (shared by paint and mouse)

    /// Room between toolbar groups; narrow windows get less.
    fn tools_gap(&self) -> i32 {
        self.px(if self.c.w >= self.px(700) { 13 } else { 5 })
    }
    fn tools_layout(&self) -> (Rc, i32) {
        let (w, n, rest) = (self.c.w, TOOLS.len() as i32, self.px(12) + self.tools_gap() * gaps(TOOLS));
        let b = self.px(40).min((w - rest) / n).max(1);
        let len = b * n + rest;
        (rc((w - len) / 2, self.floor() - self.px(62), len, self.px(50)), b)
    }
    fn tool(&self, i: usize) -> Rc {
        let (r, b) = self.tools_layout();
        rc(r.x + self.px(6) + b * i as i32 + self.tools_gap() * gaps(&TOOLS[..=i]), r.y + (r.h - b) / 2, b, b)
    }
    fn filters_panel(&self) -> Rc {
        let h = self.filters_h();
        rc(0, self.c.h - h, self.c.w, h)
    }
    fn chip(&self, i: usize) -> Rc {
        let (p, n, gap) = (self.filters_panel(), PRESETS.len() as i32, self.px(8));
        let w = self.px(92).min((p.w - self.px(24)) / n - gap).max(8);
        rc((p.w - (w + gap) * n + gap) / 2 + (w + gap) * i as i32, p.y + self.px(10), w, self.px(58))
    }
    /// The track; the grab zone is taller.
    fn slider(&self, i: usize) -> Rc {
        let (p, n, gap) = (self.filters_panel(), SLIDERS.len() as i32, self.px(if self.c.w < self.px(1200) { 14 } else { 22 }));
        let w = self.px(150).min((p.w - self.px(24)) / n - gap).max(8);
        rc((p.w - (w + gap) * n + gap) / 2 + (w + gap) * i as i32, p.y + self.px(130), w, self.px(4))
    }
    /// Pinned: a band along the bottom. Floating: a panel above the toolbar, as wide as its thumbnails.
    fn strip_panel(&self) -> Rc {
        let h = self.px(88);
        if self.pinned(RIBBON) {
            return rc(0, self.floor(), self.c.w, h);
        }
        let below = if self.bars[TOOLBAR] == 3 { self.floor() - self.px(4) } else { self.tools_layout().0.y };
        let w = self.strip_count() * self.px(114) + self.px(8);
        rc((self.c.w - w) / 2, below - self.px(8) - h, w, h)
    }
    fn strip_count(&self) -> i32 {
        ((self.c.w - self.px(24)) / self.px(114)).max(1).min(self.files.len() as i32)
    }
    /// Thumbnails around the current file: (file index, box). Near the ends of the folder the row stays full.
    fn strip_items(&self) -> Vec<(usize, Rc)> {
        let (p, n, each) = (self.strip_panel(), self.strip_count(), self.px(114));
        let first = (self.idx as i32 - n / 2).min(self.files.len() as i32 - n).max(0);
        let (w, h) = (self.px(108), self.px(74));
        let x = (p.w - each * n + each - w) / 2 + p.x;
        (0..n).map(|k| ((first + k) as usize, rc(x + each * k, p.y + (p.h - h) / 2, w, h))).collect()
    }
    fn map_rect(&self) -> Option<Rc> {
        if !self.zoomed() || self.help {
            return None;
        }
        let ((w, h), a, m) = (self.size(), self.area(), self.px(14));
        let k = 192. / w.max(h);
        let (mw, mh) = (((w * k) as i32).max(1), ((h * k) as i32).max(1));
        (a.w > mw * 3 && a.h > mh * 2).then(|| rc(a.w - mw - m, a.h - mh - m, mw, mh))
    }
    fn menu_layout(&self) -> Option<(Rc, Vec<Rc>, Vec<Rc>)> {
        let m = self.menu.as_ref()?;
        let ratios = m.items == SEL_MENU;
        let (rows, pad, w) = (m.items.len() as i32 + ratios as i32, self.px(6), self.px(if ratios { 268 } else { 290 }));
        let n = if ratios { 0 } else { gaps(m.items) };
        let gap = self.px(if self.px(34) * rows + self.px(9) * n + pad * 2 <= self.c.h { 9 } else { 3 });
        let row = self.px(34).min((self.c.h - pad * 2 - gap * n) / rows).max(1); // squeezes to fit a short window
        let h = row * rows + gap * n + pad * 2;
        let x = if m.at.0 + w > self.c.w { m.at.0 - w } else { m.at.0 }.clamp(0, (self.c.w - w).max(0));
        let y = m.at.1.clamp(0, (self.c.h - h).max(0));
        let above = |i: usize| if ratios { 0 } else { gap * gaps(&m.items[..=i]) };
        let items = (0..m.items.len()).map(|i| rc(x + pad, y + pad + row * i as i32 + above(i), w - pad * 2, row)).collect();
        let n = RATIOS.len() as i32;
        let (cw, cy) = ((w - pad * 2) / n, y + h - pad - row);
        let chips = if ratios { (0..n).map(|i| rc(x + pad + cw * i, cy + self.px(3), cw, row - self.px(4))).collect() } else { vec![] };
        Some((rc(x, y, w, h), items, chips))
    }
    fn sel_rect(&self) -> Option<Rc> {
        let (s, d, (w, h)) = (self.sel?, self.dest(), self.size());
        let x = |v: f64| d.x + (v * d.w as f64 / w).round() as i32;
        let y = |v: f64| d.y + (v * d.h as f64 / h).round() as i32;
        Some(rc(x(s[0]), y(s[1]), x(s[2]) - x(s[0]), y(s[3]) - y(s[1])))
    }

    fn hit(&self, p: (i32, i32)) -> Hit {
        if let Some((r, items, chips)) = self.menu_layout() {
            if r.has(p) {
                let i = items.iter().position(|r| r.has(p)).map(Hit::Item);
                return i.or_else(|| chips.iter().position(|r| r.has(p)).map(Hit::Ratio)).unwrap_or(Hit::Dead);
            }
        }
        if self.parts[LOUDNESS].0 && self.louder().0.has(p) {
            return Hit::Deck(LOUD);
        }
        if let Some(i) = self.sides().iter().position(|r| self.parts[SIDES].0 && r.has(p)) {
            return Hit::Deck(BACK + i);
        }
        if self.parts[RULER].0 && self.ruler().has(p) {
            return Hit::Deck(RATE);
        }
        if self.player.is_some() && self.up(TOOLBAR) && self.deck().0.has(p) {
            let (r, b, _) = self.deck();
            let zone = |i: usize| if i < 6 || b[i].w == 0 { b[i] } else { rc(b[i].x - self.px(7), r.y, b[i].w + self.px(14), r.h) };
            return (0..8).find(|&i| zone(i).has(p)).map_or(Hit::Dead, Hit::Deck);
        }
        if self.player.is_none() && self.up(TOOLBAR) && self.tools_layout().0.has(p) {
            return (0..TOOLS.len()).find(|&i| self.tool(i).has(p)).map_or(Hit::Dead, Hit::Tool);
        }
        if self.filters && self.filters_panel().has(p) {
            let chip = (0..PRESETS.len()).find(|&i| rc(self.chip(i).x, self.chip(i).y, self.chip(i).w, self.px(78)).has(p));
            let slider = (0..SLIDERS.len()).find(|&i| {
                let r = self.slider(i);
                rc(r.x - self.px(8), r.y - self.px(28), r.w + self.px(16), self.px(48)).has(p)
            });
            return chip.map(Hit::Chip).or(slider.map(Hit::Slider)).unwrap_or(Hit::Dead);
        }
        if self.up(RIBBON) && self.strip_panel().has(p) {
            return self.strip_items().iter().find(|t| t.1.has(p)).map_or(Hit::Dead, |t| Hit::Thumb(t.0));
        }
        if self.map_rect().is_some_and(|r| r.has(p)) {
            return Hit::Map;
        }
        if let Some(r) = self.sel_rect() {
            let t = self.px(9);
            let (tx, ty) = (t.min(r.w / 3 + 2), t.min(r.h / 3 + 2));
            if rc(r.x - t, r.y - t, r.w + 2 * t, r.h + 2 * t).has(p) {
                let mut e = 0;
                e |= (p.0 < r.x + tx) as u8;
                e |= ((p.1 < r.y + ty) as u8) << 1;
                e |= ((p.0 >= r.x + r.w - tx) as u8) << 2;
                e |= ((p.1 >= r.y + r.h - ty) as u8) << 3;
                return if e == 0 { Hit::Inside } else { Hit::Edge(e) };
            }
        }
        Hit::Picture
    }

    // ------------------------------------------------------------ mouse

    fn press(&mut self, p: (i32, i32), ctrl: bool, right: bool, double: bool) {
        self.mouse = p;
        self.end_slides();
        if self.help {
            self.help = false;
            self.dirty = true;
            return;
        }
        let hit = self.hit(p);
        let img = self.to_img(p);
        self.drag = match hit {
            Hit::Slider(_) if self.locked() => Drag::Press(Hit::Dead),
            Hit::Tool(_) | Hit::Thumb(_) | Hit::Deck(_) if right => {
                self.run(Cmd::Bars);
                Drag::Press(Hit::Dead)
            }
            // The row moved under the mouse with the first click: the second one means the same picture.
            Hit::Thumb(_) if double => Drag::Press(Hit::Dead),
            Hit::Slider(i) if right || double => {
                self.change(|e| e.adj.s[i] = 0.);
                Drag::Press(Hit::Dead)
            }
            Hit::Slider(i) => {
                // One undo step for the whole drag.
                if let Some(d) = &mut self.doc {
                    d.hist.undo.push(d.hist.now.clone());
                    d.hist.redo.clear();
                    self.binned = None;
                }
                self.slide(i, p.0);
                Drag::Slider(i)
            }
            Hit::Deck(RATE) => Drag::Rate { from: p.0, start: self.speed, moved: false },
            Hit::Deck(i @ (TIME | SOUND | LOUD)) => {
                self.deck_to(i, p);
                Drag::Deck(i)
            }
            Hit::Map if !right => {
                self.glide = None;
                self.map_to(p);
                Drag::Map
            }
            Hit::Edge(edge) if !right => Drag::Edge { edge, start: self.sel.unwrap() },
            Hit::Inside if !right => Drag::Move { grab: img, start: self.sel.unwrap() },
            Hit::Picture | Hit::Edge(_) | Hit::Inside => {
                self.menu = None;
                if double && !right && self.playing {
                    self.run(Cmd::Play); // takes back the pause of the first click
                    self.run(Cmd::Full);
                    Drag::None
                } else if double && !right {
                    self.clear_sel();
                    self.toggle_fit(p);
                    Drag::None
                } else {
                    Drag::Maybe { from: p, select: self.video().is_none() && (right || ctrl || self.arm || !self.zoomed()), right }
                }
            }
            Hit::Tool(i) if TOOLS[i].0 == Cmd::Compare => {
                self.compare = true;
                Drag::Press(hit)
            }
            _ => Drag::Press(hit),
        };
        if !matches!(self.drag, Drag::Press(_)) && !matches!(hit, Hit::Slider(_)) {
            self.menu = None;
        }
        unsafe { SetCapture(self.hwnd) };
        self.dirty = true;
    }

    fn hover(&mut self, p: (i32, i32), shift: bool) {
        if p == self.mouse {
            return; // Windows repeats the last position now and then
        }
        self.mouse = p;
        self.wake_cursor();
        if self.drag != Drag::None {
            self.drag_to(p, shift);
            return;
        }
        // The bars show up near the bottom edge and leave when the cursor does.
        let (floor, mut top) = (self.floor(), self.floor() - if self.bars[ZONE] == 1 { self.c.h / 3 } else { self.px(48) });
        if self.tools && self.floats(TOOLBAR) {
            let ruler = self.ruler();
            top = top.min(if ruler.w > 0 && self.parts[RULER].0 { ruler.y } else { self.tools_layout().0.y } - self.px(24));
        }
        if self.tools && self.floats(RIBBON) {
            top = top.min(self.strip_panel().y - self.px(24));
        }
        let free = self.menu.is_none() && self.sel.is_none() && !self.blank();
        self.reveal(self.choosing() || free && (top..floor).contains(&p.1));
        let edge = self.louder().0;
        let free = free && self.bars[TOOLBAR] != 3;
        self.show_part(LOUDNESS, free && edge.w > 0 && p.0 >= edge.x - self.px(40) && p.1 < edge.y + edge.h + self.px(40));
        let ([l, r], reach) = (self.sides(), self.px(60));
        self.show_part(SIDES, free && l.w > 0 && p.1 < self.deck().0.y && !(l.x + l.w + reach..r.x - reach).contains(&p.0));
        let over = self.hit(p);
        self.reach_rate(matches!(over, Hit::Deck(RATE | 4)));
        self.dirty |= over != self.over || over == Hit::Deck(TIME);
        self.over = over;
    }

    /// Everything but the window's place: that belongs to this screen.
    fn import(&mut self, text: &str) {
        if !text.lines().any(|l| l.starts_with("bars=") || l.starts_with("backdrop=")) {
            return self.say("That is not a LeoView settings file");
        }
        let s = Settings::parse(text);
        (self.bars, self.info, self.backdrop, self.sort, self.flip, self.volume) = (s.bars, s.info, s.backdrop, s.sort, s.flip, s.volume);
        self.sound();
        self.scan();
        self.relayout();
        self.say("Settings imported");
    }

    /// The menu about the bars is open, so they stay up and show each choice.
    fn choosing(&self) -> bool {
        self.menu.as_ref().is_some_and(|m| m.items == BARS)
    }

    fn drag_to(&mut self, p: (i32, i32), shift: bool) {
        let (w, h) = self.size();
        let img = self.to_img(p);
        let ratio = if shift && self.ratio == 0 { Some(1.) } else { RATIOS[self.ratio].1 };
        match self.drag {
            Drag::Deck(i) => self.deck_to(i, p),
            // The ruler goes with the hand, so the numbers go the other way.
            Drag::Rate { from, start, moved } => {
                let by = p.0 - from;
                let moved = moved || by.abs() >= self.px(4);
                self.drag = Drag::Rate { from, start, moved };
                if moved {
                    self.rate(start - by as f64 / self.px(10) as f64 * 0.05);
                }
            }
            Drag::Maybe { from, select, .. } => {
                let far = self.px(4);
                if (p.0 - from.0).abs() < far && (p.1 - from.1).abs() < far {
                    return;
                }
                if self.doc.is_none() {
                    self.drag = Drag::None; // a drag is not a click, so it must not open the dialog
                    return;
                }
                self.glide = None;
                if select {
                    // Starting outside the picture is fine: the corner snaps to its edge.
                    let a = self.to_img(from);
                    self.drag = Drag::Select { anchor: (a.0.clamp(0., w), a.1.clamp(0., h)) };
                    self.raise(false);
                } else if self.zoomed() && !self.playing {
                    self.drag = Drag::Pan { last: from };
                } else {
                    self.drag = Drag::None; // nothing to move, and it was no click either
                    return;
                }
                return self.drag_to(p, shift);
            }
            Drag::Select { anchor } => self.sel = Some(stretch(anchor, img, ratio, (w, h))),
            Drag::Edge { edge, start } => self.sel = Some(pull(start, edge, img, ratio, (w, h))),
            Drag::Move { grab, start } => {
                self.sel = Some(shift_by(start, (img.0 - grab.0, img.1 - grab.1), (w, h)));
            }
            Drag::Pan { last } => {
                self.cx -= (p.0 - last.0) as f64 / self.zoom;
                self.cy -= (p.1 - last.1) as f64 / self.zoom;
                self.clamp();
                self.fit = false;
                self.drag = Drag::Pan { last: p };
            }
            Drag::Map => self.map_to(p),
            Drag::Slider(i) => self.slide(i, p.0),
            Drag::Press(_) | Drag::None => return,
        }
        self.dirty = true;
    }

    fn map_to(&mut self, p: (i32, i32)) {
        if let Some(r) = self.map_rect() {
            let (w, h) = self.size();
            self.cx = (p.0 - r.x) as f64 / r.w as f64 * w;
            self.cy = (p.1 - r.y) as f64 / r.h as f64 * h;
            self.clamp();
        }
    }

    fn slide(&mut self, i: usize, x: i32) {
        let r = self.slider(i);
        let v = ((x - r.x) as f32 / r.w as f32 * 2. - 1.).clamp(-1., 1.);
        self.set_slider(i, if v.abs() < 0.04 { 0. } else { v });
    }

    fn set_slider(&mut self, i: usize, v: f32) {
        if let Some(d) = &mut self.doc {
            d.hist.now.adj.s[i] = v;
            self.dirty = true;
        }
    }

    fn release(&mut self, p: (i32, i32)) {
        let drag = std::mem::replace(&mut self.drag, Drag::None);
        self.compare = false;
        self.dirty = true;
        match drag {
            Drag::Select { anchor } => {
                self.arm = false;
                let min = 3. / self.zoom.min(1.);
                if self.sel.is_some_and(|s| s[2] - s[0] < min || s[3] - s[1] < min) {
                    return self.clear_sel();
                }
                self.pop_sel_menu(p, self.to_img(p).0 >= anchor.0);
            }
            Drag::Edge { .. } | Drag::Move { .. } => self.pop_sel_menu(p, true),
            Drag::Maybe { right: true, .. } => {
                let items = if self.sel.is_some() { SEL_MENU } else { MAIN_MENU };
                self.menu = Some(Menu { at: (p.0 + 2, p.1 + 2), items });
            }
            Drag::Maybe { .. } if self.blank() => self.run(Cmd::Open),
            Drag::Maybe { .. } if self.playing || self.video().is_some() => self.run(Cmd::Play),
            Drag::Maybe { .. } => self.clear_sel(),
            Drag::Slider(_) => {
                if let Some(d) = self.doc.as_mut().filter(|d| d.hist.undo.last() == Some(&d.hist.now)) {
                    d.hist.undo.pop();
                }
                self.retitle();
                self.play();
            }
            Drag::Rate { moved: false, .. } => self.rate(1.),
            Drag::Press(hit) if hit == self.hit(p) => match hit {
                Hit::Tool(i) => self.run(TOOLS[i].0),
                Hit::Deck(BACK) => self.run(Cmd::Seek(-10)),
                Hit::Deck(ON) => self.run(Cmd::Seek(10)),
                Hit::Deck(i) => self.run(DECK[i].0),
                Hit::Chip(i) => self.run(Cmd::Preset(i)),
                Hit::Thumb(i) => self.jump(i),
                Hit::Item(i) => self.pick(i),
                Hit::Ratio(i) => {
                    self.ratio = i;
                    if let (Some(s), Some(r)) = (self.sel, RATIOS[i].1) {
                        self.sel = Some(shrink(s, r));
                    }
                }
                _ => {}
            },
            _ => {}
        }
        self.over = self.hit(p);
    }

    fn pick(&mut self, i: usize) {
        if let Some(m) = self.menu.take() {
            self.run(m.items[i].0);
            if let Cmd::Bar(_) = m.items[i].0 {
                self.menu = Some(m); // stays open for the next choice
            }
        }
    }

    /// The menu key or Shift+F10: at the mouse, or in the middle when it is elsewhere.
    fn menu_by_key(&mut self) {
        let at = if rc(0, 0, self.c.w, self.c.h).has(self.mouse) { self.mouse } else { self.area().mid() };
        self.menu = Some(Menu { at, items: if self.sel.is_some() { SEL_MENU } else { MAIN_MENU } });
        self.over = Hit::Item(0);
        self.dirty = true;
    }

    fn pop_sel_menu(&mut self, p: (i32, i32), rightwards: bool) {
        // Open away from the selection, first item under the cursor's nose.
        let gap = self.px(10);
        let x = if rightwards { p.0 + gap } else { p.0 - gap - self.px(268) };
        self.menu = Some(Menu { at: (x.max(0), p.1 - self.px(8)), items: SEL_MENU });
        self.raise(false);
    }

    fn scroll(&mut self, notches: f64, p: (i32, i32), ctrl: bool) {
        self.mouse = p;
        self.dirty = true;
        if self.help {
            self.help_y -= (notches * self.px(78) as f64) as i32; // paint_help keeps it in range
            return;
        }
        match self.hit(p) {
            Hit::Slider(i) => {
                let v = self.doc.as_ref().map_or(0., |d| d.hist.now.adj.s[i]);
                let v = ((v + notches as f32 * 0.05).clamp(-1., 1.) * 100.).round() / 100.;
                self.change(|e| e.adj.s[i] = v);
            }
            h if ctrl || matches!(h, Hit::Thumb(_) | Hit::Dead) => {
                self.wheel += notches;
                if self.wheel.abs() >= 1. {
                    self.go(-self.wheel.signum() as isize);
                    self.wheel = 0.;
                }
            }
            Hit::Deck(TIME) => self.run(Cmd::Seek((notches * 5.).round() as i32)),
            Hit::Deck(RATE | 4) => self.rate(self.speed + (notches * 0.05).abs().max(0.05).copysign(notches)),
            _ if self.playing => self.run(Cmd::Volume((notches * 5.).round() as i32)),
            _ => {
                self.menu = None;
                self.zoom_by(notches, p);
            }
        }
    }

    fn wake_cursor(&mut self) {
        self.hide_cursor = false;
        if self.full.is_some() || self.playing {
            unsafe { SetTimer(Some(self.hwnd), T_CURSOR, 1500, None) };
        }
    }

    fn cursor(&self) -> Option<PCWSTR> {
        if self.hide_cursor {
            return None;
        }
        let edge = |e: u8| match e {
            3 | 12 => IDC_SIZENWSE,
            6 | 9 => IDC_SIZENESW,
            1 | 4 => IDC_SIZEWE,
            2 | 8 => IDC_SIZENS,
            _ => IDC_SIZEALL,
        };
        Some(match self.drag {
            Drag::Select { .. } => IDC_CROSS,
            Drag::Edge { edge: e, .. } => edge(e),
            Drag::Pan { .. } | Drag::Move { .. } => IDC_SIZEALL,
            _ => match self.hit(self.mouse) {
                Hit::Edge(e) => edge(e),
                Hit::Inside => IDC_SIZEALL,
                Hit::Picture if self.arm => IDC_CROSS, // only when asked for with C: a plain arrow otherwise
                Hit::Picture if self.blank() || self.video().is_some() && !self.playing => IDC_HAND,
                Hit::Dead | Hit::Picture => IDC_ARROW,
                _ => IDC_HAND,
            },
        })
    }

    // ------------------------------------------------------------ animation frames

    fn play(&mut self) {
        let on = !self.filters && self.doc.as_ref().is_some_and(|d| d.frames.len() > 1 && d.hist.now == Edit::default());
        unsafe {
            if on {
                let d = self.doc.as_ref().unwrap();
                SetTimer(Some(self.hwnd), T_FRAME, d.frames[d.frame].1, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), T_FRAME);
            }
        }
    }

    /// Windows runs its own loop now (moving the window, a dialog): a timer keeps the video going meanwhile.
    fn held(&self, on: bool) {
        unsafe {
            if on && self.playing && !self.music() {
                SetTimer(Some(self.hwnd), T_VIDEO, 15, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), T_VIDEO);
            }
        }
    }

    fn next_frame(&mut self) {
        if unsafe { IsIconic(self.hwnd) }.as_bool() {
            return; // the restore message starts it again
        }
        if let Some(d) = self.doc.as_mut().filter(|d| d.frames.len() > 1 && d.hist.now == Edit::default()) {
            d.frame = (d.frame + 1) % d.frames.len();
            d.src = d.frames[d.frame].0.clone();
            d.show(d.src.clone());
            self.dirty = true;
        }
        self.play();
    }

    // ------------------------------------------------------------ paint

    /// Picture -> `base`. Skipped entirely when only overlays changed.
    fn render(&mut self) {
        let (a, full) = (self.area(), self.dest());
        let Some(d) = &mut self.doc else {
            self.base.clear();
            self.base.resize((self.c.w * self.c.h) as usize, 0);
            (self.geo, self.painted) = (Geo::default(), None);
            return;
        };
        let vis = full.and(a);
        let geo = Geo { stamp: d.stamp, full, vis, canvas: (self.c.w, self.c.h) };
        let adj = if self.compare { Adjust::default() } else { d.hist.now.adj };
        if self.painted == Some((geo, adj, self.backdrop)) {
            return;
        }
        let (w, h) = (d.cur.w as f64, d.cur.h as f64);
        let (sx, sy) = (w / full.w as f64, h / full.h as f64);
        let crop = ((vis.x - full.x) as f64 * sx, (vis.y - full.y) as f64 * sy, vis.w as f64 * sx, vis.h as f64 * sy);
        if geo != self.geo {
            self.scaled.resize((vis.w * vis.h) as usize * 4, 0);
            if vis.w > 0 && vis.h > 0 {
                if full.w == d.cur.w as i32 && full.h == d.cur.h as i32 {
                    // 100%: the pixels exactly as they are.
                    let (row, sw) = (vis.w as usize * 4, d.cur.w as usize);
                    let (x0, y0) = ((vis.x - full.x) as usize, (vis.y - full.y) as usize);
                    self.scaled.par_chunks_mut(row).enumerate().for_each(|(y, o)| {
                        let i = ((y0 + y) * sw + x0) * 4;
                        o.copy_from_slice(&d.cur.px[i..i + row]);
                    });
                } else {
                    // Far zoomed in: show real pixels. Tiny icons too, photos shown at "fit" stay smooth.
                    let blocky = self.zoom >= 8. && (!self.fit || w.max(h) <= 128.);
                    let alg = match self.zoom {
                        _ if blocky => fir::ResizeAlg::Nearest,
                        z if z > 1. => fir::ResizeAlg::Convolution(fir::FilterType::CatmullRom),
                        _ => fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3),
                    };
                    img::scale_into(&mut self.rs, &d.cur, crop, vis.w as u32, vis.h as u32, alg, &mut self.scaled);
                }
            }
            self.geo = geo;
        }
        let filtered;
        let src = if adj == Adjust::default() {
            &self.scaled
        } else {
            let mut px = self.scaled.clone();
            img::apply_look(&mut px, vis.w.max(1) as usize, &adj, &d.stats(), (crop.0 / w, crop.1 / h, crop.2 / w, crop.3 / h));
            filtered = px;
            &filtered
        };
        let (cw, alpha, kind) = (self.c.w as usize, d.cur.alpha, self.backdrop);
        let back = BACKDROPS[kind].1;
        self.base.resize(cw * self.c.h as usize, 0);
        self.base.par_chunks_mut(cw).enumerate().for_each(|(y, row)| {
            row.fill(back);
            let y = y as i32 - vis.y;
            if y < 0 || y >= vis.h || vis.w == 0 {
                return;
            }
            let line = &src[(y * vis.w) as usize * 4..][..vis.w as usize * 4];
            let out = &mut row[vis.x as usize..(vis.x + vis.w) as usize];
            for (x, (o, p)) in out.iter_mut().zip(line.chunks_exact(4)).enumerate() {
                *o = if !alpha {
                    rgb(p)
                } else {
                    let b = if kind == 0 && (x as i32 >> 3 ^ y >> 3) & 1 == 0 { 0x3A3A3A } else if kind == 0 { 0x2A2A2A } else { back };
                    mix(b, rgb(p), (p[3] as u32 * 257 + 128) >> 8)
                };
            }
        });
        if let Some(s) = &self.screen_colours {
            s.apply(&mut self.base);
        }
        self.painted = Some((geo, adj, self.backdrop));
    }

    /// The window is on another screen, or that screen changed: show colours the way it needs them.
    fn match_screen(&mut self, changed: bool) {
        let m = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        if std::mem::replace(&mut self.monitor, m) != m || changed {
            self.screen_colours = shell::screen_profile(m).and_then(|icc| img::Screen::new(&icc));
            (self.painted, self.dirty) = (None, true);
        }
    }

    /// Title, artist and album under the cover.
    fn paint_song(&mut self) {
        let Some(song) = self.doc.as_ref().map(|d| d.song.clone()) else { return };
        let (a, line) = (self.area(), self.px(24));
        for (i, l) in song.iter().enumerate() {
            let (font, color) = if i == 0 { (Font::Bold, TEXT) } else { (Font::Normal, MUTED) };
            self.c.text(l, rc(self.px(16), a.h + self.px(10) + line * i as i32, self.c.w - self.px(32), line), font, color, 1);
        }
    }

    fn paint(&mut self) {
        let screen = self.screen();
        if let Some(r) = screen {
            let w = self.c.w;
            for b in [rc(0, 0, w, r.y), rc(0, r.y + r.h, w, self.c.h), rc(0, r.y, r.x, r.h), rc(r.x + r.w, r.y, w, r.h)] {
                self.c.fill(b, 0, 1.);
            }
            let _ = self.player.as_mut().unwrap().draw(r, w, self.c.px());
        } else {
            self.render();
            let base = std::mem::take(&mut self.base);
            self.c.px().copy_from_slice(&base);
            self.base = base;
            self.paint_sel();
            self.paint_map();
            if self.on_music() && self.area().h < self.floor() - self.bar_h() {
                self.paint_song();
            }
        }
        if self.filters {
            self.paint_filters();
        }
        let info = if self.info { self.paint_info() } else { Rc::default() };
        if self.video().is_some() && !self.playing {
            let (m, k) = (self.dest().and(self.area()).mid(), self.px(76));
            self.c.round(rc(m.0 - k / 2, m.1 - k / 2, k, k), k as f32, 0, 0.55, 0.);
            self.c.play_mark(m, self.px(30), TEXT);
        }
        self.c.fill(rc(0, self.floor() - self.bar_h(), self.c.w, self.bar_h()), 0x101113, 1.);
        let (strip, tools) = (self.strip_panel(), self.tools_layout().0);
        for (bar, r) in [(RIBBON, rc(0, strip.y - 2, self.c.w, strip.h + 4)), (TOOLBAR, rc(0, tools.y - self.px(100), self.c.w, self.px(154)))] {
            let seen = if self.stays(bar) { 1. } else if self.floats(bar) { self.fade } else { 0. };
            if seen == 0. {
                continue;
            }
            let under = (seen < 1.).then(|| self.c.rows(r).to_vec());
            if bar == RIBBON {
                self.paint_strip();
            } else if self.player.is_some() {
                self.paint_deck();
            } else {
                self.paint_tools();
            }
            if let Some(u) = under {
                let a = 256 - (seen * 256.) as u32;
                self.c.rows(r).iter_mut().zip(u).for_each(|(p, u)| *p = mix(*p, u, a));
            }
        }
        self.paint_part(LOUDNESS, self.louder().0, |a| a.paint_loud());
        self.paint_part(RULER, self.ruler(), |a| a.paint_ruler(a.ruler()));
        for (i, r) in self.sides().into_iter().enumerate() {
            self.paint_part(SIDES, r, |a| a.paint_side(i, r));
        }
        if self.doc.is_none() && screen.is_none() {
            self.paint_empty();
        }
        if let (Hit::Thumb(i), true) = (self.over, self.up(RIBBON)) {
            // Pinned at the edge, the ribbon has the toolbar right above it.
            let y = if self.pinned(RIBBON) && self.up(TOOLBAR) { tools.y } else { strip.y };
            let at = self.strip_items().iter().find(|t| t.0 == i).map(|t| t.1.mid().0);
            if let (Some(x), Some(e)) = (at, self.files.get(i)) {
                let name = e.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                self.tip(&name, x, y);
            }
        }
        self.paint_toast(info);
        self.paint_menu();
        if self.help {
            self.paint_help();
        }
        let _ = unsafe { GdiFlush() };
    }

    fn paint_empty(&mut self) {
        let a = self.area();
        let line = self.px(26);
        let mid = rc(0, a.h / 2 - line, a.w, line);
        if let Some(e) = self.error.clone() {
            let name = self.name();
            self.c.text(&format!("Can't show {name}"), mid, Font::Bold, TEXT, 1);
            for (i, l) in e.lines().enumerate() {
                self.c.text(l, rc(0, mid.y + line * (i as i32 + 1), a.w, line), Font::Normal, MUTED, 1);
            }
            let y = mid.y + line * (e.lines().count() as i32 + 1) + self.px(8);
            self.c.text("Left / Right go on     W shows it in its folder     Del bins it", rc(0, y, a.w, line), Font::Small, MUTED, 1);
        } else if self.target.is_none() && !self.help {
            let (icon, top) = (self.px(72), mid.y - self.px(16));
            unsafe {
                if let Ok(i) = LoadImageW(Some(HINSTANCE(GetModuleHandleW(None).unwrap_or_default().0)), PCWSTR(1 as *const u16), IMAGE_ICON, icon, icon, LR_DEFAULTCOLOR) {
                    let _ = DrawIconEx(self.c.dc, (a.w - icon) / 2, top - icon / 2, HICON(i.0), icon, icon, 0, None, DI_NORMAL);
                    let _ = DestroyIcon(HICON(i.0));
                }
            }
            let y = top + icon / 2 + self.px(16);
            self.c.text("Drop a picture, video, song or folder here, or click to open", rc(0, y, a.w, line), Font::Bold, TEXT, 1);
            self.c.text("Ctrl+V pastes, F1 shows every shortcut", rc(0, y + line, a.w, line), Font::Normal, MUTED, 1);
        }
    }

    fn paint_sel(&mut self) {
        let (Some(r), Some(px)) = (self.sel_rect(), self.sel_r()) else { return };
        let a = self.area();
        self.c.dim(a, r);
        let t = self.px(1).max(1);
        for (rr, col) in [(r.grow(t), 0x000000), (r, GOLD)] {
            let op = if col == 0 { 0.5 } else { 1. };
            for e in [rc(rr.x, rr.y, rr.w, t), rc(rr.x, rr.y + rr.h - t, rr.w, t), rc(rr.x, rr.y, t, rr.h), rc(rr.x + rr.w - t, rr.y, t, rr.h)] {
                self.c.fill(e.and(a), col, op);
            }
        }
        if !matches!(self.drag, Drag::None | Drag::Press(_)) {
            for i in 1..3 {
                self.c.fill(rc(r.x + r.w * i / 3, r.y, 1, r.h).and(a), 0xFFFFFF, 0.35);
                self.c.fill(rc(r.x, r.y + r.h * i / 3, r.w, 1).and(a), 0xFFFFFF, 0.35);
            }
        }
        let k = self.px(9);
        if r.w > k * 4 && r.h > k * 4 {
            for (x, y) in [(0, 0), (1, 0), (2, 0), (0, 1), (2, 1), (0, 2), (1, 2), (2, 2)] {
                let h = rc(r.x + r.w * x / 2 - k / 2, r.y + r.h * y / 2 - k / 2, k, k);
                if h.and(a) == h {
                    self.c.round(h, k as f32, 0, 0.55, 0.);
                    self.c.round(h.grow(-1), k as f32, GOLD, 1., 0.);
                }
            }
        }
        let label = format!("{} × {}", px.w, px.h);
        let (w, h) = (self.c.width(&label, Font::Bold) + self.px(16), self.px(24));
        let y = if r.y - h - self.px(6) >= 0 { r.y - h - self.px(6) } else { r.y.max(0) + self.px(8) };
        let b = rc(r.x.clamp(0, (a.w - w).max(0)), y.min((a.h - h).max(0)), w, h);
        self.c.panel(b, self.px(6) as f32);
        self.c.text(&label, b, Font::Bold, TEXT, 1);
    }

    fn paint_map(&mut self) {
        let Some(r) = self.map_rect() else { return };
        let (view, full) = (self.area(), self.dest());
        let d = self.doc.as_mut().unwrap();
        let adj = d.hist.now.adj;
        if self.map.as_ref().is_none_or(|m| (m.0, m.1) != (d.stamp, adj)) {
            let st = d.stats();
            let mut t = st.thumb.clone();
            img::apply_look(&mut t.px, t.w as usize, &adj, &st, (0., 0., 1., 1.));
            self.map = Some((d.stamp, adj, t));
        }
        self.c.round(r.grow(3), 5. * self.s, 0, 0.55, 0.);
        self.c.image(&self.map.as_ref().unwrap().2, r.x, r.y, 1.);
        let k = r.w as f64 / full.w as f64;
        let v = rc(
            r.x + ((view.x - full.x).max(0) as f64 * k) as i32,
            r.y + ((view.y - full.y).max(0) as f64 * k) as i32,
            (view.w.min(full.w) as f64 * k).ceil().max(4.) as i32,
            (view.h.min(full.h) as f64 * k).ceil().max(4.) as i32,
        )
        .and(r);
        self.c.dim(r, v);
        self.c.round(v, 1., GOLD, 1., self.s.max(1.));
    }

    /// Two-tone icon centred in `b`. The sheet is cut up once per screen scaling.
    fn icon(&mut self, i: Ic, b: Rc, ink: u32, accent: u32) {
        let n = self.px(20).min(b.w).min(b.h).max(1);
        if self.icons.first().is_none_or(|t| t.w != n as u32) {
            let sheet = img::decode_bytes(include_bytes!("../assets/icons.png"), None).expect("icons").img;
            let side = sheet.w as f64 / 6.;
            let cell = |k: usize| ((k % 6) as f64 * side, (k / 6) as f64 * side, side, side);
            self.icons = (0..30).map(|k| img::scale(&mut self.rs, &sheet, cell(k), n as u32, n as u32, fir::FilterType::Lanczos3)).collect();
        }
        self.c.icon(&self.icons[i as usize], b.mid().0 - n / 2, b.mid().1 - n / 2, ink, accent);
    }

    /// A small label centred on `x`, just above `y`.
    fn tip(&mut self, t: &str, x: i32, y: i32) {
        let w = (self.c.width(t, Font::Small) + self.px(18)).min(self.c.w);
        let r = rc((x - w / 2).clamp(0, self.c.w - w), y - self.px(32), w, self.px(26));
        self.c.panel(r, 6. * self.s);
        self.c.text(t, r.grow(-self.px(4)), Font::Small, TEXT, 1);
    }

    fn paint_tools(&mut self) {
        let (r, _) = self.tools_layout();
        self.c.panel(r, 12. * self.s);
        for (i, &(cmd, icon, tip, key)) in TOOLS.iter().enumerate() {
            let b = self.tool(i);
            if gaps(&TOOLS[i..=i]) > 0 {
                self.c.fill(rc(b.x - self.tools_gap() / 2 - 1, r.y + self.px(14), self.px(1), r.h - self.px(28)), 0xFFFFFF, 0.14);
            }
            if self.over == Hit::Tool(i) {
                self.c.round(b.grow(-self.px(2)), 8. * self.s, HOVER, 1., 0.);
                self.tip(&format!("{tip}   {key}"), b.mid().0, r.y);
            }
            let (ink, accent) = if self.lit(cmd) { (GOLD, GOLD) } else if self.asleep(cmd) { (FAINT, FAINT) } else { (TEXT, GOLD) };
            self.icon(icon, b, ink, accent);
        }
    }

    fn paint_filters(&mut self) {
        let p = self.filters_panel();
        self.c.fill(p, PANEL, 1.);
        let Some(d) = &mut self.doc else { return };
        let (now, stamp, st) = (d.hist.now.adj, d.stamp, d.stats());
        let size = self.chip(0);
        if self.chips.as_ref().is_none_or(|c| (c.0, c.1) != (stamp, size.w)) {
            let auto = img::auto(&st);
            let (tw, th) = (st.thumb.w as f64, st.thumb.h as f64);
            let k = (tw / size.w as f64).min(th / size.h as f64);
            let (cw, ch) = (size.w as f64 * k, size.h as f64 * k);
            let crop = ((tw - cw) / 2., (th - ch) / 2., cw, ch);
            let small = img::scale(&mut self.rs, &st.thumb, crop, size.w as u32, size.h as u32, fir::FilterType::CatmullRom);
            let make = |i: usize| {
                let mut t = small.clone();
                let a = if i == 1 { auto } else { PRESETS[i].1 };
                img::apply_look(&mut t.px, t.w as usize, &a, &st, (crop.0 / tw, crop.1 / th, cw / tw, ch / th));
                t
            };
            self.chips = Some((stamp, size.w, (0..PRESETS.len()).map(make).collect(), auto));
        }
        let (_, _, pics, auto) = self.chips.take().unwrap();
        for (i, (name, a)) in PRESETS.iter().enumerate() {
            let r = self.chip(i);
            self.c.image(&pics[i], r.x, r.y, 1.);
            let on = now == if i == 1 { auto } else { *a };
            if on || self.over == Hit::Chip(i) {
                self.c.round(r.grow(self.px(2)), 4. * self.s, if on { GOLD } else { 0xFFFFFF }, 1., 2. * self.s);
            }
            let label = rc(r.x - self.px(4), r.y + r.h + self.px(3), r.w + self.px(8), self.px(18));
            self.c.text(name, label, Font::Small, if on { GOLD } else { TEXT }, 1);
        }
        self.chips = Some((stamp, size.w, pics, auto));
        for (i, name) in SLIDERS.iter().enumerate() {
            let (r, v) = (self.slider(i), now.s[i]);
            let top = rc(r.x, r.y - self.px(26), r.w, self.px(18));
            self.c.text(name, top, Font::Small, if self.over == Hit::Slider(i) { TEXT } else { MUTED }, 0);
            if v != 0. {
                self.c.text(&format!("{:+.0}", v * 100.), rc(top.x, top.y, top.w + self.px(4), top.h), Font::Small, TEXT, 2);
            }
            self.c.round(r, 2. * self.s, 0x4A4D55, 1., 0.);
            let (mid, x) = (r.x + r.w / 2, r.x + ((v + 1.) / 2. * r.w as f32) as i32);
            self.c.fill(rc(mid.min(x), r.y, (x - mid).abs(), r.h), GOLD, 1.);
            let k = self.px(14);
            self.c.round(rc(x - k / 2, r.y + r.h / 2 - k / 2, k, k), k as f32, if v != 0. { GOLD } else { TEXT }, 1., 0.);
        }
    }

    fn paint_strip(&mut self) {
        let p = self.strip_panel();
        if self.pinned(RIBBON) { self.c.fill(p, 0x101113, 1.) } else { self.c.panel(p, 12. * self.s) }
        let items = self.strip_items();
        // Nearest first, so the ones you look at appear first.
        let mut want: Vec<usize> = items.iter().map(|t| t.0).collect();
        want.sort_by_key(|i| i.abs_diff(self.idx));
        self.thumbs.want(want.iter().map(|&i| self.files[i].path.clone()).collect());
        for (i, r) in items {
            match self.thumbs.get(&self.files[i].path).as_deref() {
                Some(Some(t)) => {
                    let whole = (0., 0., t.w as f64, t.h as f64);
                    let t = img::scale(&mut self.rs, t, whole, r.w as u32, r.h as u32, fir::FilterType::Bilinear);
                    let bright = if i == self.idx || self.over == Hit::Thumb(i) { 1. } else { 0.65 };
                    self.c.image(&t, r.x, r.y, bright);
                }
                Some(None) => self.c.fill(r, 0x24262B, 1.),
                None => self.c.fill(r, 0x1C1E22, 1.),
            }
            if shell::plays(&self.files[i].path) {
                let (m, k) = (r.mid(), self.px(28));
                self.c.round(rc(m.0 - k / 2, m.1 - k / 2, k, k), k as f32, 0, 0.55, 0.);
                self.c.play_mark(m, self.px(11), TEXT);
            }
            if let Some(k) = shell::kind(&ext_of(&self.files[i].path)) {
                let (w, h, m) = (self.c.width(k.tag, Font::Small) + self.px(10), self.px(17), self.px(4));
                let b = rc(r.x + m, r.y + r.h - m - h, w, h);
                self.c.round(b, 4. * self.s, k.color, 1., 0.);
                self.c.text(k.tag, b, Font::Small, 0xFFFFFF, 1);
            }
            if i == self.idx {
                self.c.round(r.grow(self.px(2)), 4. * self.s, GOLD, 1., 2. * self.s);
            }
        }
    }

    /// Gives back the place it took.
    fn paint_info(&mut self) -> Rc {
        let Some(d) = &self.doc else { return Rc::default() };
        let mut lines = vec![self.name()];
        let mp = d.cur.w as f64 * d.cur.h as f64 / 1e6;
        if self.video().is_none() {
            lines.push(format!("{} × {}   {:.1} MP   {:.0}%", d.cur.w, d.cur.h, mp, self.zoom * 100.));
        } else if let Some(v) = self.player.as_ref().filter(|v| v.ready()) {
            let ((w, h), len) = (v.size().0, clock(v.length()));
            lines.push(if v.music() { len } else { format!("{w} × {h}   {len}") });
        }
        if d.bytes > 0 {
            let kind = d.path.as_deref().and_then(|p| shell::kind(&ext_of(p))).map_or(String::new(), |k| format!("{}   ", k.tag));
            let place = if self.files.len() > 1 { format!("   {} / {}", self.idx + 1, self.files.len()) } else { String::new() };
            let size = if d.bytes < 1 << 20 { format!("{:.0} KB", d.bytes as f64 / 1024.) } else { format!("{:.1} MB", d.bytes as f64 / 1048576.) };
            lines.push(kind + &size + &place);
            lines.extend(d.modified.and_then(shell::date).map(|t| format!("Changed {t}")));
        }
        lines.extend(d.exif.as_deref().map(img::exif_lines).unwrap_or_default());
        let (row, pad) = (self.px(21), self.px(12));
        let w = lines.iter().enumerate().map(|(i, l)| self.c.width(l, if i == 0 { Font::Bold } else { Font::Normal })).max().unwrap_or(0).min(self.c.w - self.px(48));
        let r = rc(self.px(12), self.px(12), w + pad * 2, row * lines.len() as i32 + pad);
        self.c.panel(r, 8. * self.s);
        for (i, l) in lines.iter().enumerate() {
            let line = rc(r.x + pad, r.y + pad / 2 + row * i as i32, w, row);
            self.c.text(l, line, if i == 0 { Font::Bold } else { Font::Normal }, if i == 0 { TEXT } else { 0xC4C6CC }, 0);
        }
        r
    }

    fn paint_toast(&mut self, info: Rc) {
        let Some(t) = self.toast.clone() else { return };
        let a = self.area();
        let f = if self.c.width(&t, Font::Normal) + self.px(32) > a.w { Font::Small } else { Font::Normal };
        let (w, h) = ((self.c.width(&t, f) + self.px(32)).min(a.w - self.px(16)), self.px(36));
        let (x, right) = ((a.w - w) / 2, info.x + info.w + self.px(12));
        let r = if x >= right || info.w == 0 {
            rc(x, self.px(24), w, h)
        } else if right + w <= a.w {
            rc(right, self.px(24), w, h)
        } else {
            rc(x, info.y + info.h + self.px(12), w, h)
        };
        self.c.panel(r, h as f32 / 2.);
        self.c.text(&t, r.grow(-self.px(12)), f, TEXT, 1);
    }

    fn paint_menu(&mut self) {
        let Some((r, items, chips)) = self.menu_layout() else { return };
        self.c.round(r, 10. * self.s, PANEL, 0.9, 0.);
        self.c.panel(r, 10. * self.s);
        let (list, main) = (self.menu.as_ref().unwrap().items, chips.is_empty());
        for (i, b) in items.iter().enumerate() {
            let (cmd, icon, label, key) = list[i];
            if main && gaps(&list[i..=i]) > 0 {
                let above = items[i - 1].y + items[i - 1].h;
                self.c.fill(rc(r.x + self.px(8), (above + b.y) / 2, r.w - self.px(16), 1), 0xFFFFFF, 0.10);
            }
            if self.over == Hit::Item(i) {
                self.c.round(*b, 6. * self.s, HOVER, 1., 0.);
            }
            let (side, top, on, off) = (b.h, i == 0 && !main, self.lit(cmd), self.asleep(cmd));
            let ink = if off { FAINT } else if on { GOLD } else { TEXT };
            self.icon(icon, rc(b.x, b.y, side + self.px(4), b.h), if top { GOLD } else { ink }, if off { FAINT } else { GOLD });
            let name = rc(b.x + side + self.px(8), b.y, b.w, b.h);
            self.c.text(label, name, if top { Font::Bold } else { Font::Normal }, ink, 0);
            let (value, color) = if let Cmd::Bar(i) = cmd { (CHOICES[i][self.bars[i]], GOLD) } else { (key, if off { FAINT } else { MUTED }) };
            self.c.text(value, rc(b.x, b.y, b.w - self.px(10), b.h), Font::Small, color, 2);
        }
        if let Some(c) = chips.first() {
            self.c.fill(rc(r.x + self.px(8), c.y - self.px(3), r.w - self.px(16), 1), 0xFFFFFF, 0.10);
        }
        for (i, b) in chips.iter().enumerate() {
            let on = i == self.ratio;
            if self.over == Hit::Ratio(i) {
                self.c.round(*b, 6. * self.s, HOVER, 1., 0.);
            }
            self.c.text(RATIOS[i].0, *b, Font::Small, if on { GOLD } else { TEXT }, 1);
        }
    }

    fn paint_help(&mut self) {
        let half = HELP.len().div_ceil(2);
        let (row, pad, key, col) = (self.px(26), self.px(26), self.px(190), self.px(500));
        let cols = if self.c.w > self.px(430) * 2 + pad * 3 { 2 } else { 1 };
        let col = col.min((self.c.w - pad * (cols + 1)) / cols);
        let (key, bold, plain) = if col < self.px(480) { (self.px(if col < self.px(420) { 145 } else { 160 }), Font::Small, Font::Small) } else { (key, Font::Bold, Font::Normal) };
        let (w, h) = (col * cols + pad * (cols + 1), row * (if cols == 2 { half } else { HELP.len() }) as i32 + pad * 2);
        self.help_y = self.help_y.clamp(0, (h - self.c.h).max(0));
        let r = rc((self.c.w - w) / 2, ((self.c.h - h) / 2).max(0) - self.help_y, w, h);
        self.c.round(r, 14. * self.s, PANEL, 0.7, 0.);
        self.c.panel(r, 14. * self.s);
        for (i, (k, what)) in HELP.iter().enumerate() {
            let (c, l) = if cols == 2 { (i / half, i % half) } else { (0, i) };
            let line = rc(r.x + pad + (col + pad) * c as i32, r.y + pad + row * l as i32, key, row);
            self.c.text(k, line, bold, GOLD, 0);
            self.c.text(what, rc(line.x + key, line.y, col - key, row), plain, TEXT, 0);
        }
        if h > self.c.h {
            let (all, m) = (self.c.h - self.px(16), self.px(8));
            let bar = rc(r.x + r.w - self.px(10), m + all * self.help_y / h, self.px(4), all * self.c.h / h);
            self.c.round(bar, 2. * self.s, 0xFFFFFF, 0.35, 0.);
        }
    }

    // ------------------------------------------------------------ window messages

    fn on(&mut self, m: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        let p = (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32);
        let (ctrl, shift) = (w.0 & 8 != 0, w.0 & 4 != 0); // MK_CONTROL, MK_SHIFT on mouse messages
        match m {
            WM_PAINT => {
                self.paint();
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    let dc = BeginPaint(self.hwnd, &mut ps);
                    let _ = BitBlt(dc, 0, 0, self.c.w, self.c.h, Some(self.c.dc), 0, 0, SRCCOPY);
                    let _ = EndPaint(self.hwnd, &ps);
                }
                trace("paint");
            }
            // Another program asks for our picture (PrintWindow, accessibility tools).
            WM_PRINTCLIENT => {
                self.paint();
                let _ = unsafe { BitBlt(HDC(w.0 as *mut _), 0, 0, self.c.w, self.c.h, Some(self.c.dc), 0, 0, SRCCOPY) };
            }
            WM_SIZE => {
                let (cw, ch) = (l.0 as u16 as i32, (l.0 >> 16) as u16 as i32);
                if w.0 as u32 != SIZE_MINIMIZED && (cw, ch) != (self.c.w, self.c.h) {
                    self.c = Canvas::new(cw, ch, self.s);
                    self.chips = None;
                    self.relayout();
                }
                self.play();
            }
            WM_DPICHANGED => {
                self.s = (w.0 as u16) as f32 / 96.;
                self.c = Canvas::new(self.c.w, self.c.h, self.s);
                self.relayout(); // the window may keep its size, the panels do not
                self.todo.push(Todo::Place(unsafe { *(l.0 as *const RECT) }));
            }
            WM_GETMINMAXINFO => {
                // Small enough for a corner of the screen, big enough for the menu.
                unsafe { (*(l.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT { x: self.px(400), y: self.px(300) } };
            }
            WM_ACTIVATE => {
                if w.0 as u16 != 0 {
                    self.refresh();
                } else if self.compare {
                    self.compare = false;
                    self.dirty = true;
                }
                return None;
            }
            WM_KEYDOWN => return self.key(VIRTUAL_KEY(w.0 as u16), l.0 >> 30 & 1 == 1).then_some(LRESULT(0)),
            WM_CONTEXTMENU => self.menu_by_key(), // Shift+F10; the right button never gets here
            WM_KEYUP => {
                if w.0 == 'O' as usize && self.compare {
                    self.compare = false;
                    self.dirty = true;
                }
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => self.press(p, ctrl, false, m == WM_LBUTTONDBLCLK),
            WM_RBUTTONDOWN => self.press(p, ctrl, true, false),
            WM_MBUTTONDOWN => {
                self.glide = None;
                self.drag = Drag::Pan { last: p };
                unsafe { SetCapture(self.hwnd) };
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                self.release(p);
                let _ = unsafe { ReleaseCapture() };
            }
            // Something took the mouse away mid-drag (Alt+Tab, a dialog): finish cleanly.
            WM_CAPTURECHANGED => {
                if self.drag != Drag::None {
                    (self.drag, self.compare, self.dirty) = (Drag::None, false, true);
                }
            }
            WM_MOUSEMOVE => {
                if !self.tracking {
                    let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    self.tracking = unsafe { TrackMouseEvent(&mut t) }.is_ok();
                }
                self.hover(p, shift);
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.show_part(LOUDNESS, false);
                self.show_part(SIDES, false);
                self.reach_rate(false);
                if !self.choosing() {
                    self.reveal(false);
                }
                self.dirty |= self.over != Hit::Picture;
                self.over = Hit::Picture;
            }
            WM_MOUSEWHEEL => {
                let mut pt = POINT { x: p.0, y: p.1 };
                let _ = unsafe { ScreenToClient(self.hwnd, &mut pt) };
                self.scroll((w.0 >> 16) as i16 as f64 / 120., (pt.x, pt.y), ctrl);
            }
            WM_MOUSEHWHEEL => {
                if self.zoomed() {
                    self.cx += (w.0 >> 16) as i16 as f64 / self.zoom;
                    self.clamp();
                    self.dirty = true;
                }
            }
            WM_XBUTTONUP => {
                self.run(if (w.0 >> 16) & 1 == 1 { Cmd::Prev } else { Cmd::Next });
                return Some(LRESULT(1));
            }
            WM_SETCURSOR => {
                if l.0 as u16 as u32 != HTCLIENT {
                    return None;
                }
                unsafe { SetCursor(self.cursor().and_then(|c| LoadCursorW(None, c).ok())) };
                return Some(LRESULT(1));
            }
            WM_ENTERSIZEMOVE => self.held(true),
            WM_EXITSIZEMOVE => self.held(false),
            WM_MOVE => self.match_screen(false),
            WM_DISPLAYCHANGE => self.match_screen(true),
            WM_TIMER => match w.0 {
                T_FRAME => self.next_frame(),
                T_VIDEO => self.dirty |= self.tick(),
                T_SONG if self.music() => self.dirty |= self.up(TOOLBAR) && !self.paused(),
                id => {
                    let _ = unsafe { KillTimer(Some(self.hwnd), id) };
                    if id == T_TOAST {
                        (self.toast, self.delete_ready, self.leaving, self.dirty) = (None, None, false, true);
                    } else if id == T_SLIDE {
                        if self.files.len() < 2 { self.end_slides() } else if self.slides { self.go(1) }
                    } else if id == T_RULER {
                        if !self.near_rate {
                            self.show_part(RULER, false);
                        }
                    } else if id == T_HIDE {
                        if !self.near && self.tools {
                            self.raise(false);
                        }
                    } else if self.drag == Drag::None {
                        // The mouse rests: a running video gets the whole window, full screen loses the pointer too.
                        if self.menu.is_none() && self.over == Hit::Picture && self.player.as_ref().is_some_and(|v| !v.paused()) {
                            self.show_part(LOUDNESS, false);
                            self.show_part(SIDES, false);
                            if self.tools {
                                self.raise(false);
                            }
                        }
                        if self.full.is_some() {
                            self.hide_cursor = true;
                            unsafe { SetCursor(None) };
                        }
                    }
                }
            },
            WM_DROPFILES => {
                let h = HDROP(w.0 as *mut _);
                let list = shell::dropped(h);
                unsafe { DragFinish(h) };
                if let Some(p) = list.first() {
                    self.open(p);
                }
            }
            WM_PHOTO => self.arrived(),
            WM_THUMB => self.dirty = self.up(RIBBON),
            WM_SCAN => self.scanned(),
            WM_SAVED => self.saved(),
            WM_FRAMES => {
                if let Some((p, f)) = FRAMES.lock().unwrap().take() {
                    if let Some(d) = self.doc.as_mut().filter(|d| d.path.as_ref() == Some(&p)) {
                        (d.frames, d.frame) = (f, 0);
                    }
                    self.play();
                }
            }
            WM_VIDEO => self.video_said(),
            WM_CLOSE => self.leave(),
            // Signing out or restarting: Windows itself then names us and lets the user decide.
            WM_QUERYENDSESSION => {
                let loose = self.doc.iter().map(|d| &d.hist).chain(self.kept.values()).any(|h| h.loose());
                return Some(LRESULT(!(loose || self.saves.iter().any(|t| !t.is_finished())) as isize));
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

// ---------------------------------------------------------------- pure helpers

/// One wheel step. Stops at 100% and at "fit" on the way past, so both are easy to land on.
fn zoom_step(from: f64, notches: f64, fit: f64) -> (f64, bool) {
    let mut to = (from * 1.25f64.powf(notches)).clamp(fit.min(1.) * 0.2, fit.max(1.) * 64.);
    let near = |a: f64, b: f64| (a / b).ln().abs() < 0.002;
    for stop in [1., fit] {
        let between = (from < stop && stop < to) || (to < stop && stop < from);
        if between && !near(from, stop) {
            to = stop;
        }
    }
    (to, near(to, fit))
}

/// The view at zoom `z` on the way from `a` to `b`. A point in the same place at both ends never moves.
fn along(a: View, b: View, z: f64) -> View {
    let k = (1. / z - 1. / b[0]) / (1. / a[0] - 1. / b[0]);
    [z, b[1] + (a[1] - b[1]) * k, b[2] + (a[2] - b[2]) * k]
}

/// Moves a selection, stopping at the edges. No `clamp`: it panics when rounding makes the room a hair below zero.
fn shift_by(s: Sel, (x, y): (f64, f64), (w, h): (f64, f64)) -> Sel {
    let (dx, dy) = (x.min(w - s[2]).max(-s[0]), y.min(h - s[3]).max(-s[1]));
    [s[0] + dx, s[1] + dy, s[2] + dx, s[3] + dy]
}

/// Rounds the size and not both ends, so a 1:1 selection stays square.
fn snap(s: Sel, (w, h): (f64, f64)) -> R {
    let (sw, sh) = ((s[2] - s[0]).round().clamp(1., w), (s[3] - s[1]).round().clamp(1., h));
    R { x: s[0].round().clamp(0., w - sw) as u32, y: s[1].round().clamp(0., h - sh) as u32, w: sw as u32, h: sh as u32 }
}

/// Selection from a fixed corner to the cursor, kept inside the picture and in shape.
fn stretch(a: (f64, f64), p: (f64, f64), ratio: Option<f64>, (w, h): (f64, f64)) -> Sel {
    let p = (p.0.clamp(0., w), p.1.clamp(0., h));
    let (sx, sy) = (if p.0 < a.0 { -1. } else { 1. }, if p.1 < a.1 { -1. } else { 1. });
    let (mut dw, mut dh) = ((p.0 - a.0).abs(), (p.1 - a.1).abs());
    if let Some(r) = ratio {
        if dw > dh * r { dh = dw / r } else { dw = dh * r }
        let room = (if sx > 0. { w - a.0 } else { a.0 }, if sy > 0. { h - a.1 } else { a.1 });
        let k = (room.0 / dw).min(room.1 / dh).min(1.);
        if k.is_finite() {
            (dw, dh) = (dw * k, dh * k);
        }
    }
    let q = (a.0 + sx * dw, a.1 + sy * dh);
    [a.0.min(q.0), a.1.min(q.1), a.0.max(q.0), a.1.max(q.1)]
}

/// Dragging an edge or corner of an existing selection.
fn pull(s: Sel, edge: u8, p: (f64, f64), ratio: Option<f64>, size: (f64, f64)) -> Sel {
    let (l, t, r, b) = (edge & 1 != 0, edge & 2 != 0, edge & 4 != 0, edge & 8 != 0);
    // The corner that stays put; a plain edge keeps the other axis as it was.
    let a = (if l { s[2] } else { s[0] }, if t { s[3] } else { s[1] });
    let q = (if l || r { p.0 } else { s[2] }, if t || b { p.1 } else { s[3] });
    match ratio {
        Some(k) if !(l || r) => {
            let dh = (q.1.clamp(0., size.1) - a.1).abs();
            stretch(a, (a.0 + dh * k, q.1), ratio, size)
        }
        Some(k) if !(t || b) => {
            let dw = (q.0.clamp(0., size.0) - a.0).abs();
            stretch(a, (q.0, a.1 + dw / k), ratio, size)
        }
        _ => stretch(a, q, ratio, size),
    }
}

/// Largest box of the given shape inside `s`, centred.
fn shrink(s: Sel, r: f64) -> Sel {
    let (w, h) = (s[2] - s[0], s[3] - s[1]);
    let (nw, nh) = if w > h * r { (h * r, h) } else { (w, w / r) };
    let (x, y) = (s[0] + (w - nw) / 2., s[1] + (h - nh) / 2.);
    [x, y, x + nw, y + nh]
}

/// One file to Windows, whatever the letter case.
fn same(a: &Path, b: &Path) -> bool {
    a == b || a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

fn pictures_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join("Pictures").join("LeoView")
}

/// Milliseconds since the process started, printed only when LEOVIEW_TRACE is set.
fn trace(what: &str) {
    use windows::Win32::System::{SystemInformation::GetSystemTimePreciseAsFileTime, Threading::*};
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("LEOVIEW_TRACE").is_some());
    if *ON {
        let ft = |f: FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
        let mut t = [FILETIME::default(); 4];
        let [c, e, k, u] = &mut t;
        unsafe {
            let _ = GetProcessTimes(GetCurrentProcess(), c, e, k, u);
            eprintln!("{:8.1} ms  {what}", (ft(GetSystemTimePreciseAsFileTime()) - ft(t[0])) as f64 / 1e4);
        }
    }
}

// ---------------------------------------------------------------- settings

#[derive(Debug, PartialEq)]
struct Settings {
    max: bool,
    rect: [i32; 4],
    sort: Sort,
    flip: bool,
    bars: [usize; 7],
    info: bool,
    backdrop: usize,
    volume: i32,
}

impl Settings {
    fn file() -> PathBuf {
        PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("LeoView").join("settings.txt")
    }
    fn parse(s: &str) -> Settings {
        let mut o = Settings { max: true, rect: [0; 4], sort: Sort::Folder, flip: false, bars: [0; 7], info: false, backdrop: 0, volume: 80 };
        for (k, v) in s.lines().filter_map(|l| l.split_once('=')) {
            let yes = v == "1";
            match k {
                "maximized" => o.max = yes,
                "window" => {
                    let n: Vec<i32> = v.split(',').filter_map(|n| n.parse().ok()).collect();
                    o.rect = n.try_into().unwrap_or([0; 4]);
                }
                "sort" => {
                    o.sort = match v {
                        "name" => Sort::Name,
                        "date" if s.contains("bars=") => Sort::Date, // older files held the old default, nobody's choice
                        _ => Sort::Folder,
                    }
                }
                "reverse" => o.flip = yes,
                "bars" => {
                    for (i, v) in v.split(',').take(7).enumerate() {
                        o.bars[i] = v.parse().ok().filter(|n| *n < CHOICES[i].len()).unwrap_or(0);
                    }
                }
                "info" => o.info = yes,
                "volume" => o.volume = v.parse().unwrap_or(80).clamp(0, 100),
                "backdrop" => o.backdrop = v.parse().unwrap_or(0).min(BACKDROPS.len() - 1),
                _ => {}
            }
        }
        o
    }
    fn text(&self) -> String {
        let r = self.rect.map(|v| v.to_string()).join(",");
        let bars = self.bars.map(|v| v.to_string()).join(",");
        let sort = match self.sort {
            Sort::Name => "name",
            Sort::Date => "date",
            _ => "folder",
        };
        format!(
            "maximized={}\nwindow={r}\nsort={sort}\nreverse={}\nbars={bars}\ninfo={}\nbackdrop={}\nvolume={}\n",
            self.max as u8, self.flip as u8, self.info as u8, self.backdrop, self.volume
        )
    }
}

// ---------------------------------------------------------------- window

thread_local!(static APP: RefCell<Option<App>> = const { RefCell::new(None) });

fn with_app<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|a| a.try_borrow_mut().ok()?.as_mut().map(f))
}

/// A bug in one message must not take unsaved edits down with the whole app: skip that message and go on.
extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    std::panic::catch_unwind(|| handle(h, m, w, l)).unwrap_or_else(|_| unsafe { DefWindowProcW(h, m, w, l) })
}

fn handle(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_ERASEBKGND {
        return LRESULT(1); // we paint every pixel ourselves: no flicker
    }
    if m == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    // None while a call of ours is still running (Windows re-entered us): let Windows handle it.
    let r = with_app(|a| (a.on(m, w, l), std::mem::take(&mut a.todo), std::mem::take(&mut a.dirty)));
    let Some((r, todo, dirty)) = r else { return unsafe { DefWindowProcW(h, m, w, l) } };
    if dirty {
        unsafe {
            let _ = InvalidateRect(Some(h), None, false);
            if (WM_MOUSEFIRST..=WM_MOUSELAST).contains(&m) {
                let _ = UpdateWindow(h); // draw now, so a fast mouse cannot starve the paint message
            }
        }
    }
    for t in todo {
        perform(h, t);
    }
    r.unwrap_or_else(|| unsafe { DefWindowProcW(h, m, w, l) })
}

fn perform(h: HWND, t: Todo) {
    with_app(|a| a.held(true));
    match t {
        Todo::Open => {
            if let Some(p) = shell::open_dialog(h) {
                with_app(|a| a.open(&p));
            }
        }
        Todo::SaveAs(suggest) => {
            if let Some(p) = shell::save_dialog(h, &suggest) {
                with_app(|a| match ext_of(&p).as_str() {
                    "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tif" | "tiff" => a.save(Some(p)),
                    e => a.say_for(&format!("Can't write .{e} files. Use jpg, png, webp, bmp or tif"), 5000),
                });
            }
        }
        Todo::Delete(p, forever) => {
            with_app(|a| a.stop()); // it holds the file open
            let ask = with_app(|a| a.bars[ERASE] == 0).unwrap_or(true);
            let ok = shell::delete(h, &p, forever, ask);
            with_app(|a| if ok { a.deleted(&p, forever) } else { a.say("Not deleted") });
        }
        Todo::Restore(p) => {
            let ok = shell::restore(&p);
            with_app(|a| a.restored(ok));
        }
        Todo::Full => {
            full_screen(h);
            with_app(|a| a.relayout()); // bars may be pinned in a window only
        }
        Todo::Export => {
            if let Some(p) = shell::settings_dialog(h, true) {
                let done = std::fs::write(&p, settings(h).unwrap_or_default());
                with_app(|a| a.say(&done.map_or_else(|e| format!("Not exported: {e}"), |_| "Settings exported".into())));
            }
        }
        Todo::Import => {
            if let Some(p) = shell::settings_dialog(h, false) {
                let text = std::fs::read_to_string(p).unwrap_or_default();
                with_app(|a| a.import(&text));
                remember(h);
            }
        }
        Todo::Place(r) => {
            let _ = unsafe { SetWindowPos(h, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE) };
        }
        Todo::Quit => {
            trace("closing");
            remember(h);
            let _ = unsafe { ShowWindow(h, SW_HIDE) };
            with_app(|a| a.stop());
            // The window is gone at once; a save still being written gets to finish.
            for t in with_app(|a| std::mem::take(&mut a.saves)).unwrap_or_default() {
                let _ = t.join();
            }
            if SAVED.lock().unwrap().iter().any(|s| s.result.is_err()) {
                // Come back with the edits; the waiting WM_SAVED says what went wrong.
                let _ = unsafe { ShowWindow(h, SW_SHOW) };
            } else {
                let _ = unsafe { DestroyWindow(h) };
            }
        }
    }
    with_app(|a| a.held(false));
    let _ = unsafe { InvalidateRect(Some(h), None, false) };
}

fn full_screen(h: HWND) {
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_STYLE);
        let frame = (WS_OVERLAPPEDWINDOW.0) as isize;
        let flags = SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOOWNERZORDER;
        if let Some(old) = with_app(|a| a.full.take()).flatten() {
            SetWindowLongPtrW(h, GWL_STYLE, style | frame);
            let _ = SetWindowPlacement(h, &old);
            let _ = SetWindowPos(h, None, 0, 0, 0, 0, flags | SWP_NOMOVE | SWP_NOSIZE);
            with_app(|a| a.hide_cursor = false);
        } else {
            let mut old = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetWindowPlacement(h, &mut old);
            let _ = GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut mi);
            with_app(|a| {
                a.full = Some(old);
                a.wake_cursor();
            });
            let r = mi.rcMonitor;
            SetWindowLongPtrW(h, GWL_STYLE, style & !frame);
            let _ = SetWindowPos(h, None, r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
        }
    }
}

fn settings(h: HWND) -> Option<String> {
    let mut p = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    let _ = unsafe { GetWindowPlacement(h, &mut p) };
    with_app(|a| {
        let p = a.full.unwrap_or(p);
        let r = p.rcNormalPosition;
        Settings {
            max: p.showCmd == SW_SHOWMAXIMIZED.0 as u32 || p.flags.contains(WPF_RESTORETOMAXIMIZED),
            rect: [r.left, r.top, r.right, r.bottom],
            sort: a.sort,
            flip: a.flip,
            bars: a.bars,
            info: a.info,
            backdrop: a.backdrop,
            volume: a.volume,
        }
        .text()
    })
}

fn remember(h: HWND) {
    if let Some(s) = settings(h) {
        let f = Settings::file();
        let _ = std::fs::create_dir_all(f.parent().unwrap());
        let _ = std::fs::write(f, s);
    }
}

/// Saves are joined and settings written. A normal exit can wait seconds for a codec that is still loading.
fn gone() {
    trace("gone");
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), 0) };
}

fn main() {
    let arg = std::env::args_os().nth(1);
    match arg.as_ref().and_then(|a| a.to_str()) {
        Some("--register") => std::process::exit(!shell::register() as i32),
        Some("--unregister") => return shell::unregister(),
        _ => {}
    }
    trace("main");
    let file = arg.map(PathBuf::from).map(|p| std::path::absolute(&p).unwrap_or(p));
    // Start decoding before there is even a window.
    let photos = Pool::new(3, WM_PHOTO, shell::load_photo);
    if let Some(f) = file.as_ref().filter(|f| !f.is_dir()) {
        photos.want(vec![f.clone()]);
    }
    let set = std::fs::read_to_string(Settings::file());
    let (first, set) = (set.is_err(), Settings::parse(&set.unwrap_or_default()));
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: inst,
            hIcon: LoadIconW(Some(inst), PCWSTR(1 as *const u16)).unwrap_or_default(),
            lpszClassName: w!("LeoView"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let [l, t, r, b] = set.rect;
        let known = r - l > 200 && b - t > 150;
        let (x, y, cw, ch) = if known { (l, t, r - l, b - t) } else { (CW_USEDEFAULT, CW_USEDEFAULT, 1280, 800) };
        let h = CreateWindowExW(WINDOW_EX_STYLE(0), w!("LeoView"), w!("LeoView"), WS_OVERLAPPEDWINDOW, x, y, cw, ch, None, None, Some(inst), None)
            .expect("window");
        let dark = windows::core::BOOL(1);
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        DragAcceptFiles(h, true);
        WINDOW.store(h.0 as isize, Ordering::Release);
        photos.attach(h);
        let thumbs = Pool::new(3, WM_THUMB, shell::thumbnail);
        thumbs.attach(h);
        let s = GetDpiForWindow(h) as f32 / 96.;
        let mut app = App {
            hwnd: h,
            c: Canvas::new(1, 1, s),
            s,
            photos,
            thumbs,
            dir: PathBuf::new(),
            dir_time: None,
            files: vec![],
            idx: 0,
            step: 1,
            sort: set.sort,
            flip: set.flip,
            target: None,
            doc: None,
            error: None,
            kept: HashMap::new(),
            zoom: 1.,
            cx: 0.,
            cy: 0.,
            fit: true,
            lock: false,
            glide: None,
            last_tick: Instant::now(),
            sel: None,
            menu: None,
            drag: Drag::None,
            arm: false,
            ratio: 0,
            mouse: (-1, -1),
            tracking: false,
            wheel: 0.,
            over: Hit::Picture,
            tools: false,
            near: false,
            fade: 0.,
            filters: false,
            bars: set.bars,
            info: set.info,
            help: false,
            help_y: 0,
            compare: false,
            backdrop: set.backdrop,
            toast: None,
            delete_ready: None,
            binned: None,
            left_at: HashMap::new(),
            slides: false,
            leaving: false,
            full: None,
            hide_cursor: false,
            rs: fir::Resizer::new(),
            scaled: vec![],
            base: vec![],
            geo: Geo::default(),
            painted: None,
            monitor: HMONITOR::default(),
            screen_colours: None,
            chips: None,
            icons: vec![],
            map: None,
            saves: vec![],
            replacing: vec![],
            playing: false,
            player: None,
            play_id: 0,
            volume: set.volume,
            mute: false,
            speed: 1.,
            parts: [(false, 0.); 3],
            near_rate: false,
            repeat: false,
            todo: vec![],
            dirty: false,
        };
        app.match_screen(true);
        trace("window");
        if let Some(f) = &file {
            // A normal photo is ready within this wait, so the very first frame already shows it.
            app.photos.wait(f, Duration::from_millis(if f.is_dir() { 0 } else { 250 }));
            app.open(f);
        }
        if first && file.is_some() {
            app.say_for("Right-click for the menu, bottom edge for tools, F1 for every shortcut", 7000);
        }
        trace("decoded");
        APP.with(|a| *a.borrow_mut() = Some(app));
        let _ = ShowWindow(h, if set.max { SW_SHOWMAXIMIZED } else { SW_SHOW });
        let _ = UpdateWindow(h);

        let mut m = MSG::default();
        loop {
            if with_app(|a| a.moving()).unwrap_or(false) {
                // Something is gliding: one frame per screen refresh, and only until it settles.
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    if m.message == WM_QUIT {
                        gone();
                    }
                    DispatchMessageW(&m);
                }
                if with_app(|a| a.tick()).unwrap_or(true) {
                    let _ = InvalidateRect(Some(h), None, false);
                    let _ = UpdateWindow(h);
                }
                let _ = DwmFlush();
            } else {
                if !GetMessageW(&mut m, None, 0, 0).as_bool() {
                    gone();
                }
                DispatchMessageW(&m);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_lands_on_100_and_on_fit() {
        assert_eq!(zoom_step(0.9, 1., 0.3), (1., false));
        assert_eq!(zoom_step(1., 1., 0.3).0, 1.25);
        assert_eq!(zoom_step(1.1, -1., 0.3).0, 1.);
        assert_eq!(zoom_step(0.33, -1., 0.3), (0.3, true));
        assert!(zoom_step(0.3, -1., 0.3).0 < 0.3);
        assert!(zoom_step(1e9, 5., 0.3).0 <= 64.);
    }

    #[test]
    fn zooming_keeps_the_cursor_on_the_same_spot() {
        // 80 px right of the middle: from 0.5x to 4x the picture point there must not move.
        let (a, o) = ([0.5, 300., 200.], 80.);
        let spot = |v: View| v[1] + o / v[0];
        let b = [4., 300. + o / 0.5 - o / 4., 200.];
        for z in [0.5, 0.7, 1., 2.5, 4.] {
            assert!((spot(along(a, b, z)) - spot(a)).abs() < 1e-9);
        }
        assert_eq!(along(a, b, 4.), b);
    }

    #[test]
    fn unsaved_edits_are_known() {
        let e = Edit { ops: vec![Op::Turn(6)], ..Default::default() };
        let mut h = History::default();
        assert!(!h.loose());
        h.now = e.clone();
        assert!(h.loose());
        h.safe = Some(e.clone());
        assert!(!h.loose());
        (h.safe, h.saved) = (None, Some((e, "a_edit.jpg".into())));
        assert!(!h.loose());
        h.now.ops.push(Op::Turn(6));
        assert!(h.loose());
    }

    #[test]
    fn moving_a_full_size_selection_survives_rounding() {
        let over = 100. + 1e-13; // one rounding step wider than the picture
        let s = shift_by([0., 0., over, over], (5., -5.), (100., 100.));
        assert!(s[0].abs() < 1e-9 && s[1].abs() < 1e-9);
        assert_eq!(shift_by([10., 10., 20., 20.], (500., -500.), (100., 100.)), [90., 0., 100., 10.]);
    }

    #[test]
    fn selection_stays_inside_and_in_shape() {
        let size = (100., 60.);
        for x in 0..40 {
            let at = x as f64 * 0.37;
            let r = snap([at, 3.2, at + 20.3, 23.5], size);
            assert!(r.w == r.h && r.x + r.w <= 100 && r.y + r.h <= 60);
        }
        assert_eq!(stretch((10., 10.), (50., 30.), None, size), [10., 10., 50., 30.]);
        assert_eq!(stretch((50., 30.), (-20., 90.), None, size), [0., 30., 50., 60.]);
        for p in [(95., 55.), (0., 0.), (99., 1.), (5., 59.)] {
            for r in [1., 16. / 9., 9. / 16.] {
                let s = stretch((40., 30.), p, Some(r), size);
                assert!(s[0] >= -1e-9 && s[1] >= -1e-9 && s[2] <= 100. + 1e-9 && s[3] <= 60. + 1e-9, "{s:?}");
                assert!(((s[2] - s[0]) / (s[3] - s[1]) - r).abs() < 1e-6, "{s:?} {r}");
            }
        }
        // Edges move alone, corners move both, and pulling past the far side flips over.
        let s = [20., 20., 60., 40.];
        assert_eq!(pull(s, 4, (80., 5.), None, size), [20., 20., 80., 40.]);
        assert_eq!(pull(s, 2, (0., 10.), None, size), [20., 10., 60., 40.]);
        assert_eq!(pull(s, 3, (10., 10.), None, size), [10., 10., 60., 40.]);
        assert_eq!(pull(s, 1, (90., 0.), None, size), [60., 20., 90., 40.]);
        let q = pull(s, 4, (50., 0.), Some(1.), size);
        assert!((q[2] - q[0] - (q[3] - q[1])).abs() < 1e-6);
        assert_eq!(shrink([0., 0., 100., 60.], 1.), [20., 0., 80., 60.]);
    }

    #[test]
    fn edits_replay_the_same_after_undo() {
        let px = (0..40 * 30u32).flat_map(|i| [(i % 40) as u8, (i / 40) as u8, 0, 255]).collect();
        let src = Arc::new(Img::new(40, 30, px));
        let mut d = Doc {
            path: None, src: src.clone(), cur: src.clone(), exif: None, bytes: 0, modified: None,
            hist: History::default(), stats: None, stamp: 0, frames: vec![], frame: 0, song: vec![],
        };
        let a = Edit { ops: vec![Op::Crop(R { x: 5, y: 5, w: 20, h: 10 })], ..Default::default() };
        let b = Edit { ops: vec![a.ops[0], Op::Turn(6)], ..Default::default() };
        d.set(a.clone());
        d.set(b.clone());
        let twice = d.cur.px.clone();
        assert_eq!((d.cur.w, d.cur.h), (10, 20));
        d.set(a);
        assert_eq!((d.cur.w, d.cur.h), (20, 10));
        d.set(Edit::default());
        assert_eq!(d.cur.px, src.px);
        d.set(b);
        assert_eq!(d.cur.px, twice);
    }

    #[test]
    fn files_sort_like_explorer_and_settings_survive() {
        let e = |n: &str, t: u64| Entry { path: n.into(), modified: SystemTime::UNIX_EPOCH + Duration::from_secs(t), created: SystemTime::UNIX_EPOCH, size: 100 - t };
        let mut v = vec![e("a10.jpg", 1), e("a2.jpg", 3), e("a1.jpg", 2)];
        let names = |v: &[Entry]| v.iter().map(|e| e.path.display().to_string()).collect::<Vec<_>>();
        sort_files(&mut v, Sort::Name, false);
        assert_eq!(names(&v), ["a1.jpg", "a2.jpg", "a10.jpg"]);
        sort_files(&mut v, Sort::Date, false);
        assert_eq!(names(&v), ["a2.jpg", "a1.jpg", "a10.jpg"]);
        let s = Settings { max: false, rect: [-5, 10, 900, 700], sort: Sort::Name, flip: true, bars: [3, 2, 1, 0, 2, 1, 1], info: true, backdrop: 3, volume: 35 };
        assert_eq!(Settings::parse(&s.text()), s);
        assert!(Settings::parse("window=1,2\nbackdrop=99\njunk").max);
        assert_eq!(Settings::parse("bars=9,1,x").bars, [0, 1, 0, 0, 0, 0, 0]);
        assert!(same(Path::new("C:/A/Фото.JPG"), Path::new("c:/a/фото.jpg")) && !same(Path::new("a.jpg"), Path::new("b.jpg")));
    }
}
