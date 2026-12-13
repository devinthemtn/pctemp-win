#![windows_subsystem = "windows"]

mod sensors;

use std::sync::atomic::{AtomicBool, Ordering};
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
const CMD_CAT: usize = 5;

const BG: COLORREF = rgb(24, 24, 28);
const FG_DIM: COLORREF = rgb(150, 150, 160);
const OK: COLORREF = rgb(110, 220, 140);
const WARM: COLORREF = rgb(245, 185, 70);
const HOT: COLORREF = rgb(245, 90, 80);

/// One cat per sensor in cat mode (96-DPI pixels). 72:77 keeps the outline's 608:650 ratio.
const CAT_W: i32 = 72;
const CAT_H: i32 = 77;
const CAT_GAP: i32 = 6;
/// Pen width; the window region clips the outer half, so about half of it shows.
const CAT_PEN: i32 = 4;
const CAT_STROKE: COLORREF = rgb(109, 40, 217); // #6d28d9, as in the kat* app icons
const CAT_BG: COLORREF = rgb(26, 27, 38); // #1a1b26

static TEMPS: OnceLock<Shared> = OnceLock::new();
static TOPMOST: AtomicBool = AtomicBool::new(true);
static CAT_MODE: AtomicBool = AtomicBool::new(false);
/// (width, height, cat mode) the window shape was last built for.
static LAST_SHAPE: Mutex<Option<(i32, i32, bool)>> = Mutex::new(None);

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

#[derive(Debug, PartialEq)]
struct Settings {
    x: i32,
    y: i32,
    topmost: bool,
    cat: bool,
}

/// `x y topmost cat`; older files may stop after `x y` or `x y topmost`.
fn parse_settings(text: &str) -> Option<Settings> {
    let mut it = text.split_whitespace();
    let x = it.next()?.parse().ok()?;
    let y = it.next()?.parse().ok()?;
    let topmost = it.next().map(|v| v != "0").unwrap_or(true);
    let cat = it.next().map(|v| v != "0").unwrap_or(false);
    Some(Settings { x, y, topmost, cat })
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
        let cat = CAT_MODE.load(Ordering::Relaxed) as u8;
        let _ = std::fs::write(path, format!("{} {} {} {}", r.left, r.top, top, cat));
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

// ---------- cat outline ----------

/// The cat head from the kat* app icons (appicon.svg, 1024 viewBox).
enum Seg {
    Line(i32, i32),
    Bez([(i32, i32); 3]),
}

const CAT_START: (i32, i32) = (512, 846);
const CAT_PATH: [Seg; 10] = [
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
];
/// Bounding box of the path in SVG units.
const CAT_X0: i32 = 208;
const CAT_Y0: i32 = 196;
const CAT_SVG_W: i32 = 608;
const CAT_SVG_H: i32 = 650;

/// Maps an SVG point into `cell`, touching its edges (inclusive).
fn cat_point(cell: &RECT, (x, y): (i32, i32)) -> POINT {
    let w = (cell.right - cell.left - 1) as f32;
    let h = (cell.bottom - cell.top - 1) as f32;
    POINT {
        x: cell.left + ((x - CAT_X0) as f32 * w / CAT_SVG_W as f32).round() as i32,
        y: cell.top + ((y - CAT_Y0) as f32 * h / CAT_SVG_H as f32).round() as i32,
    }
}

/// Adds one closed cat outline to the DC's open path (call between BeginPath and EndPath).
unsafe fn trace_cat(dc: HDC, cell: &RECT) {
    unsafe {
        let p = cat_point(cell, CAT_START);
        let _ = MoveToEx(dc, p.x, p.y, None);
        for seg in &CAT_PATH {
            match seg {
                Seg::Line(x, y) => {
                    let p = cat_point(cell, (*x, *y));
                    let _ = LineTo(dc, p.x, p.y);
                }
                Seg::Bez(pts) => {
                    let pts = pts.map(|pt| cat_point(cell, pt));
                    let _ = PolyBezierTo(dc, &pts);
                }
            }
        }
        let _ = CloseFigure(dc);
    }
}

/// Cat mode shows one cat per sensor that has a reading slot: CPU, plus GPU if present.
/// With no data from LHM there is a single cat.
fn cat_count(state: Option<Temps>) -> i32 {
    match state {
        Some(Temps { gpu: Some(_), .. }) => 2,
        _ => 1,
    }
}

/// Cells for `n` cats side by side, in client coordinates, at `dpi`.
fn cat_cells(n: i32, dpi: i32) -> Vec<RECT> {
    let (w, h, gap) = (CAT_W * dpi / 96, CAT_H * dpi / 96, CAT_GAP * dpi / 96);
    (0..n)
        .map(|i| {
            let left = i * (w + gap);
            RECT { left, top: 0, right: left + w, bottom: h }
        })
        .collect()
}

/// Window size for the current mode and readings.
fn window_size(cat: bool, state: Option<Temps>, dpi: i32) -> (i32, i32) {
    if cat {
        let n = cat_count(state);
        ((n * CAT_W + (n - 1) * CAT_GAP) * dpi / 96, CAT_H * dpi / 96)
    } else {
        let gpu_shown = match state {
            Some(Temps { gpu, .. }) => gpu.is_some(),
            None => true, // "LHM: no data" needs the full width.
        };
        let w = if gpu_shown { BASE_W } else { BASE_W_CPU_ONLY };
        (w * dpi / 96, BASE_H * dpi / 96)
    }
}

/// Cuts the window to the cat outlines in cat mode, or removes the cut in row mode.
fn apply_shape(hwnd: HWND, cat: bool, state: Option<Temps>) {
    unsafe {
        if !cat {
            SetWindowRgn(hwnd, None, true);
            return;
        }
        let dc = GetDC(Some(hwnd));
        let _ = BeginPath(dc);
        for cell in cat_cells(cat_count(state), dpi_of(hwnd)) {
            trace_cat(dc, &cell);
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

        if CAT_MODE.load(Ordering::Relaxed) {
            paint_cats(hwnd, mem, &client);
        } else {
            paint_row(hwnd, mem, &client);
        }

        let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);

        SelectObject(mem, old_bmp);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Cat mode: one cat outline per sensor, label and temperature inside the face.
unsafe fn paint_cats(hwnd: HWND, mem: HDC, client: &RECT) {
    unsafe {
        let bg = CreateSolidBrush(CAT_BG);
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

        let pen = CreatePen(PS_SOLID, scale(hwnd, CAT_PEN), CAT_STROKE);
        let old_pen = SelectObject(mem, pen.into());
        let label_font = make_font(hwnd, 10, false);
        let value_font = make_font(hwnd, 14, true);
        let old_font = SelectObject(mem, label_font.into());

        let rects = cat_cells(cells.len() as i32, dpi_of(hwnd));
        for ((label, val, limits), cell) in cells.into_iter().zip(rects) {
            let _ = BeginPath(mem);
            trace_cat(mem, &cell);
            let _ = EndPath(mem);
            let _ = StrokePath(mem);

            // Label in the upper face, value in the wide lower part.
            let h = cell.bottom - cell.top;
            let band = |a: i32, b: i32| RECT { top: cell.top + h * a / 100, bottom: cell.top + h * b / 100, ..cell };
            SelectObject(mem, label_font.into());
            draw_text(mem, label, &band(40, 58), FG_DIM, DT_CENTER);
            SelectObject(mem, value_font.into());
            match val {
                Some(t) => draw_text(mem, &format!("{:.0}°C", t), &band(58, 84), temp_color(t, limits), DT_CENTER),
                None => draw_text(mem, "--", &band(58, 84), FG_DIM, DT_CENTER),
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

/// Sizes the window for the current mode and readings (e.g. narrower or one cat when
/// there is no GPU), keeping the top-left corner in place, and rebuilds the cat shape
/// when the size or mode changed.
fn fit_size(hwnd: HWND) {
    let state = TEMPS.get().and_then(|t| *t.lock().unwrap());
    let cat = CAT_MODE.load(Ordering::Relaxed);
    let (w, h) = window_size(cat, state, dpi_of(hwnd));
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() && (r.right - r.left != w || r.bottom - r.top != h) {
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = unsafe { SetWindowPos(hwnd, None, 0, 0, w, h, flags) };
    }
    let mut last = LAST_SHAPE.lock().unwrap();
    if *last != Some((w, h, cat)) {
        apply_shape(hwnd, cat, state);
        *last = Some((w, h, cat));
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
        let cat_flags = if CAT_MODE.load(Ordering::Relaxed) { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(menu, cat_flags, CMD_CAT, w!("Cat outline"));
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
            CMD_CAT => {
                CAT_MODE.fetch_xor(true, Ordering::Relaxed);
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
                // Rebuild the cat shape at the new scale.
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
            CAT_MODE.store(s.cat, Ordering::Relaxed);
        }
        let dpi = GetDpiForSystem().max(96) as i32;
        let (w, h) = window_size(CAT_MODE.load(Ordering::Relaxed), None, dpi);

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
        let corner = DWMWCP_ROUNDSMALL;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );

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
        assert_eq!(parse_settings("10 20"), Some(Settings { x: 10, y: 20, topmost: true, cat: false }));
        assert_eq!(parse_settings("10 20 0"), Some(Settings { x: 10, y: 20, topmost: false, cat: false }));
        assert_eq!(parse_settings("-5 20 1 1"), Some(Settings { x: -5, y: 20, topmost: true, cat: true }));
        assert_eq!(parse_settings("junk"), None);
    }

    #[test]
    fn window_sizes() {
        let both = Some(Temps { cpu: Some(50.0), gpu: Some(50.0) });
        let cpu = Some(Temps { cpu: Some(50.0), gpu: None });
        assert_eq!(window_size(false, both, 96), (BASE_W, BASE_H));
        assert_eq!(window_size(false, cpu, 96), (BASE_W_CPU_ONLY, BASE_H));
        assert_eq!(window_size(false, None, 96), (BASE_W, BASE_H));
        assert_eq!(window_size(true, both, 96), (2 * CAT_W + CAT_GAP, CAT_H));
        assert_eq!(window_size(true, cpu, 96), (CAT_W, CAT_H));
        assert_eq!(window_size(true, None, 96), (CAT_W, CAT_H));
        assert_eq!(window_size(true, both, 192), (2 * (2 * CAT_W + CAT_GAP), 2 * CAT_H));
    }

    #[test]
    fn cat_cells_line_up_with_window() {
        let cells = cat_cells(2, 96);
        let (w, h) = window_size(true, Some(Temps { cpu: Some(1.0), gpu: Some(1.0) }), 96);
        assert_eq!(cells[0].left, 0);
        assert_eq!(cells[1].right, w);
        assert_eq!(cells[1].left - cells[0].right, CAT_GAP);
        assert!(cells.iter().all(|c| c.top == 0 && c.bottom == h));
    }

    #[test]
    fn cat_outline_fills_its_cell() {
        let cell = RECT { left: 100, top: 10, right: 100 + CAT_W, bottom: 10 + CAT_H };
        // Ear tips touch the top edge, chin the bottom edge in the middle.
        let ear = cat_point(&cell, (248, 196));
        assert_eq!(ear.y, cell.top);
        let chin = cat_point(&cell, CAT_START);
        assert_eq!(chin.y, cell.bottom - 1);
        assert!((chin.x - (cell.left + cell.right) / 2).abs() <= 1);
        // Widest points touch the sides.
        assert_eq!(cat_point(&cell, (208, 606)).x, cell.left);
        assert_eq!(cat_point(&cell, (816, 606)).x, cell.right - 1);
    }

    #[test]
    fn blend_endpoints_and_midpoint() {
        assert_eq!(blend(OK, HOT, 0.0), OK);
        assert_eq!(blend(OK, HOT, 1.0), HOT);
        assert_eq!(blend(rgb(0, 100, 200), rgb(100, 200, 0), 0.5), rgb(50, 150, 100));
    }
}
