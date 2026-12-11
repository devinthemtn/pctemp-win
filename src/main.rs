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

const BG: COLORREF = rgb(24, 24, 28);
const FG_DIM: COLORREF = rgb(150, 150, 160);
const OK: COLORREF = rgb(110, 220, 140);
const WARM: COLORREF = rgb(245, 185, 70);
const HOT: COLORREF = rgb(245, 90, 80);

static TEMPS: OnceLock<Shared> = OnceLock::new();
static TOPMOST: AtomicBool = AtomicBool::new(true);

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

/// Returns (x, y, topmost).
fn load_settings() -> Option<(i32, i32, bool)> {
    let text = std::fs::read_to_string(settings_path()?).ok()?;
    let mut it = text.split_whitespace();
    let x = it.next()?.parse().ok()?;
    let y = it.next()?.parse().ok()?;
    let top = it.next().map(|v| v != "0").unwrap_or(true);
    Some((x, y, top))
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
        let _ = std::fs::write(path, format!("{} {} {}", r.left, r.top, top));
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

// ---------- painting ----------

fn scale(hwnd: HWND, v: i32) -> i32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    v * dpi / 96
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

        let bg = CreateSolidBrush(BG);
        FillRect(mem, &client, bg);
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
                draw_text(mem, "LHM: no data", &client, FG_DIM, DT_CENTER);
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

        let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);

        SelectObject(mem, old_font);
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(label_font.into());
        let _ = DeleteObject(value_font.into());
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Narrows the window when there is no GPU reading, widens it when one appears.
/// Keeps the left edge in place.
fn fit_width(hwnd: HWND) {
    let gpu_shown = match TEMPS.get().and_then(|t| *t.lock().unwrap()) {
        Some(Temps { gpu, .. }) => gpu.is_some(),
        None => true, // "LHM: no data" needs the full width.
    };
    let want = scale(hwnd, if gpu_shown { BASE_W } else { BASE_W_CPU_ONLY });
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() && r.right - r.left != want {
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = unsafe { SetWindowPos(hwnd, None, 0, 0, want, r.bottom - r.top, flags) };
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
                fit_width(hwnd);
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

        let dpi = GetDpiForSystem().max(96) as i32;
        let (w, h) = (BASE_W * dpi / 96, BASE_H * dpi / 96);

        let (x, y) = match load_settings() {
            Some((x, y, top)) if point_on_screen(x + 10, y + 10) => {
                TOPMOST.store(top, Ordering::Relaxed);
                (x, y)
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
    fn blend_endpoints_and_midpoint() {
        assert_eq!(blend(OK, HOT, 0.0), OK);
        assert_eq!(blend(OK, HOT, 1.0), HOT);
        assert_eq!(blend(rgb(0, 100, 200), rgb(100, 200, 0), 0.5), rgb(50, 150, 100));
    }
}
