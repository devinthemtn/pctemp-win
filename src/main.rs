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
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const BASE_W: i32 = 150;
const BASE_H: i32 = 60;
const ALPHA: u8 = 235;
const TIMER_ID: usize = 1;
const REFRESH: Duration = Duration::from_secs(2);

const CMD_TOPMOST: usize = 1;
const CMD_EXIT: usize = 2;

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

fn temp_color(t: f32) -> COLORREF {
    if t >= 85.0 {
        HOT
    } else if t >= 70.0 {
        WARM
    } else {
        OK
    }
}

// ---------- position persistence ----------

fn settings_path() -> Option<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(std::env::var_os("APPDATA")?).join("PcTemp");
    Some(dir.join("pos.txt"))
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

        let label_font = make_font(hwnd, 15, false);
        let value_font = make_font(hwnd, 20, true);
        let old_font = SelectObject(mem, label_font.into());

        let pad = scale(hwnd, 12);
        let state = TEMPS.get().and_then(|t| *t.lock().unwrap());

        match state {
            None => {
                draw_text(mem, "LHM: no data", &client, FG_DIM, DT_CENTER);
            }
            Some(Temps { cpu, gpu }) => {
                // Hide the GPU row when there is no GPU temperature (e.g. integrated graphics).
                let mut rows = vec![("CPU", cpu)];
                if gpu.is_some() {
                    rows.push(("GPU", gpu));
                }
                let row_h = h / rows.len() as i32;
                for (i, (label, val)) in rows.into_iter().enumerate() {
                    let top = i as i32 * row_h;
                    let row = RECT { left: pad, top, right: w - pad, bottom: top + row_h };
                    SelectObject(mem, label_font.into());
                    draw_text(mem, label, &row, FG_DIM, DT_LEFT);
                    SelectObject(mem, value_font.into());
                    match val {
                        Some(t) => draw_text(mem, &format!("{:.0}°C", t), &row, temp_color(t), DT_RIGHT),
                        None => draw_text(mem, "--", &row, FG_DIM, DT_RIGHT),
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

// ---------- menu ----------

unsafe fn show_menu(hwnd: HWND, x: i32, y: i32) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let top_flags = if TOPMOST.load(Ordering::Relaxed) { MF_STRING | MF_CHECKED } else { MF_STRING };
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
        let corner = DWMWCP_ROUND;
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
