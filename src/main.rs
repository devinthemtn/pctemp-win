#![windows_subsystem = "windows"]

mod sensors;
mod update;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sensors::{Readings, Shared};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

/// Single-row layout (96-DPI pixels): one column per reading.
const ROW_COL_W: i32 = 70;
const ROW_PAD: i32 = 8;
const ROW_GAP: i32 = 8;
const ROW_H: i32 = 26;
/// Corner radius of the Rounded style (96-DPI pixels). Windows' own small rounding is about 4.
const ROUND_ROW_R: i32 = 11;
/// Drawn round the Rounded style, close to the border Windows 11 gives the single row.
const ROUND_ROW_BORDER: COLORREF = rgb(72, 72, 82);
const ALPHA: u8 = 235;
const TIMER_ID: usize = 1;
const REFRESH: Duration = Duration::from_secs(2);

const CMD_TOPMOST: usize = 1;
const CMD_EXIT: usize = 2;
const CMD_START_LHM: usize = 3;
const CMD_LOCATE_LHM: usize = 4;
const CMD_UPDATE: usize = 5;
/// Posted by the update thread when it has an `update::Outcome` in `UPDATE_RESULT`.
const WM_APP_UPDATE: u32 = WM_APP + 1;
/// Shape submenu: CMD_STYLE + Style::id().
const CMD_STYLE: usize = 10;
/// Show submenu: CMD_SHOW + index in Metric::ALL.
const CMD_SHOW: usize = 30;

const BG: COLORREF = rgb(24, 24, 28);
const FG_DIM: COLORREF = rgb(150, 150, 160);
/// Values that have no good or bad, like network speed.
const FG_PLAIN: COLORREF = rgb(205, 205, 215);
const OK: COLORREF = rgb(110, 220, 140);
const WARM: COLORREF = rgb(245, 185, 70);
const HOT: COLORREF = rgb(245, 90, 80);

/// Space between two outlines (96-DPI pixels).
const SHAPE_GAP: i32 = 4;
/// Pen width; the window region clips the outer half, so about half of it shows.
const SHAPE_PEN: i32 = 3;
const SHAPE_STROKE: COLORREF = rgb(109, 40, 217); // #6d28d9, as in the kat* app icons
const SHAPE_BG: COLORREF = rgb(26, 27, 38); // #1a1b26

static TEMPS: OnceLock<Shared> = OnceLock::new();
static TOPMOST: AtomicBool = AtomicBool::new(true);
/// Current `Style::id()`.
static STYLE: AtomicU8 = AtomicU8::new(0);
/// Readings ticked in the Show menu, one `Metric::bit()` each.
static SHOWN: AtomicU32 = AtomicU32::new(DEFAULT_SHOWN);
/// (width, height, style) the window shape was last built for.
/// A check or download is running; the menu item is greyed out meanwhile.
static UPDATING: AtomicBool = AtomicBool::new(false);
static UPDATE_RESULT: Mutex<Option<update::Outcome>> = Mutex::new(None);

static LAST_SHAPE: Mutex<Option<(i32, i32, Style)>> = Mutex::new(None);

fn style() -> Style {
    Style::from_id(STYLE.load(Ordering::Relaxed))
}

fn shown() -> u32 {
    SHOWN.load(Ordering::Relaxed)
}

fn readings() -> Option<Readings> {
    TEMPS.get().and_then(|t| *t.lock().unwrap())
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Warm and hot thresholds in °C. GPUs throttle sooner than CPUs, so theirs are lower.
#[derive(Clone, Copy)]
struct Thresholds {
    warm: f32,
    hot: f32,
}

const CPU_LIMITS: Thresholds = Thresholds { warm: 70.0, hot: 85.0 };
const GPU_LIMITS: Thresholds = Thresholds { warm: 65.0, hot: 80.0 };
/// NVMe drives start throttling around 70 °C.
const DISK_LIMITS: Thresholds = Thresholds { warm: 55.0, hot: 70.0 };
/// Percent busy (CPU and GPU load).
const LOAD_LIMITS: Thresholds = Thresholds { warm: 75.0, hot: 95.0 };
/// Percent full (memory and disk).
const FULL_LIMITS: Thresholds = Thresholds { warm: 85.0, hot: 95.0 };
/// Percent of battery *used*, so 20% charge is full amber and 10% full red.
const BATTERY_LIMITS: Thresholds = Thresholds { warm: 80.0, hot: 90.0 };

/// How far (°C, or percentage points) below `warm` the green starts fading towards amber.
const FADE_IN: f32 = 10.0;

/// Mixes two colours: `f` = 0 gives `a`, 1 gives `b`.
fn blend(a: COLORREF, b: COLORREF, f: f32) -> COLORREF {
    let f = f.clamp(0.0, 1.0);
    let ch = |c: COLORREF, shift: u32| ((c.0 >> shift) & 0xFF) as f32;
    let mix = |shift| (ch(a, shift) + (ch(b, shift) - ch(a, shift)) * f).round() as u8;
    rgb(mix(0), mix(8), mix(16))
}

/// Green until `warm - FADE_IN`, fades to full amber at `warm`, then to full red at `hot`.
fn temp_color(t: f32, limits: Thresholds) -> COLORREF {
    let Thresholds { warm, hot } = limits;
    if t >= warm {
        blend(WARM, HOT, (t - warm) / (hot - warm))
    } else {
        blend(OK, WARM, (t - (warm - FADE_IN)) / FADE_IN)
    }
}

// ---------- readings ----------

/// The readings the Show menu offers, in column order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Metric {
    CpuTemp,
    GpuTemp,
    CpuLoad,
    GpuLoad,
    MemUsed,
    DiskFree,
    DiskTemp,
    Battery,
    NetDown,
    LocalTime,
    UtcTime,
}

/// CPU and GPU temperature, as before the Show menu existed.
const DEFAULT_SHOWN: u32 = 0b11;

impl Metric {
    const ALL: [Metric; 11] = [
        Metric::CpuTemp,
        Metric::GpuTemp,
        Metric::CpuLoad,
        Metric::GpuLoad,
        Metric::MemUsed,
        Metric::DiskFree,
        Metric::DiskTemp,
        Metric::Battery,
        Metric::NetDown,
        Metric::LocalTime,
        Metric::UtcTime,
    ];

    fn index(self) -> usize {
        Self::ALL.iter().position(|&m| m == self).unwrap()
    }

    /// Saved in pos.txt, so the order of ALL must not change.
    fn bit(self) -> u32 {
        1 << self.index()
    }

    /// Short, so it fits in the smallest shape.
    fn label(self) -> &'static str {
        match self {
            Metric::CpuTemp => "CPU",
            Metric::GpuTemp => "GPU",
            Metric::CpuLoad => "LOAD",
            Metric::GpuLoad => "GPU%",
            Metric::MemUsed => "RAM",
            Metric::DiskFree => "FREE",
            Metric::DiskTemp => "DISK",
            Metric::Battery => "BAT",
            Metric::NetDown => "NET",
            Metric::LocalTime => "TIME",
            Metric::UtcTime => "UTC",
        }
    }

    fn menu_name(self) -> PCWSTR {
        match self {
            Metric::CpuTemp => w!("CPU temperature"),
            Metric::GpuTemp => w!("GPU temperature"),
            Metric::CpuLoad => w!("CPU load"),
            Metric::GpuLoad => w!("GPU load"),
            Metric::MemUsed => w!("Memory used"),
            Metric::DiskFree => w!("Disk free space"),
            Metric::DiskTemp => w!("Disk temperature"),
            Metric::Battery => w!("Battery charge"),
            Metric::NetDown => w!("Network download"),
            Metric::LocalTime => w!("Current time"),
            Metric::UtcTime => w!("UTC time"),
        }
    }

    fn reading(self, r: &Readings) -> Option<f32> {
        match self {
            Metric::CpuTemp => r.cpu_temp,
            Metric::GpuTemp => r.gpu_temp,
            Metric::CpuLoad => r.cpu_load,
            Metric::GpuLoad => r.gpu_load,
            Metric::MemUsed => r.mem_used,
            Metric::DiskFree => r.disk_free,
            Metric::DiskTemp => r.disk_temp,
            Metric::Battery => r.battery,
            Metric::NetDown => r.net_down,
            Metric::LocalTime | Metric::UtcTime => None,
        }
    }

    /// Minutes since midnight for the clocks; they don't come from LHM.
    fn minutes(self, clock: &Clock) -> Option<u16> {
        match self {
            Metric::LocalTime => Some(clock.local),
            Metric::UtcTime => Some(clock.utc),
            _ => None,
        }
    }

    /// The value as shown, at most about five characters, and its colour.
    fn display(self, v: f32, r: &Readings) -> (String, COLORREF) {
        let temp = |limits| (format!("{v:.0}°C"), temp_color(v, limits));
        let pct = |limits| (format!("{v:.0}%"), temp_color(v, limits));
        match self {
            Metric::CpuTemp => temp(CPU_LIMITS),
            Metric::GpuTemp => temp(GPU_LIMITS),
            Metric::DiskTemp => temp(DISK_LIMITS),
            Metric::CpuLoad | Metric::GpuLoad => pct(LOAD_LIMITS),
            Metric::MemUsed => pct(FULL_LIMITS),
            Metric::Battery => (format!("{v:.0}%"), temp_color(100.0 - v, BATTERY_LIMITS)),
            Metric::DiskFree => {
                // Coloured by how full the drive is, not by the GB left.
                let color = r.disk_used.map_or(FG_PLAIN, |used| temp_color(used, FULL_LIMITS));
                (format_gb(v), color)
            }
            Metric::NetDown => (format_speed(v), FG_PLAIN),
            Metric::LocalTime | Metric::UtcTime => (format_clock(v as u16), FG_PLAIN),
        }
    }
}

/// The time of day, local and UTC, in minutes since midnight.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Clock {
    local: u16,
    utc: u16,
}

fn clock_now() -> Clock {
    let minutes = |t: SYSTEMTIME| t.wHour * 60 + t.wMinute;
    unsafe { Clock { local: minutes(GetLocalTime()), utc: minutes(GetSystemTime()) } }
}

/// 24-hour 09:05
fn format_clock(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60 % 24, minutes % 60)
}

/// 3.4G, 34G, 1.2T
fn format_gb(gb: f32) -> String {
    match gb {
        g if g < 10.0 => format!("{g:.1}G"),
        g if g < 1000.0 => format!("{g:.0}G"),
        g => format!("{:.1}T", g / 1024.0),
    }
}

/// Bytes per second as 0K, 778K, 1.2M, 35M.
fn format_speed(bps: f32) -> String {
    let k = bps / 1024.0;
    match k {
        k if k < 1000.0 => format!("{k:.0}K"),
        k if k < 10.0 * 1024.0 => format!("{:.1}M", k / 1024.0),
        k => format!("{:.0}M", k / 1024.0),
    }
}

/// One column or outline: its label and, if there is a reading, the value and colour.
#[derive(Debug, PartialEq)]
struct Cell {
    label: &'static str,
    value: Option<(String, COLORREF)>,
}

/// Stands in for every LHM reading when LHM can't be reached.
const LHM_LABEL: &str = "LHM";

/// What to draw for the ticked readings. A ticked reading this PC doesn't have (no GPU,
/// no battery) is left out, except the CPU temperature, which shows "--" so the widget
/// never ends up empty. Without LHM a single "LHM" cell replaces the LHM readings; the
/// clocks still show.
fn cells(shown: u32, state: Option<Readings>, clock: &Clock) -> Vec<Cell> {
    let ticked: Vec<Metric> = Metric::ALL.into_iter().filter(|m| shown & m.bit() != 0).collect();
    let mut out = Vec::new();
    if state.is_none() {
        out.push(Cell { label: LHM_LABEL, value: None });
    }
    for &m in &ticked {
        let cell = |value| Cell { label: m.label(), value };
        if let Some(min) = m.minutes(clock) {
            out.push(cell(Some(m.display(min as f32, &state.unwrap_or_default()))));
            continue;
        }
        let Some(r) = &state else { continue };
        match m.reading(r) {
            Some(v) => out.push(cell(Some(m.display(v, r)))),
            None if m == Metric::CpuTemp => out.push(cell(None)),
            None => {}
        }
    }
    if out.is_empty() {
        let first = ticked.first().copied().unwrap_or(Metric::CpuTemp);
        out.push(Cell { label: first.label(), value: None });
    }
    out
}

// ---------- position persistence ----------

fn settings_dir() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from(std::env::var_os("APPDATA")?).join("PcTemp"))
}

fn settings_path() -> Option<std::path::PathBuf> {
    Some(settings_dir()?.join("pos.txt"))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Settings {
    x: i32,
    y: i32,
    topmost: bool,
    style: Style,
    shown: u32,
}

/// `x y topmost style shown`; older files may stop earlier.
fn parse_settings(text: &str) -> Option<Settings> {
    let mut it = text.split_whitespace();
    let x = it.next()?.parse().ok()?;
    let y = it.next()?.parse().ok()?;
    let topmost = it.next().map(|v| v != "0").unwrap_or(true);
    let style = Style::from_id(it.next().and_then(|v| v.parse().ok()).unwrap_or(0));
    let shown = it.next().and_then(|v| v.parse().ok()).filter(|&b| b != 0).unwrap_or(DEFAULT_SHOWN);
    Some(Settings { x, y, topmost, style, shown })
}

fn load_settings() -> Option<Settings> {
    parse_settings(&std::fs::read_to_string(settings_path()?).ok()?)
}

fn save_settings(hwnd: HWND) {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
        return;
    }
    if let Some(path) = settings_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let top = TOPMOST.load(Ordering::Relaxed) as u8;
        let _ = std::fs::write(path, format!("{} {} {} {} {}", r.left, r.top, top, style().id(), shown()));
    }
}

fn point_on_screen(x: i32, y: i32) -> bool {
    unsafe { !MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL).is_invalid() }
}

// ---------- LibreHardwareMonitor launching ----------

const LHM_EXE: &str = "LibreHardwareMonitor.exe";

fn lhm_path_file() -> Option<std::path::PathBuf> {
    Some(settings_dir()?.join("lhm.txt"))
}

fn save_lhm_path(path: &std::path::Path) {
    if let Some(file) = lhm_path_file() {
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(file, path.to_string_lossy().as_bytes());
    }
}

/// Saved path first, then the usual places LHM ends up in.
fn find_lhm() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let saved = lhm_path_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .map(|s| PathBuf::from(s.trim()));
    let mut candidates: Vec<PathBuf> = saved.into_iter().collect();
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)) {
        candidates.push(dir.join(LHM_EXE));
        candidates.push(dir.join("LibreHardwareMonitor").join(LHM_EXE));
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(var).map(PathBuf::from) {
            candidates.push(base.join("LibreHardwareMonitor").join(LHM_EXE));
            candidates.push(base.join("Programs").join("LibreHardwareMonitor").join(LHM_EXE));
        }
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    // winget: %LOCALAPPDATA%\Microsoft\WinGet\Packages\LibreHardwareMonitor.LibreHardwareMonitor_*\
    let packages = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Microsoft\\WinGet\\Packages");
    std::fs::read_dir(packages)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("LibreHardwareMonitor"))
        .map(|e| e.path().join(LHM_EXE))
        .find(|p| p.is_file())
}

/// Asks the user where LibreHardwareMonitor.exe is.
fn pick_lhm(hwnd: HWND) -> Option<std::path::PathBuf> {
    let mut buf = [0u16; 1024];
    let filter: Vec<u16> = "LibreHardwareMonitor\0LibreHardwareMonitor.exe\0Programs (*.exe)\0*.exe\0\0"
        .encode_utf16()
        .collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: windows::core::PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: w!("Locate LibreHardwareMonitor.exe"),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if !unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let path = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    save_lhm_path(&path);
    Some(path)
}

/// Starts LHM elevated (it needs admin to read the sensors); Windows shows the UAC prompt.
fn start_lhm(hwnd: HWND) {
    let Some(path) = find_lhm().or_else(|| pick_lhm(hwnd)) else { return };
    let file = wide(&path.to_string_lossy());
    let dir = path.parent().map(|d| wide(&d.to_string_lossy())).unwrap_or_else(|| wide(""));
    let result = unsafe {
        ShellExecuteW(Some(hwnd), w!("runas"), PCWSTR(file.as_ptr()), PCWSTR::null(), PCWSTR(dir.as_ptr()), SW_SHOWNORMAL)
    };
    // Values <= 32 are errors. A cancelled UAC prompt (ERROR_CANCELLED) is not worth a message.
    let code = result.0 as isize;
    if code <= 32 && unsafe { GetLastError() } != ERROR_CANCELLED {
        let msg = wide(&format!("Could not start {}\n(error {code})", path.display()));
        unsafe { MessageBoxW(Some(hwnd), PCWSTR(msg.as_ptr()), w!("PC Temp"), MB_OK | MB_ICONWARNING) };
    }
}

// ---------- shapes ----------

/// How the temperatures are shown: the plain row, or one outline per sensor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Row,
    Cat,
    Oval,
    Flame,
    Heart,
    Skunk,
    /// The single row with much rounder corners.
    Rounded,
}

impl Style {
    /// Saved by position, so new shapes go at the end.
    const ALL: [Style; 7] =
        [Style::Row, Style::Cat, Style::Oval, Style::Flame, Style::Heart, Style::Skunk, Style::Rounded];

    /// Saved in pos.txt as this number; 1 = Cat keeps the earlier on/off cat flag working.
    fn id(self) -> u8 {
        Self::ALL.iter().position(|&s| s == self).unwrap() as u8
    }

    fn from_id(id: u8) -> Style {
        Self::ALL.get(id as usize).copied().unwrap_or(Style::Row)
    }

    fn menu_name(self) -> PCWSTR {
        match self {
            Style::Row => w!("Single row"),
            Style::Cat => w!("Cat"),
            Style::Oval => w!("Oval"),
            Style::Flame => w!("Flame"),
            Style::Heart => w!("Heart"),
            Style::Skunk => w!("Skunk"),
            Style::Rounded => w!("Rounded rectangle"),
        }
    }

    fn outline(self) -> Option<&'static Outline> {
        match self {
            Style::Row => None,
            Style::Cat => Some(&CAT),
            Style::Oval => Some(&OVAL),
            Style::Flame => Some(&FLAME),
            Style::Heart => Some(&HEART),
            Style::Skunk => Some(&SKUNK),
            // Laid out like the single row; only the window's corners differ.
            Style::Rounded => None,
        }
    }
}

enum Seg {
    Line(i32, i32),
    Bez([(i32, i32); 3]),
}

/// A closed outline drawn once per sensor, with the text bands inside it.
struct Outline {
    start: (i32, i32),
    segs: &'static [Seg],
    /// Bounding box of the path in its own units: x0, y0, width, height.
    bbox: (i32, i32, i32, i32),
    /// Size of one outline in 96-DPI pixels (same aspect ratio as `bbox`).
    size: (i32, i32),
    /// Where the label and value go: left, top, right, bottom in percent of the cell.
    label: (i32, i32, i32, i32),
    value: (i32, i32, i32, i32),
}

/// The cat head from the kat* app icons (appicon.svg, 1024 viewBox).
const CAT: Outline = Outline {
    start: (512, 846),
    segs: &[
        Seg::Bez([(330, 846), (208, 756), (208, 606)]),
        Seg::Bez([(208, 520), (230, 452), (262, 404)]),
        Seg::Line(248, 196), // left ear tip
        Seg::Line(420, 312),
        Seg::Bez([(450, 304), (480, 300), (512, 300)]),
        Seg::Bez([(544, 300), (574, 304), (604, 312)]),
        Seg::Line(776, 196), // right ear tip
        Seg::Line(762, 404),
        Seg::Bez([(794, 452), (816, 520), (816, 606)]),
        Seg::Bez([(816, 756), (694, 846), (512, 846)]),
    ],
    bbox: (208, 196, 608, 650),
    size: (40, 43),
    // Label at the top of the head, just under the dip between the ears (y 300).
    label: (0, 16, 100, 38),
    value: (0, 42, 100, 84),
};

/// An ellipse from four Béziers (control points at 0.55 of the radii).
const OVAL: Outline = Outline {
    start: (50, 64),
    segs: &[
        Seg::Bez([(22, 64), (0, 50), (0, 32)]),
        Seg::Bez([(0, 14), (22, 0), (50, 0)]),
        Seg::Bez([(78, 0), (100, 14), (100, 32)]),
        Seg::Bez([(100, 50), (78, 64), (50, 64)]),
    ],
    bbox: (0, 0, 100, 64),
    size: (52, 33),
    label: (0, 12, 100, 42),
    value: (0, 40, 100, 86),
};

/// A flame: round base, a flicker on the left, the tip leaning right.
const FLAME: Outline = Outline {
    start: (50, 130),
    segs: &[
        Seg::Bez([(20, 130), (0, 110), (0, 82)]),
        Seg::Bez([(0, 55), (18, 40), (28, 20)]), // left flicker
        Seg::Bez([(30, 35), (36, 42), (42, 44)]),
        Seg::Bez([(40, 28), (46, 12), (58, 0)]), // tip
        Seg::Bez([(60, 22), (72, 34), (84, 48)]),
        Seg::Bez([(95, 60), (100, 72), (100, 84)]),
        Seg::Bez([(100, 110), (80, 130), (50, 130)]),
    ],
    bbox: (0, 0, 100, 130),
    size: (40, 52),
    label: (0, 44, 100, 62),
    value: (0, 62, 100, 90),
};

/// A heart: two lobes on top, point at the bottom.
const HEART: Outline = Outline {
    start: (50, 90),
    segs: &[
        Seg::Bez([(20, 68), (0, 50), (0, 28)]),
        Seg::Bez([(0, 12), (12, 0), (27, 0)]),
        Seg::Bez([(38, 0), (46, 6), (50, 16)]), // dip between the lobes
        Seg::Bez([(54, 6), (62, 0), (73, 0)]),
        Seg::Bez([(88, 0), (100, 12), (100, 28)]),
        Seg::Bez([(100, 50), (80, 68), (50, 90)]),
    ],
    bbox: (0, 0, 100, 90),
    size: (46, 41),
    label: (0, 18, 100, 40),
    value: (0, 37, 100, 64),
};

/// A skunk walking left, traced from a line drawing: pointed snout, small round ear,
/// long arched back, four legs, and a short, fluffy tail that curls over to the right.
/// The label sits in the tail plume, the value in the body.
const SKUNK: Outline = Outline {
    start: (55, 428), // nose
    segs: &[
        Seg::Bez([(60, 400), (90, 360), (130, 335)]),
        Seg::Bez([(128, 318), (145, 310), (158, 318)]),
        Seg::Bez([(170, 324), (172, 334), (168, 342)]),
        Seg::Bez([(230, 318), (320, 300), (420, 288)]),
        Seg::Bez([(480, 282), (540, 288), (580, 305)]),
        Seg::Bez([(552, 296), (536, 282), (538, 266)]),
        Seg::Bez([(522, 256), (518, 238), (526, 224)]),
        Seg::Bez([(514, 210), (518, 190), (534, 182)]),
        Seg::Bez([(542, 164), (570, 152), (598, 152)]),
        Seg::Bez([(612, 138), (636, 132), (652, 138)]),
        Seg::Bez([(664, 126), (690, 122), (708, 130)]),
        Seg::Bez([(724, 122), (752, 124), (766, 136)]),
        Seg::Bez([(782, 132), (796, 140), (800, 152)]),
        Seg::Bez([(818, 150), (834, 162), (834, 178)]),
        Seg::Bez([(850, 186), (858, 206), (848, 222)]),
        Seg::Bez([(858, 236), (856, 256), (848, 271)]),
        Seg::Bez([(824, 268), (794, 258), (768, 250)]),
        Seg::Bez([(748, 244), (726, 244), (714, 254)]),
        Seg::Bez([(704, 264), (710, 288), (721, 302)]),
        Seg::Bez([(716, 335), (690, 360), (645, 395)]),
        Seg::Bez([(655, 440), (655, 500), (650, 540)]),
        Seg::Bez([(648, 570), (640, 590), (630, 600)]),
        Seg::Bez([(640, 610), (640, 625), (625, 628)]),
        Seg::Line(580, 628),
        Seg::Bez([(575, 620), (585, 610), (598, 605)]),
        Seg::Bez([(600, 580), (600, 560), (590, 545)]),
        Seg::Bez([(560, 560), (520, 575), (505, 590)]),
        Seg::Bez([(495, 600), (485, 605), (470, 610)]),
        Seg::Line(435, 612),
        Seg::Bez([(432, 600), (445, 595), (455, 592)]),
        Seg::Bez([(470, 575), (480, 560), (470, 530)]),
        Seg::Bez([(420, 535), (330, 535), (300, 530)]),
        Seg::Bez([(305, 565), (320, 600), (330, 618)]),
        Seg::Line(285, 620),
        Seg::Bez([(282, 610), (288, 604), (295, 602)]),
        Seg::Bez([(290, 580), (270, 560), (255, 545)]),
        Seg::Bez([(240, 565), (220, 590), (215, 600)]),
        Seg::Line(175, 602),
        Seg::Bez([(172, 595), (180, 588), (190, 585)]),
        Seg::Bez([(200, 560), (210, 520), (205, 495)]),
        Seg::Bez([(170, 470), (130, 455), (95, 450)]),
        Seg::Bez([(75, 448), (58, 440), (55, 428)]),
    ],
    bbox: (55, 122, 803, 506),
    size: (80, 50),
    label: (62, 6, 96, 30),
    value: (20, 42, 70, 76),
};

/// Maps a point of `o`'s path into `cell`, touching its edges (inclusive).
fn shape_point(o: &Outline, cell: &RECT, (x, y): (i32, i32)) -> POINT {
    let (x0, y0, bw, bh) = o.bbox;
    let w = (cell.right - cell.left - 1) as f32;
    let h = (cell.bottom - cell.top - 1) as f32;
    POINT {
        x: cell.left + ((x - x0) as f32 * w / bw as f32).round() as i32,
        y: cell.top + ((y - y0) as f32 * h / bh as f32).round() as i32,
    }
}

/// Adds one closed outline to the DC's open path (call between BeginPath and EndPath).
unsafe fn trace_shape(dc: HDC, o: &Outline, cell: &RECT) {
    unsafe {
        let p = shape_point(o, cell, o.start);
        let _ = MoveToEx(dc, p.x, p.y, None);
        for seg in o.segs {
            match seg {
                Seg::Line(x, y) => {
                    let p = shape_point(o, cell, (*x, *y));
                    let _ = LineTo(dc, p.x, p.y);
                }
                Seg::Bez(pts) => {
                    let pts = pts.map(|pt| shape_point(o, cell, pt));
                    let _ = PolyBezierTo(dc, &pts);
                }
            }
        }
        let _ = CloseFigure(dc);
    }
}

/// Cells for `n` outlines side by side, in client coordinates, at `dpi`.
fn shape_cells(o: &Outline, n: i32, dpi: i32) -> Vec<RECT> {
    let (w, h, gap) = (o.size.0 * dpi / 96, o.size.1 * dpi / 96, SHAPE_GAP * dpi / 96);
    (0..n)
        .map(|i| {
            let left = i * (w + gap);
            RECT { left, top: 0, right: left + w, bottom: h }
        })
        .collect()
}

/// Window size for the style and the number of cells.
fn window_size(style: Style, n: i32, dpi: i32) -> (i32, i32) {
    let (w, h) = match style.outline() {
        Some(o) => (n * o.size.0 + (n - 1) * SHAPE_GAP, o.size.1),
        None => (2 * ROW_PAD + n * ROW_COL_W + (n - 1) * ROW_GAP, ROW_H),
    };
    (w * dpi / 96, h * dpi / 96)
}

/// Row columns a cell takes: "LHM: no data" takes two.
fn row_span(c: &Cell) -> i32 {
    if c.label == LHM_LABEL { 2 } else { 1 }
}

/// How many columns (row) or outlines (shapes) the cells need.
fn cell_count(style: Style, cells: &[Cell]) -> i32 {
    match style.outline() {
        Some(_) => cells.len() as i32,
        None => cells.iter().map(row_span).sum(),
    }
}

/// Windows 11 draws a thin border and rounded corners around the window rectangle,
/// whatever its region. Keep them for the row; turn both off for the outlines, so
/// nothing but the shape shows.
fn set_frame(hwnd: HWND, framed: bool) {
    let corner = if framed { DWMWCP_ROUNDSMALL } else { DWMWCP_DONOTROUND };
    let border: u32 = if framed { DWMWA_COLOR_DEFAULT } else { DWMWA_COLOR_NONE };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border as *const _ as *const _,
            std::mem::size_of_val(&border) as u32,
        );
    }
}

/// Cuts the window to the outlines or the rounded bar, or removes the cut for the plain row.
fn apply_shape(hwnd: HWND, style: Style, n: i32) {
    set_frame(hwnd, style == Style::Row);
    unsafe {
        if style == Style::Rounded {
            let mut c = RECT::default();
            let _ = GetClientRect(hwnd, &mut c);
            let d = 2 * scale(hwnd, ROUND_ROW_R);
            // Regions leave out the right and bottom edges, hence the +1.
            let rgn = CreateRoundRectRgn(0, 0, c.right + 1, c.bottom + 1, d, d);
            if !rgn.is_invalid() {
                SetWindowRgn(hwnd, Some(rgn), true);
            }
            return;
        }
        let Some(o) = style.outline() else {
            SetWindowRgn(hwnd, None, true);
            return;
        };
        let dc = GetDC(Some(hwnd));
        let _ = BeginPath(dc);
        for cell in shape_cells(o, n, dpi_of(hwnd)) {
            trace_shape(dc, o, &cell);
        }
        let _ = EndPath(dc);
        let rgn = PathToRegion(dc);
        ReleaseDC(Some(hwnd), dc);
        if !rgn.is_invalid() {
            // The system owns the region from here on.
            SetWindowRgn(hwnd, Some(rgn), true);
        }
    }
}

// ---------- painting ----------

fn dpi_of(hwnd: HWND) -> i32 {
    unsafe { GetDpiForWindow(hwnd) }.max(96) as i32
}

fn scale(hwnd: HWND, v: i32) -> i32 {
    v * dpi_of(hwnd) / 96
}

unsafe fn make_font(hwnd: HWND, px: i32, bold: bool) -> HFONT {
    unsafe {
        CreateFontW(
            -scale(hwnd, px),
            0,
            0,
            0,
            if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}

unsafe fn draw_text(dc: HDC, text: &str, rect: &RECT, color: COLORREF, flags: DRAW_TEXT_FORMAT) {
    unsafe {
        SetTextColor(dc, color);
        let mut buf: Vec<u16> = text.encode_utf16().collect();
        let mut r = *rect;
        DrawTextW(dc, &mut buf, &mut r, flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
    }
}

unsafe fn paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);

        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let (w, h) = (client.right, client.bottom);

        // Double buffer to avoid flicker.
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem, bmp.into());

        match style().outline() {
            Some(o) => paint_shapes(hwnd, mem, &client, o),
            None => paint_row(hwnd, mem, &client),
        }

        let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);

        SelectObject(mem, old_bmp);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// One outline per reading, label and value inside it.
unsafe fn paint_shapes(hwnd: HWND, mem: HDC, client: &RECT, o: &Outline) {
    unsafe {
        let bg = CreateSolidBrush(SHAPE_BG);
        FillRect(mem, client, bg);
        let _ = DeleteObject(bg.into());
        SetBkMode(mem, TRANSPARENT);

        let cells = cells(shown(), readings(), &clock_now());

        let pen = CreatePen(PS_SOLID, scale(hwnd, SHAPE_PEN), SHAPE_STROKE);
        let old_pen = SelectObject(mem, pen.into());
        let label_font = make_font(hwnd, 8, false);
        let value_font = make_font(hwnd, 11, true);
        let old_font = SelectObject(mem, label_font.into());

        let rects = shape_cells(o, cells.len() as i32, dpi_of(hwnd));
        for (c, cell) in cells.into_iter().zip(rects) {
            let _ = BeginPath(mem);
            trace_shape(mem, o, &cell);
            let _ = EndPath(mem);
            let _ = StrokePath(mem);

            let (w, h) = (cell.right - cell.left, cell.bottom - cell.top);
            let band = |(l, t, r, b): (i32, i32, i32, i32)| RECT {
                left: cell.left + w * l / 100,
                top: cell.top + h * t / 100,
                right: cell.left + w * r / 100,
                bottom: cell.top + h * b / 100,
            };
            SelectObject(mem, label_font.into());
            draw_text(mem, c.label, &band(o.label), FG_DIM, DT_CENTER);
            SelectObject(mem, value_font.into());
            let (text, color) = c.value.unwrap_or_else(|| ("--".into(), FG_DIM));
            draw_text(mem, &text, &band(o.value), color, DT_CENTER);
        }

        SelectObject(mem, old_font);
        SelectObject(mem, old_pen);
        let _ = DeleteObject(label_font.into());
        let _ = DeleteObject(value_font.into());
        let _ = DeleteObject(pen.into());
    }
}

/// The single row (and the Rounded style): the readings side by side.
unsafe fn paint_row(hwnd: HWND, mem: HDC, client: &RECT) {
    unsafe {
        let (w, h) = (client.right, client.bottom);
        let bg = CreateSolidBrush(BG);
        FillRect(mem, client, bg);
        let _ = DeleteObject(bg.into());
        SetBkMode(mem, TRANSPARENT);

        let label_font = make_font(hwnd, 12, false);
        let value_font = make_font(hwnd, 15, true);
        let old_font = SelectObject(mem, label_font.into());

        let pad = scale(hwnd, ROW_PAD);
        let gap = scale(hwnd, ROW_GAP);

        // One row, one column per reading, so it fits in a title bar.
        let cols = cells(shown(), readings(), &clock_now());
        let n = cell_count(Style::Row, &cols);
        let col_w = (w - 2 * pad - gap * (n - 1)) / n;
        let mut col = 0;
        for c in cols {
            let span = row_span(&c);
            let left = pad + col * (col_w + gap);
            let cell = RECT { left, top: 0, right: left + span * col_w + (span - 1) * gap, bottom: h };
            col += span;
            SelectObject(mem, label_font.into());
            if c.label == LHM_LABEL {
                draw_text(mem, "LHM: no data", &cell, FG_DIM, DT_CENTER);
                continue;
            }
            draw_text(mem, c.label, &cell, FG_DIM, DT_LEFT);
            SelectObject(mem, value_font.into());
            let (text, color) = c.value.unwrap_or_else(|| ("--".into(), FG_DIM));
            draw_text(mem, &text, &cell, color, DT_RIGHT);
        }

        if style() == Style::Rounded {
            // A thin border along the cut, like the one Windows draws round the single row.
            let d = 2 * scale(hwnd, ROUND_ROW_R);
            let pen = CreatePen(PS_SOLID, scale(hwnd, 1), ROUND_ROW_BORDER);
            let old_pen = SelectObject(mem, pen.into());
            let old_brush = SelectObject(mem, GetStockObject(NULL_BRUSH));
            let _ = RoundRect(mem, 0, 0, w, h, d, d);
            SelectObject(mem, old_brush);
            SelectObject(mem, old_pen);
            let _ = DeleteObject(pen.into());
        }

        SelectObject(mem, old_font);
        let _ = DeleteObject(label_font.into());
        let _ = DeleteObject(value_font.into());
    }
}

/// Sizes the window for the current style and readings (e.g. one column or outline fewer
/// when there is no GPU), keeping the top-left corner in place, and rebuilds the window shape
/// when the size or mode changed.
fn fit_size(hwnd: HWND) {
    let style = style();
    // The clock only changes the text, not the size.
    let n = cell_count(style, &cells(shown(), readings(), &Clock::default()));
    let (w, h) = window_size(style, n, dpi_of(hwnd));
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() && (r.right - r.left != w || r.bottom - r.top != h) {
        // Grow to the right, but slide left rather than run off the screen.
        let mut x = r.left;
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if unsafe { GetMonitorInfoW(mon, &mut info) }.as_bool() && x + w > info.rcWork.right {
            x = (info.rcWork.right - w).max(info.rcWork.left);
        }
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = unsafe { SetWindowPos(hwnd, None, x, r.top, w, h, flags) };
    }
    let mut last = LAST_SHAPE.lock().unwrap();
    if *last != Some((w, h, style)) {
        apply_shape(hwnd, style, n);
        *last = Some((w, h, style));
    }
}

// ---------- menu ----------

unsafe fn show_menu(hwnd: HWND, x: i32, y: i32) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let top_flags = if TOPMOST.load(Ordering::Relaxed) { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(menu, MF_STRING, CMD_START_LHM, w!("Start LibreHardwareMonitor"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_LOCATE_LHM, w!("Locate LibreHardwareMonitor..."));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, top_flags, CMD_TOPMOST, w!("Always on top"));
        if let Ok(show) = CreatePopupMenu() {
            let ticked = shown();
            for m in Metric::ALL {
                let flags = if ticked & m.bit() != 0 { MF_STRING | MF_CHECKED } else { MF_STRING };
                let _ = AppendMenuW(show, flags, CMD_SHOW + m.index(), m.menu_name());
            }
            let _ = AppendMenuW(menu, MF_POPUP, show.0 as usize, w!("Show"));
        }
        if let Ok(shapes) = CreatePopupMenu() {
            let current = style();
            for s in Style::ALL {
                let flags = if s == current { MF_STRING | MF_CHECKED } else { MF_STRING };
                let _ = AppendMenuW(shapes, flags, CMD_STYLE + s.id() as usize, s.menu_name());
            }
            // The submenu is destroyed along with the menu.
            let _ = AppendMenuW(menu, MF_POPUP, shapes.0 as usize, w!("Shape"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let update_flags = if UPDATING.load(Ordering::Relaxed) { MF_STRING | MF_GRAYED } else { MF_STRING };
        let _ = AppendMenuW(menu, update_flags, CMD_UPDATE, w!("Check for updates..."));
        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, w!("Exit"));

        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, None, hwnd, None);
        let _ = DestroyMenu(menu);

        match cmd.0 as usize {
            CMD_TOPMOST => {
                let now = !TOPMOST.load(Ordering::Relaxed);
                TOPMOST.store(now, Ordering::Relaxed);
                let after = if now { HWND_TOPMOST } else { HWND_NOTOPMOST };
                let _ = SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                save_settings(hwnd);
            }
            c if (CMD_STYLE..CMD_STYLE + Style::ALL.len()).contains(&c) => {
                STYLE.store((c - CMD_STYLE) as u8, Ordering::Relaxed);
                fit_size(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                save_settings(hwnd);
            }
            c if (CMD_SHOW..CMD_SHOW + Metric::ALL.len()).contains(&c) => {
                // Unticking the last reading is ignored, so the widget never goes blank.
                let now = shown() ^ Metric::ALL[c - CMD_SHOW].bit();
                if now != 0 {
                    SHOWN.store(now, Ordering::Relaxed);
                    fit_size(hwnd);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    save_settings(hwnd);
                }
            }
            CMD_UPDATE => run_update(hwnd, update::check),
            CMD_START_LHM => start_lhm(hwnd),
            CMD_LOCATE_LHM => {
                let _ = pick_lhm(hwnd);
            }
            CMD_EXIT => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

// ---------- updates ----------

/// Runs `job` (a GitHub check or a download) off the UI thread and posts its outcome back.
fn run_update(hwnd: HWND, job: impl FnOnce() -> update::Outcome + Send + 'static) {
    if UPDATING.swap(true, Ordering::Relaxed) {
        return;
    }
    let target = hwnd.0 as usize;
    std::thread::spawn(move || {
        let outcome = job();
        *UPDATE_RESULT.lock().unwrap() = Some(outcome);
        let _ = unsafe { PostMessageW(Some(HWND(target as *mut _)), WM_APP_UPDATE, WPARAM(0), LPARAM(0)) };
    });
}

fn message_box(hwnd: HWND, text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let text = wide(text);
    unsafe { MessageBoxW(Some(hwnd), PCWSTR(text.as_ptr()), w!("PC Temp"), flags) }
}

fn update_finished(hwnd: HWND) {
    UPDATING.store(false, Ordering::Relaxed);
    let Some(outcome) = UPDATE_RESULT.lock().unwrap().take() else { return };
    match outcome {
        update::Outcome::UpToDate => {
            message_box(hwnd, &format!("PC Temp {} is up to date.", update::CURRENT), MB_ICONINFORMATION);
        }
        update::Outcome::Available(r) => {
            let text = format!(
                "PC Temp {} is available (you have {}).\n\nDownload it, replace this copy and restart?",
                r.version,
                update::CURRENT
            );
            if message_box(hwnd, &text, MB_YESNO | MB_ICONQUESTION) == IDYES {
                run_update(hwnd, move || update::download_and_install(&r));
            }
        }
        update::Outcome::Installed(exe) => {
            // Save first so the new copy starts where this one is.
            save_settings(hwnd);
            match std::process::Command::new(&exe).args(std::env::args_os().skip(1)).spawn() {
                Ok(_) => {
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                Err(e) => {
                    let text = format!("The update is installed, but it couldn't be started ({e}). Start PC Temp again.");
                    message_box(hwnd, &text, MB_ICONWARNING);
                }
            }
        }
        update::Outcome::Failed(why) => {
            let text = format!("{why}\n\nYou can still update by hand from {}", update::RELEASES_PAGE);
            message_box(hwnd, &text, MB_ICONWARNING);
        }
    }
}

// ---------- window procedure ----------

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            // Whole window acts as a title bar, so it can be dragged anywhere.
            WM_NCHITTEST => LRESULT(HTCAPTION as isize),
            WM_CONTEXTMENU => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                show_menu(hwnd, x, y);
                LRESULT(0)
            }
            // Block the system menu (Alt+Space / caption right-click fallback).
            WM_NCRBUTTONUP => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                show_menu(hwnd, x, y);
                LRESULT(0)
            }
            // Ignore double-click-on-caption (would try to maximize).
            WM_NCLBUTTONDBLCLK => LRESULT(0),
            WM_TIMER => {
                fit_size(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_APP_UPDATE => {
                update_finished(hwnd);
                LRESULT(0)
            }
            WM_EXITSIZEMOVE => {
                save_settings(hwnd);
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                // Rebuild the window shape at the new scale.
                fit_size(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                save_settings(hwnd);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn main() -> windows::core::Result<()> {
    let shared: Shared = Arc::new(Mutex::new(Some(Readings::default())));
    let _ = TEMPS.set(shared.clone());
    // Optional first argument: LHM web server port (default 8085).
    let port = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(8085);
    sensors::spawn(shared, port, REFRESH);
    update::clean_up_old();

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let instance = GetModuleHandleW(None)?;
        let class_name = w!("PcTempWidget");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class_name,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            // Icon id 1 from pctemp.rc (shown in Alt-Tab and Task Manager).
            hIcon: LoadIconW(Some(instance.into()), PCWSTR(1 as *const u16)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let saved = load_settings();
        if let Some(s) = &saved {
            STYLE.store(s.style.id(), Ordering::Relaxed);
            SHOWN.store(s.shown, Ordering::Relaxed);
        }
        let dpi = GetDpiForSystem().max(96) as i32;
        let (w, h) = window_size(style(), 2, dpi);

        let (x, y) = match saved {
            Some(s) if point_on_screen(s.x + 10, s.y + 10) => {
                TOPMOST.store(s.topmost, Ordering::Relaxed);
                (s.x, s.y)
            }
            _ => {
                // Default: top-right corner of the primary work area.
                let mut work = RECT::default();
                let _ = SystemParametersInfoW(
                    SPI_GETWORKAREA,
                    0,
                    Some(&mut work as *mut _ as *mut _),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                );
                (work.right - w - 20, work.top + 20)
            }
        };

        let mut ex_style = WS_EX_TOOLWINDOW | WS_EX_LAYERED;
        if TOPMOST.load(Ordering::Relaxed) {
            ex_style |= WS_EX_TOPMOST;
        }

        let title = wide("PC Temp");
        let hwnd = CreateWindowExW(
            ex_style,
            class_name,
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )?;

        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), ALPHA, LWA_ALPHA);

        fit_size(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), TIMER_ID, REFRESH.as_millis() as u32, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_anchor_colors() {
        assert_eq!(temp_color(30.0, CPU_LIMITS), OK);
        assert_eq!(temp_color(60.0, CPU_LIMITS), OK);
        assert_eq!(temp_color(70.0, CPU_LIMITS), WARM);
        assert_eq!(temp_color(85.0, CPU_LIMITS), HOT);
        assert_eq!(temp_color(105.0, CPU_LIMITS), HOT);
    }

    #[test]
    fn gpu_anchors_are_lower() {
        assert_eq!(temp_color(55.0, GPU_LIMITS), OK);
        assert_eq!(temp_color(65.0, GPU_LIMITS), WARM);
        assert_eq!(temp_color(80.0, GPU_LIMITS), HOT);
        // The same reading is still fading on the CPU but fully red on the GPU.
        assert_ne!(temp_color(82.0, CPU_LIMITS), HOT);
        assert_eq!(temp_color(82.0, GPU_LIMITS), HOT);
    }

    #[test]
    fn fades_between_anchors() {
        // Halfway from green to amber, and from amber to red.
        assert_eq!(temp_color(65.0, CPU_LIMITS), blend(OK, WARM, 0.5));
        assert_eq!(temp_color(77.5, CPU_LIMITS), blend(WARM, HOT, 0.5));
        assert_ne!(temp_color(65.0, CPU_LIMITS), OK);
        assert_ne!(temp_color(65.0, CPU_LIMITS), WARM);
    }

    fn readings() -> Readings {
        Readings {
            cpu_temp: Some(54.0),
            cpu_load: Some(8.5),
            mem_used: Some(77.3),
            disk_free: Some(34.0),
            disk_used: Some(93.4),
            disk_temp: Some(43.0),
            battery: Some(30.1),
            net_down: Some(796_949.0),
            ..Default::default()
        }
    }

    #[test]
    fn settings_parse_old_and_new_formats() {
        let row = Settings { x: 10, y: 20, topmost: true, style: Style::Row, shown: DEFAULT_SHOWN };
        assert_eq!(parse_settings("10 20"), Some(row));
        assert_eq!(parse_settings("10 20 0"), Some(Settings { topmost: false, ..row }));
        // "1" was the old cat on/off flag; it still means Cat.
        assert_eq!(parse_settings("-5 20 1 1"), Some(Settings { x: -5, style: Style::Cat, ..row }));
        assert_eq!(parse_settings("10 20 1 3"), Some(Settings { style: Style::Flame, ..row }));
        assert_eq!(parse_settings("10 20 1 99"), Some(row));
        assert_eq!(parse_settings("10 20 1 0 5"), Some(Settings { shown: 5, ..row }));
        // An empty selection falls back to the default.
        assert_eq!(parse_settings("10 20 1 0 0"), Some(row));
        assert_eq!(parse_settings("junk"), None);
    }

    #[test]
    fn style_ids_round_trip() {
        for s in Style::ALL {
            assert_eq!(Style::from_id(s.id()), s);
        }
        assert_eq!(Style::Cat.id(), 1);
    }

    #[test]
    fn metric_bits_are_stable() {
        // Saved in pos.txt: CPU and GPU temperature must stay the two lowest bits.
        assert_eq!(Metric::CpuTemp.bit() | Metric::GpuTemp.bit(), DEFAULT_SHOWN);
        assert_eq!(Metric::NetDown.bit(), 1 << 8);
    }

    #[test]
    fn cells_follow_the_ticks_and_skip_missing_readings() {
        let r = readings();
        let clock = Clock::default();
        let labels = |shown, state| cells(shown, state, &clock).iter().map(|c| c.label).collect::<Vec<_>>();
        // No GPU on this PC: the GPU column is left out, CPU stays.
        assert_eq!(labels(DEFAULT_SHOWN, Some(r)), ["CPU"]);
        let all = (1 << Metric::ALL.len()) - 1;
        assert_eq!(labels(all, Some(r)), ["CPU", "LOAD", "RAM", "FREE", "DISK", "BAT", "NET", "TIME", "UTC"]);
        // CPU temperature shows "--" without a reading; others disappear.
        let empty = Readings::default();
        assert_eq!(cells(DEFAULT_SHOWN, Some(empty), &clock), [Cell { label: "CPU", value: None }]);
        // Only missing readings ticked: still one cell, never an empty widget.
        assert_eq!(labels(Metric::GpuLoad.bit(), Some(empty)), ["GPU%"]);
        // Without LHM the clocks still show, after the LHM cell.
        assert_eq!(labels(all, None), ["LHM", "TIME", "UTC"]);
        assert_eq!(labels(DEFAULT_SHOWN, None), ["LHM"]);
    }

    #[test]
    fn clocks_show_hours_and_minutes() {
        let clock = Clock { local: 9 * 60 + 5, utc: 23 * 60 + 59 };
        let both = Metric::LocalTime.bit() | Metric::UtcTime.bit();
        assert_eq!(
            cells(both, None, &clock)[1..],
            [
                Cell { label: "TIME", value: Some(("09:05".into(), FG_PLAIN)) },
                Cell { label: "UTC", value: Some(("23:59".into(), FG_PLAIN)) },
            ]
        );
        assert_eq!(format_clock(0), "00:00");
        // Clocks alone, with LHM: no "--" CPU cell is added.
        assert_eq!(cells(both, Some(readings()), &clock).len(), 2);
    }

    #[test]
    fn values_are_short_and_coloured() {
        let r = readings();
        let show = |m: Metric| m.display(m.reading(&r).unwrap(), &r);
        assert_eq!(show(Metric::CpuTemp).0, "54°C");
        assert_eq!(show(Metric::CpuLoad), ("8%".into(), OK));
        assert_eq!(show(Metric::DiskFree).0, "34G");
        // 93% full disk is past amber.
        assert_ne!(show(Metric::DiskFree).1, OK);
        assert_eq!(show(Metric::NetDown), ("778K".into(), FG_PLAIN));
        assert_eq!(Metric::Battery.display(80.0, &r).1, OK);
        assert_eq!(Metric::Battery.display(20.0, &r).1, WARM);
        assert_eq!(Metric::Battery.display(5.0, &r).1, HOT);
        assert_eq!(format_gb(3.42), "3.4G");
        assert_eq!(format_gb(2048.0), "2.0T");
        assert_eq!(format_speed(0.0), "0K");
        assert_eq!(format_speed(5.5 * 1024.0 * 1024.0), "5.5M");
        assert_eq!(format_speed(35.0 * 1024.0 * 1024.0), "35M");
    }

    #[test]
    fn window_sizes() {
        assert_eq!(window_size(Style::Row, 2, 96), (2 * ROW_PAD + 2 * ROW_COL_W + ROW_GAP, ROW_H));
        assert_eq!(window_size(Style::Row, 1, 96), (2 * ROW_PAD + ROW_COL_W, ROW_H));
        // Rounded is the row with other corners: same size.
        assert_eq!(window_size(Style::Rounded, 3, 96), window_size(Style::Row, 3, 96));
        for style in Style::ALL.iter().filter(|s| s.outline().is_some()) {
            let (w, h) = style.outline().unwrap().size;
            assert_eq!(window_size(*style, 2, 96), (2 * w + SHAPE_GAP, h));
            assert_eq!(window_size(*style, 1, 96), (w, h));
            assert_eq!(window_size(*style, 2, 192), (2 * (2 * w + SHAPE_GAP), 2 * h));
        }
        // "LHM: no data" needs two row columns, but a single shape.
        let lhm = cells(DEFAULT_SHOWN, None, &Clock::default());
        assert_eq!(cell_count(Style::Row, &lhm), 2);
        assert_eq!(cell_count(Style::Cat, &lhm), 1);
        let lhm_and_time = cells(Metric::LocalTime.bit(), None, &Clock::default());
        assert_eq!(cell_count(Style::Row, &lhm_and_time), 3);
    }

    #[test]
    fn cells_line_up_with_window() {
        for style in Style::ALL.iter().filter(|s| s.outline().is_some()) {
            let cells = shape_cells(style.outline().unwrap(), 3, 96);
            let (w, h) = window_size(*style, 3, 96);
            assert_eq!(cells[0].left, 0);
            assert_eq!(cells[2].right, w);
            assert_eq!(cells[1].left - cells[0].right, SHAPE_GAP);
            assert!(cells.iter().all(|c| c.top == 0 && c.bottom == h));
        }
    }

    #[test]
    fn outlines_fill_their_cells_and_close() {
        for style in Style::ALL.iter().filter(|s| s.outline().is_some()) {
            let o = style.outline().unwrap();
            let (x0, y0, bw, bh) = o.bbox;
            // Aspect ratio of the cell matches the path to within a pixel.
            assert!((o.size.1 * bw - o.size.0 * bh).abs() <= bw.max(bh), "{style:?} ratio");
            // Every point stays inside the bounding box, and the path ends where it starts.
            let mut pts = vec![o.start];
            for seg in o.segs {
                match seg {
                    Seg::Line(x, y) => pts.push((*x, *y)),
                    Seg::Bez(b) => pts.extend_from_slice(b),
                }
            }
            assert!(pts.iter().all(|&(x, y)| (x0..=x0 + bw).contains(&x) && (y0..=y0 + bh).contains(&y)));
            assert_eq!(*pts.last().unwrap(), o.start, "{style:?} closes");
            // The box is tight: something touches each edge.
            assert!(pts.iter().any(|p| p.0 == x0) && pts.iter().any(|p| p.0 == x0 + bw));
            assert!(pts.iter().any(|p| p.1 == y0) && pts.iter().any(|p| p.1 == y0 + bh));
            // Text boxes are inside the cell and the label sits above the value.
            for (l, t, r, b) in [o.label, o.value] {
                assert!(0 <= l && l < r && r <= 100 && 0 <= t && t < b && b <= 100, "{style:?} bands");
            }
            assert!(o.label.1 < o.value.1, "{style:?} label above value");
        }
    }

    #[test]
    fn cat_outline_maps_to_cell_edges() {
        let (w, h) = CAT.size;
        let cell = RECT { left: 100, top: 10, right: 100 + w, bottom: 10 + h };
        // Ear tips touch the top edge, chin the bottom edge in the middle.
        assert_eq!(shape_point(&CAT, &cell, (248, 196)).y, cell.top);
        let chin = shape_point(&CAT, &cell, CAT.start);
        assert_eq!(chin.y, cell.bottom - 1);
        assert!((chin.x - (cell.left + cell.right) / 2).abs() <= 1);
        assert_eq!(shape_point(&CAT, &cell, (208, 606)).x, cell.left);
        assert_eq!(shape_point(&CAT, &cell, (816, 606)).x, cell.right - 1);
    }

    #[test]
    fn blend_endpoints_and_midpoint() {
        assert_eq!(blend(OK, HOT, 0.0), OK);
        assert_eq!(blend(OK, HOT, 1.0), HOT);
        assert_eq!(blend(rgb(0, 100, 200), rgb(100, 200, 0), 0.5), rgb(50, 150, 100));
    }
}
