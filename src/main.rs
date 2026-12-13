#![windows_subsystem = "windows"]

mod sensors;

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sensors::{Shared, Temps};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

/// Width with CPU and GPU side by side, and with CPU only (in 96-DPI pixels).
const BASE_W: i32 = 150;
const BASE_W_CPU_ONLY: i32 = 80;
const BASE_H: i32 = 26;
const ALPHA: u8 = 235;
const TIMER_ID: usize = 1;
const REFRESH: Duration = Duration::from_secs(2);

const CMD_TOPMOST: usize = 1;
const CMD_EXIT: usize = 2;
const CMD_START_LHM: usize = 3;
const CMD_LOCATE_LHM: usize = 4;
/// Shape submenu: CMD_STYLE + Style::id().
const CMD_STYLE: usize = 10;

const BG: COLORREF = rgb(24, 24, 28);
const FG_DIM: COLORREF = rgb(150, 150, 160);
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
/// (width, height, style) the window shape was last built for.
static LAST_SHAPE: Mutex<Option<(i32, i32, Style)>> = Mutex::new(None);

fn style() -> Style {
    Style::from_id(STYLE.load(Ordering::Relaxed))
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

/// How many °C below `warm` the green starts fading towards amber.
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
}

/// `x y topmost style`; older files may stop after `x y` or `x y topmost`.
fn parse_settings(text: &str) -> Option<Settings> {
    let mut it = text.split_whitespace();
    let x = it.next()?.parse().ok()?;
    let y = it.next()?.parse().ok()?;
    let topmost = it.next().map(|v| v != "0").unwrap_or(true);
    let style = Style::from_id(it.next().and_then(|v| v.parse().ok()).unwrap_or(0));
    Some(Settings { x, y, topmost, style })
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
        let _ = std::fs::write(path, format!("{} {} {} {}", r.left, r.top, top, style().id()));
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
}

impl Style {
    const ALL: [Style; 5] = [Style::Row, Style::Cat, Style::Oval, Style::Flame, Style::Heart];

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
        }
    }

    fn outline(self) -> Option<&'static Outline> {
        match self {
            Style::Row => None,
            Style::Cat => Some(&CAT),
            Style::Oval => Some(&OVAL),
            Style::Flame => Some(&FLAME),
            Style::Heart => Some(&HEART),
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
    /// Label and value bands, in percent of the height.
    label: (i32, i32),
    value: (i32, i32),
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
    label: (16, 38),
    value: (42, 84),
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
    label: (12, 42),
    value: (40, 86),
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
    label: (44, 62),
    value: (62, 90),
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
    label: (18, 40),
    value: (37, 64),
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

/// One outline per sensor: CPU, plus GPU if present. With no data from LHM there is one.
fn shape_count(state: Option<Temps>) -> i32 {
    match state {
        Some(Temps { gpu: Some(_), .. }) => 2,
        _ => 1,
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

/// Window size for the style and readings.
fn window_size(style: Style, state: Option<Temps>, dpi: i32) -> (i32, i32) {
    if let Some(o) = style.outline() {
        let n = shape_count(state);
        ((n * o.size.0 + (n - 1) * SHAPE_GAP) * dpi / 96, o.size.1 * dpi / 96)
    } else {
        let gpu_shown = match state {
            Some(Temps { gpu, .. }) => gpu.is_some(),
            None => true, // "LHM: no data" needs the full width.
        };
        let w = if gpu_shown { BASE_W } else { BASE_W_CPU_ONLY };
        (w * dpi / 96, BASE_H * dpi / 96)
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

/// Cuts the window to the outlines, or removes the cut for the plain row.
fn apply_shape(hwnd: HWND, style: Style, state: Option<Temps>) {
    set_frame(hwnd, style.outline().is_none());
    unsafe {
        let Some(o) = style.outline() else {
            SetWindowRgn(hwnd, None, true);
            return;
        };
        let dc = GetDC(Some(hwnd));
        let _ = BeginPath(dc);
        for cell in shape_cells(o, shape_count(state), dpi_of(hwnd)) {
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

/// One outline per sensor, label and temperature inside it.
unsafe fn paint_shapes(hwnd: HWND, mem: HDC, client: &RECT, o: &Outline) {
    unsafe {
        let bg = CreateSolidBrush(SHAPE_BG);
        FillRect(mem, client, bg);
        let _ = DeleteObject(bg.into());
        SetBkMode(mem, TRANSPARENT);

        let state = TEMPS.get().and_then(|t| *t.lock().unwrap());
        let cells: Vec<(&str, Option<f32>, Thresholds)> = match state {
            None => vec![("LHM", None, CPU_LIMITS)],
            Some(Temps { cpu, gpu }) => {
                let mut v = vec![("CPU", cpu, CPU_LIMITS)];
                if gpu.is_some() {
                    v.push(("GPU", gpu, GPU_LIMITS));
                }
                v
            }
        };

        let pen = CreatePen(PS_SOLID, scale(hwnd, SHAPE_PEN), SHAPE_STROKE);
        let old_pen = SelectObject(mem, pen.into());
        let label_font = make_font(hwnd, 8, false);
        let value_font = make_font(hwnd, 11, true);
        let old_font = SelectObject(mem, label_font.into());

        let rects = shape_cells(o, cells.len() as i32, dpi_of(hwnd));
        for ((label, val, limits), cell) in cells.into_iter().zip(rects) {
            let _ = BeginPath(mem);
            trace_shape(mem, o, &cell);
            let _ = EndPath(mem);
            let _ = StrokePath(mem);

            let h = cell.bottom - cell.top;
            let band = |a: i32, b: i32| RECT { top: cell.top + h * a / 100, bottom: cell.top + h * b / 100, ..cell };
            SelectObject(mem, label_font.into());
            draw_text(mem, label, &band(o.label.0, o.label.1), FG_DIM, DT_CENTER);
            SelectObject(mem, value_font.into());
            match val {
                Some(t) => draw_text(mem, &format!("{:.0}°C", t), &band(o.value.0, o.value.1), temp_color(t, limits), DT_CENTER),
                None => draw_text(mem, "--", &band(o.value.0, o.value.1), FG_DIM, DT_CENTER),
            }
        }

        SelectObject(mem, old_font);
        SelectObject(mem, old_pen);
        let _ = DeleteObject(label_font.into());
        let _ = DeleteObject(value_font.into());
        let _ = DeleteObject(pen.into());
    }
}

/// Default mode: a single row, CPU and GPU side by side.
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

        let pad = scale(hwnd, 8);
        let gap = scale(hwnd, 10);
        let state = TEMPS.get().and_then(|t| *t.lock().unwrap());

        match state {
            None => {
                draw_text(mem, "LHM: no data", client, FG_DIM, DT_CENTER);
            }
            Some(Temps { cpu, gpu }) => {
                // One row, one column per sensor, so it fits in a title bar.
                // Hide the GPU column when there is no GPU temperature (e.g. integrated graphics).
                let mut cols = vec![("CPU", cpu, CPU_LIMITS)];
                if gpu.is_some() {
                    cols.push(("GPU", gpu, GPU_LIMITS));
                }
                let n = cols.len() as i32;
                let col_w = (w - 2 * pad - gap * (n - 1)) / n;
                for (i, (label, val, limits)) in cols.into_iter().enumerate() {
                    let left = pad + i as i32 * (col_w + gap);
                    let cell = RECT { left, top: 0, right: left + col_w, bottom: h };
                    SelectObject(mem, label_font.into());
                    draw_text(mem, label, &cell, FG_DIM, DT_LEFT);
                    SelectObject(mem, value_font.into());
                    match val {
                        Some(t) => draw_text(mem, &format!("{:.0}°C", t), &cell, temp_color(t, limits), DT_RIGHT),
                        None => draw_text(mem, "--", &cell, FG_DIM, DT_RIGHT),
                    }
                }
            }
        }

        SelectObject(mem, old_font);
        let _ = DeleteObject(label_font.into());
        let _ = DeleteObject(value_font.into());
    }
}

/// Sizes the window for the current style and readings (e.g. narrower or one outline when
/// there is no GPU), keeping the top-left corner in place, and rebuilds the window shape
/// when the size or mode changed.
fn fit_size(hwnd: HWND) {
    let state = TEMPS.get().and_then(|t| *t.lock().unwrap());
    let style = style();
    let (w, h) = window_size(style, state, dpi_of(hwnd));
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() && (r.right - r.left != w || r.bottom - r.top != h) {
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = unsafe { SetWindowPos(hwnd, None, 0, 0, w, h, flags) };
    }
    let mut last = LAST_SHAPE.lock().unwrap();
    if *last != Some((w, h, style)) {
        apply_shape(hwnd, style, state);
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
    let shared: Shared = Arc::new(Mutex::new(Some(Temps::default())));
    let _ = TEMPS.set(shared.clone());
    // Optional first argument: LHM web server port (default 8085).
    let port = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(8085);
    sensors::spawn(shared, port, REFRESH);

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
        }
        let dpi = GetDpiForSystem().max(96) as i32;
        let (w, h) = window_size(style(), None, dpi);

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

    #[test]
    fn settings_parse_old_and_new_formats() {
        let row = Settings { x: 10, y: 20, topmost: true, style: Style::Row };
        assert_eq!(parse_settings("10 20"), Some(row));
        assert_eq!(parse_settings("10 20 0"), Some(Settings { topmost: false, ..row }));
        // "1" was the old cat on/off flag; it still means Cat.
        assert_eq!(parse_settings("-5 20 1 1"), Some(Settings { x: -5, style: Style::Cat, ..row }));
        assert_eq!(parse_settings("10 20 1 3"), Some(Settings { style: Style::Flame, ..row }));
        assert_eq!(parse_settings("10 20 1 99"), Some(row));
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
    fn window_sizes() {
        let both = Some(Temps { cpu: Some(50.0), gpu: Some(50.0) });
        let cpu = Some(Temps { cpu: Some(50.0), gpu: None });
        assert_eq!(window_size(Style::Row, both, 96), (BASE_W, BASE_H));
        assert_eq!(window_size(Style::Row, cpu, 96), (BASE_W_CPU_ONLY, BASE_H));
        assert_eq!(window_size(Style::Row, None, 96), (BASE_W, BASE_H));
        for style in &Style::ALL[1..] {
            let (w, h) = style.outline().unwrap().size;
            assert_eq!(window_size(*style, both, 96), (2 * w + SHAPE_GAP, h));
            assert_eq!(window_size(*style, cpu, 96), (w, h));
            assert_eq!(window_size(*style, None, 96), (w, h));
            assert_eq!(window_size(*style, both, 192), (2 * (2 * w + SHAPE_GAP), 2 * h));
        }
    }

    #[test]
    fn cells_line_up_with_window() {
        let both = Some(Temps { cpu: Some(1.0), gpu: Some(1.0) });
        for style in &Style::ALL[1..] {
            let cells = shape_cells(style.outline().unwrap(), 2, 96);
            let (w, h) = window_size(*style, both, 96);
            assert_eq!(cells[0].left, 0);
            assert_eq!(cells[1].right, w);
            assert_eq!(cells[1].left - cells[0].right, SHAPE_GAP);
            assert!(cells.iter().all(|c| c.top == 0 && c.bottom == h));
        }
    }

    #[test]
    fn outlines_fill_their_cells_and_close() {
        for style in &Style::ALL[1..] {
            let o = style.outline().unwrap();
            let (x0, y0, bw, bh) = o.bbox;
            // Aspect ratio of the cell matches the path to within a pixel.
            assert!((o.size.1 * bw - o.size.0 * bh).abs() <= bw, "{style:?} ratio");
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
            // Text bands sit in order inside the shape.
            assert!(0 <= o.label.0 && o.label.0 < o.label.1 && o.value.0 < o.value.1 && o.value.1 <= 100);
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
