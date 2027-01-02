//! Full-screen region selection for screenshot translation.
//!
//! The screen is captured before the overlay appears.  The overlay itself is
//! only a translucent black top-level window; while dragging, the current
//! selection is cut out of its window region so the real desktop is visible
//! through the hole.  No captured image is painted into the overlay, which
//! keeps the selection live and avoids partial-repaint mismatches.
//!
//! The selected pixels are cropped from the pre-overlay capture and encoded
//! as a 32-bit BMP for the OCR worker.

#![allow(unsafe_op_in_unsafe_fn)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use windows::core::w;
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, BLACK_BRUSH, CombineRgn, CreateCompatibleDC, CreateDIBSection, CreateRectRgn,
    DeleteDC, DeleteObject, GetDC, GetStockObject, HBRUSH, ReleaseDC, SelectObject,
    SetWindowRgn, UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, RGN_DIFF,
    RGN_ERROR, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetActiveWindow, SetCapture, SetFocus, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetForegroundWindow, SetLayeredWindowAttributes, SetWindowPos, ShowWindow, TranslateMessage,
    CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST, IDC_CROSS, LWA_ALPHA, MSG,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_SHOWWINDOW,
    SW_SHOW, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const CLASS_NAME: &str = "HyWoaScreenshotOverlay";

struct ScreenImage {
    origin_x: i32,
    origin_y: i32,
    pixels: Vec<u8>,
    width: i32,
    height: i32,
}

pub struct CapturedRegion {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

struct OverlayState {
    image: ScreenImage,
    start: Option<(i32, i32)>,
    current: Option<(i32, i32)>,
    dragging: bool,
    result: Option<(i32, i32, i32, i32)>,
}

thread_local! {
    static OVERLAY: RefCell<Option<OverlayState>> = RefCell::new(None);
}

fn set_thread_dpi_awareness() {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    let mut info = BITMAPINFO::default();
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    info
}

fn capture_virtual_screen() -> Result<ScreenImage, String> {
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        return Err("无法获取桌面尺寸".to_string());
    }
    let byte_count = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "桌面截图尺寸过大".to_string())?;

    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.0.is_null() {
        return Err("无法获取屏幕 DC".to_string());
    }
    let memory_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if memory_dc.0.is_null() {
        unsafe { ReleaseDC(None, screen_dc) };
        return Err("无法创建截图内存 DC".to_string());
    }

    let info = bitmap_info(width, height);
    let mut bits: *mut c_void = null_mut();
    let bitmap = match unsafe {
        CreateDIBSection(Some(memory_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
    } {
        Ok(bitmap) if !bits.is_null() => bitmap,
        Ok(_) => {
            unsafe {
                let _ = DeleteDC(memory_dc);
                ReleaseDC(None, screen_dc);
            }
            return Err("无法分配桌面截图表".to_string());
        }
        Err(error) => {
            unsafe {
                let _ = DeleteDC(memory_dc);
                ReleaseDC(None, screen_dc);
            }
            return Err(format!("无法分配桌面截图表：{error}"));
        }
    };
    let old = unsafe { SelectObject(memory_dc, bitmap.into()) };
    let copied = unsafe {
        BitBlt(
            memory_dc,
            0,
            0,
            width,
            height,
            Some(screen_dc),
            x,
            y,
            SRCCOPY,
        )
    };
    let pixels = if copied.is_ok() {
        Some(unsafe { std::slice::from_raw_parts(bits as *const u8, byte_count) }.to_vec())
    } else {
        None
    };
    unsafe {
        SelectObject(memory_dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory_dc);
        ReleaseDC(None, screen_dc);
    }
    let pixels = pixels.ok_or_else(|| "桌面截图 BitBlt 失败".to_string())?;
    Ok(ScreenImage {
        origin_x: x,
        origin_y: y,
        pixels,
        width,
        height,
    })
}

fn normalized_selection(
    start: (i32, i32),
    end: (i32, i32),
    width: i32,
    height: i32,
) -> (i32, i32, i32, i32) {
    let clamp_x = |value: i32| value.clamp(0, width);
    let clamp_y = |value: i32| value.clamp(0, height);
    let x0 = clamp_x(start.0.min(end.0));
    let y0 = clamp_y(start.1.min(end.1));
    let x1 = clamp_x(start.0.max(end.0));
    let y1 = clamp_y(start.1.max(end.1));
    (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
}

fn set_full_window_region(hwnd: HWND) {
    unsafe {
        let _ = SetWindowRgn(hwnd, None, true);
    }
}

fn set_selection_hole(hwnd: HWND, width: i32, height: i32, rect: (i32, i32, i32, i32)) {
    if rect.2 <= 0 || rect.3 <= 0 {
        set_full_window_region(hwnd);
        return;
    }
    unsafe {
        let full = CreateRectRgn(0, 0, width, height);
        let hole = CreateRectRgn(rect.0, rect.1, rect.0 + rect.2, rect.1 + rect.3);
        let combined = CreateRectRgn(0, 0, 0, 0);
        if full.0.is_null() || hole.0.is_null() || combined.0.is_null() {
            let _ = DeleteObject(full.into());
            let _ = DeleteObject(hole.into());
            let _ = DeleteObject(combined.into());
            return;
        }
        let mode = CombineRgn(Some(combined), Some(full), Some(hole), RGN_DIFF);
        let _ = DeleteObject(full.into());
        let _ = DeleteObject(hole.into());
        if mode == RGN_ERROR {
            let _ = DeleteObject(combined.into());
            return;
        }
        // On success the system owns the region.
        if SetWindowRgn(hwnd, Some(combined), true) == 0 {
            let _ = DeleteObject(combined.into());
        }
    }
}

unsafe extern "system" fn overlay_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            OVERLAY.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    state.start = Some((x, y));
                    state.current = Some((x, y));
                    state.dragging = true;
                    state.result = None;
                }
            });
            let _ = SetCapture(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let mut hole = None;
            let mut dimensions = None;
            OVERLAY.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    if state.dragging {
                        if let Some(start) = state.start {
                            let width = state.image.width;
                            let height = state.image.height;
                            let old_end = state.current.unwrap_or(start);
                            let old_rect =
                                normalized_selection(start, old_end, width, height);
                            state.current = Some((x, y));
                            let new_rect = normalized_selection(start, (x, y), width, height);
                            if new_rect != old_rect {
                                hole = Some(new_rect);
                                dimensions = Some((width, height));
                            }
                        }
                    }
                }
            });
            if let (Some(rect), Some((width, height))) = (hole, dimensions) {
                set_selection_hole(hwnd, width, height, rect);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xffff) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let _ = ReleaseCapture();
            let mut accepted = false;
            let mut reset_region = false;
            OVERLAY.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    if state.dragging {
                        state.dragging = false;
                        if let Some(start) = state.start {
                            let rect = normalized_selection(
                                start,
                                (x, y),
                                state.image.width,
                                state.image.height,
                            );
                            if rect.2 >= 4 && rect.3 >= 4 {
                                state.result = Some(rect);
                                accepted = true;
                            } else {
                                state.start = None;
                                state.current = None;
                                reset_region = true;
                            }
                        } else {
                            reset_region = true;
                        }
                    }
                }
            });
            if accepted {
                let _ = DestroyWindow(hwnd);
            } else if reset_region {
                set_full_window_region(hwnd);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u32 == VK_ESCAPE.0 as u32 {
                let _ = ReleaseCapture();
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

fn crop_region(
    image: &ScreenImage,
    rect: (i32, i32, i32, i32),
) -> Result<CapturedRegion, String> {
    let (x, y, width, height) = rect;
    let source_stride = image.width as usize * 4;
    let row_bytes = width as usize * 4;
    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
    for row in y..y + height {
        let start = row as usize * source_stride + x as usize * 4;
        pixels.extend_from_slice(&image.pixels[start..start + row_bytes]);
    }
    Ok(CapturedRegion {
        pixels,
        width: width as u32,
        height: height as u32,
    })
}

fn parse_test_rect(value: &str) -> Option<(i32, i32, i32, i32)> {
    let mut parts = value.split(',');
    let x = parts.next()?.trim().parse().ok()?;
    let y = parts.next()?.trim().parse().ok()?;
    let width = parts.next()?.trim().parse().ok()?;
    let height = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((x, y, width, height))
}

fn run_overlay(image: ScreenImage) -> Result<Option<CapturedRegion>, String> {
    let auto_select = std::env::var("HYWOA_TEST_SCREENSHOT_SELECT")
        .ok()
        .and_then(|value| parse_test_rect(&value))
        .map(|(x, y, width, height)| {
            (
                x - image.origin_x,
                y - image.origin_y,
                width,
                height,
            )
        });
    let screen_x = image.origin_x;
    let screen_y = image.origin_y;
    let screen_width = image.width;
    let screen_height = image.height;
    OVERLAY.with(|cell| {
        *cell.borrow_mut() = Some(OverlayState {
            image,
            start: None,
            current: None,
            dragging: false,
            result: None,
        });
    });

    let hinstance = unsafe { GetModuleHandleW(None) }
        .map(|module| HINSTANCE(module.0))
        .map_err(|error| format!("获取模块句柄失败：{error}"))?;
    let cursor = unsafe { LoadCursorW(None, IDC_CROSS) }
        .map_err(|error| format!("加载鼠标指针失败：{error}"))?;
    let class_name: Vec<u16> = CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let black_brush = HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0);
    let window_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(overlay_window_proc),
        hInstance: hinstance,
        hCursor: cursor,
        hbrBackground: black_brush,
        lpszClassName: windows::core::PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&window_class as *const _) } == 0 {
        let error = unsafe { GetLastError() };
        if error != ERROR_CLASS_ALREADY_EXISTS {
            OVERLAY.with(|cell| {
                *cell.borrow_mut() = None;
            });
            return Err(format!("注册截图窗口类失败：{error:?}"));
        }
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            windows::core::PCWSTR(class_name.as_ptr()),
            w!("HyWoA 截图翻译"),
            WS_POPUP,
            screen_x,
            screen_y,
            screen_width,
            screen_height,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|error| format!("创建截图窗口失败：{error}"))?;

    if let Err(error) = unsafe {
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 130, LWA_ALPHA)
    } {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        OVERLAY.with(|cell| {
            *cell.borrow_mut() = None;
        });
        return Err(format!("设置截图覆盖层透明度失败：{error}"));
    }

    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            screen_x,
            screen_y,
            screen_width,
            screen_height,
            SWP_SHOWWINDOW,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetActiveWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        let _ = UpdateWindow(hwnd);
    }

    if let Some((x, y, width, height)) = auto_select {
        let point = |px: i32, py: i32| {
            LPARAM((((py as u32) & 0xffff) << 16 | ((px as u32) & 0xffff)) as isize)
        };
        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_LBUTTONDOWN,
                WPARAM(1),
                point(x, y),
            );
            let _ = PostMessageW(
                Some(hwnd),
                WM_MOUSEMOVE,
                WPARAM(1),
                point(x + width, y + height),
            );
            let _ = PostMessageW(
                Some(hwnd),
                WM_LBUTTONUP,
                WPARAM(0),
                point(x + width, y + height),
            );
        }
    }

    let mut message = MSG::default();
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    let state = OVERLAY.with(|cell| cell.borrow_mut().take());
    if let Some(state) = state {
        if let Some(rect) = state.result {
            return crop_region(&state.image, rect).map(Some);
        }
        return Ok(None);
    }
    Err("截图窗口状态丢失".to_string())
}

/// Captures the desktop and lets the user drag a translation region.
///
/// Returns `Ok(None)` when the user cancels with Esc or the right mouse button.
pub fn capture_selection() -> Result<Option<CapturedRegion>, String> {
    set_thread_dpi_awareness();
    let image = capture_virtual_screen()?;
    let region = run_overlay(image)?;
    if let Some(selected) = &region {
        if let Ok(path) = std::env::var("HYWOA_TEST_SCREENSHOT_DUMP") {
            let _ = std::fs::write(path, to_bmp(selected));
        }
    }
    Ok(region)
}

/// Encodes a top-down BGRA capture as a 32-bit bottom-up BMP for the OCR worker.
pub fn to_bmp(region: &CapturedRegion) -> Vec<u8> {
    let width = region.width as usize;
    let height = region.height as usize;
    let row_bytes = width * 4;
    let image_bytes = row_bytes * height;
    let file_size = 54 + image_bytes;
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_bytes as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for row in (0..height).rev() {
        let start = row * row_bytes;
        out.extend_from_slice(&region.pixels[start..start + row_bytes]);
    }
    out
}
