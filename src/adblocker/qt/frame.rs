// Stand-in window frame for the clipped KakaoTalk main window.
//
// DWM sizes the border, shadow, and rounded corners after the real window, not
// its region. A frame window kept right behind the main window, matching the
// visible part, supplies them instead. Its resize borders drive the main window.

use std::cell::Cell;
use std::sync::mpsc::sync_channel;
use std::thread;

use log::warn;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmGetWindowAttribute,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, FillRect, GetDC, GetPixel, HDC, InvalidateRect, ReleaseDC,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GW_HWNDNEXT, GetClientRect,
    GetForegroundWindow, GetMessageW, GetWindow, IsZoomed, MINMAXINFO, MSG, NCCALCSIZE_PARAMS,
    OBJID_WINDOW, PostMessageW, PostQuitMessage, RegisterClassW, SM_CXPADDEDBORDER, SM_CXSIZEFRAME,
    SMTO_ABORTIFHUNG, SW_HIDE, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOZORDER,
    SWP_SHOWWINDOW, SendMessageTimeoutW, SendMessageW, SetTimer, SetWindowPos, ShowWindow,
    WINEVENT_OUTOFCONTEXT, WM_CLOSE, WM_DESTROY, WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITSIZEMOVE,
    WM_GETMINMAXINFO, WM_NCACTIVATE, WM_NCCALCSIZE, WM_NCLBUTTONDBLCLK, WM_SIZING, WM_TIMER,
    WNDCLASSW, WS_CAPTION, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_THICKFRAME, WindowFromPoint,
};
use windows::core::{PCWSTR, w};

use super::{PhysicalPixels, REGION_LOCK, Region, region_box, set_region};
use crate::adblocker::{is_iconic, is_window, window_pid, window_rect};
use crate::win32::is_window_visible;

const CLASS: PCWSTR = w!("CleanKakaoFrame");
const RESYNC_INTERVAL_MS: u32 = 500;
const CORNER_RADIUS: i32 = 8;

thread_local! {
    static MAIN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static FRAME: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    /// Clipped-off height, set while the user is resizing.
    static SIZING: Cell<Option<i32>> = const { Cell::new(None) };
    /// Left and right fill, seen only through the antialiased corners.
    static FILL: Cell<[COLORREF; 2]> = const { Cell::new([COLORREF(0xFFFFFF); 2]) };
}

pub(super) struct FrameWindow(HWND);

impl FrameWindow {
    /// The window lives on its own thread: AdBlocker is driven from several
    /// threads under a lock, and none of them may own a window that another
    /// one would have to wait for.
    pub(super) fn spawn(main: HWND) -> Option<Self> {
        let main = main.0 as isize;
        let (created, frame) = sync_channel(1);
        thread::Builder::new()
            .name("kakaotalk-frame".into())
            .spawn(move || {
                run(HWND(main as *mut _), |hwnd| {
                    let _ = created.send(hwnd.map(|h| h.0 as isize));
                })
            })
            .ok()?;
        frame.recv().ok()?.map(|raw| Self(HWND(raw as *mut _)))
    }
}

impl Drop for FrameWindow {
    fn drop(&mut self) {
        // SAFETY: Posting to a destroyed window fails harmlessly.
        let _ = unsafe { PostMessageW(Some(self.0), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

/// Distances from the client area to the window edges of a KakaoTalk main
/// window, in physical px. The side and bottom borders are invisible.
pub(super) fn margins(dpi: u32) -> RECT {
    // SAFETY: GetSystemMetricsForDpi has no preconditions.
    let border = unsafe {
        GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    };
    RECT {
        left: border,
        top: (dpi as f32 / 96.0).round() as i32,
        right: border,
        bottom: border,
    }
}

pub(super) fn expand(rect: RECT, by: RECT) -> RECT {
    RECT {
        left: rect.left - by.left,
        top: rect.top - by.top,
        right: rect.right + by.right,
        bottom: rect.bottom + by.bottom,
    }
}

/// Slightly rounder than the DWM corner, so that the jagged region edge stays
/// hidden behind the smooth corner of the frame window.
pub(super) fn region_radius(dpi: u32) -> i32 {
    CORNER_RADIUS * dpi as i32 / 96 + 1
}

fn run(main: HWND, report: impl FnOnce(Option<HWND>)) {
    // Windows created on this thread inherit its awareness.
    let _dpi = PhysicalPixels::enter();
    MAIN.set(main);

    let class = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialized; re-registration fails harmlessly.
    // All strings are static.
    let frame = unsafe {
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            w!(""),
            WS_CAPTION | WS_THICKFRAME,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    };
    let frame = match frame {
        Ok(frame) => frame,
        Err(e) => {
            warn!("failed to create the KakaoTalk frame window: {e}");
            report(None);
            return;
        }
    };
    FRAME.set(frame);
    report(Some(frame));

    let corner = DWMWCP_ROUND;
    // SAFETY: `corner` is live and its size matches the attribute.
    let _ = unsafe {
        DwmSetWindowAttribute(
            frame,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of_val(&corner) as u32,
        )
    };

    let pid = window_pid(main);
    let hooks = [
        // Activation of any window can change the frame's active look.
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, 0),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND, pid),
        (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE, pid),
        (
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            pid,
        ),
    ]
    .map(|(min, max, pid)| {
        // SAFETY: Out-of-context hook with a static callback, delivered through
        // the message loop below.
        unsafe {
            SetWinEventHook(
                min,
                max,
                None,
                Some(on_event),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        }
    });
    // SAFETY: `frame` is a live window owned by this thread.
    unsafe { SetTimer(Some(frame), 1, RESYNC_INTERVAL_MS, None) };
    sample_fill();
    sync();

    let mut message = MSG::default();
    // SAFETY: Standard message loop; `message` is a valid out pointer.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        unsafe { DispatchMessageW(&message) };
    }
    for hook in hooks {
        // SAFETY: Each hook was installed by this thread and is removed once.
        let _ = unsafe { UnhookWinEvent(hook) };
    }
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND
        || (hwnd == MAIN.get() && object == OBJID_WINDOW.0 && child == CHILDID_SELF as i32)
    {
        sync();
    }
}

/// The on-screen part of the main window, or `None` when it needs no frame.
fn visible_part(main: HWND) -> Option<RECT> {
    // SAFETY: IsZoomed accepts any HWND value.
    let zoomed = unsafe { IsZoomed(main) }.as_bool();
    if !is_window_visible(main) || is_iconic(main) || zoomed || is_cloaked(main) {
        return None;
    }
    let (Region::Box(clip), Some(rect)) = (region_box(main), window_rect(main)) else {
        return None;
    };
    Some(RECT {
        right: rect.left + clip.right,
        bottom: rect.top + clip.bottom,
        ..rect
    })
}

fn sync() {
    if SIZING.get().is_some() {
        return;
    }
    let (main, frame) = (MAIN.get(), FRAME.get());
    let Some(visible) = visible_part(main) else {
        // SAFETY: `frame` is owned by this thread.
        let _ = unsafe { ShowWindow(frame, SW_HIDE) };
        return;
    };

    // SAFETY: GetDpiForWindow accepts any HWND value.
    let target = expand(visible, margins(unsafe { GetDpiForWindow(main) }));
    if window_rect(frame) != Some(target)
        || !is_window_visible(frame)
        || next_visible(main) != Some(frame)
    {
        // SAFETY: `frame` is owned by this thread; `main` only sets the order.
        let _ = unsafe {
            SetWindowPos(
                frame,
                Some(main),
                target.left,
                target.top,
                target.right - target.left,
                target.bottom - target.top,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            )
        };
    }
    // Mirror the active look. -1 keeps DefWindowProc from painting a caption.
    // SAFETY: Synchronous message to a window owned by this thread.
    unsafe {
        let active = GetForegroundWindow() == main;
        SendMessageW(
            frame,
            WM_NCACTIVATE,
            Some(WPARAM(active as usize)),
            Some(LPARAM(-1)),
        );
    }
}

fn next_visible(hwnd: HWND) -> Option<HWND> {
    // SAFETY: GetWindow accepts any HWND and fails at the end of the list.
    let mut next = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
    while let Some(hwnd) = next.filter(|h| !is_window_visible(*h)) {
        next = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
    }
    next
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is live and its size matches the attribute.
    let _ = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    cloaked != 0
}

fn sample_fill() {
    let main = MAIN.get();
    let Some(visible) = visible_part(main) else {
        return;
    };
    let y = visible.bottom - 3 * CORNER_RADIUS;
    let mut fill = FILL.get();
    // SAFETY: The screen DC is released below; the calls take plain points.
    unsafe {
        let screen = GetDC(None);
        for (color, x) in fill.iter_mut().zip([visible.left + 3, visible.right - 4]) {
            // Skip points covered by other windows.
            if WindowFromPoint(POINT { x, y }) == main {
                *color = GetPixel(screen, x, y);
            }
        }
        ReleaseDC(None, screen);
        if fill != FILL.get() {
            FILL.set(fill);
            let _ = InvalidateRect(Some(FRAME.get()), None, true);
        }
    }
}

/// Applies a frame rect the user is dragging out to the main window.
fn resize_main(frame_rect: RECT, clipped_height: i32) {
    let main = MAIN.get();
    // SAFETY: GetDpiForWindow accepts any HWND value.
    let dpi = unsafe { GetDpiForWindow(main) };
    let m = margins(dpi);
    let (left, top) = (frame_rect.left + m.left, frame_rect.top + m.top);
    let width = frame_rect.right - m.right - left;
    let height = frame_rect.bottom - m.bottom - top;
    let _lock = REGION_LOCK.lock().unwrap();
    // SAFETY: `main` is the KakaoTalk window this frame was created for.
    let _ = unsafe {
        SetWindowPos(
            main,
            None,
            left,
            top,
            width,
            height + clipped_height,
            SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING,
        )
    };
    set_region(main, Some((width, height, region_radius(dpi))));
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let main = MAIN.get();
    match msg {
        WM_NCCALCSIZE if wp.0 != 0 => {
            // SAFETY: With a nonzero wParam, lParam points to NCCALCSIZE_PARAMS.
            let rect = unsafe { &mut (*(lp.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0] };
            // SAFETY: GetDpiForWindow accepts any HWND value.
            let m = margins(unsafe { GetDpiForWindow(hwnd) });
            rect.left += m.left;
            rect.top += m.top;
            rect.right -= m.right;
            rect.bottom -= m.bottom;
            return LRESULT(0);
        }
        WM_ERASEBKGND => {
            let mut rect = RECT::default();
            // SAFETY: wParam is the device context to erase; brushes are freed.
            unsafe {
                let _ = GetClientRect(hwnd, &mut rect);
                let middle = rect.right / 2;
                let halves = [
                    RECT {
                        right: middle,
                        ..rect
                    },
                    RECT {
                        left: middle,
                        ..rect
                    },
                ];
                for (half, color) in halves.iter().zip(FILL.get()) {
                    let brush = CreateSolidBrush(color);
                    FillRect(HDC(wp.0 as *mut _), half, brush);
                    let _ = DeleteObject(brush.into());
                }
            }
            return LRESULT(1);
        }
        WM_GETMINMAXINFO => {
            // Qt enforces its minimum size only through this message.
            // SAFETY: System messages are marshaled across processes, and lParam
            // points to MINMAXINFO.
            let info = unsafe {
                SendMessageTimeoutW(main, msg, wp, lp, SMTO_ABORTIFHUNG, 200, None);
                &mut *(lp.0 as *mut MINMAXINFO)
            };
            // SAFETY: GetDpiForWindow accepts any HWND value.
            let m = margins(unsafe { GetDpiForWindow(hwnd) });
            info.ptMinTrackSize.x += m.left + m.right;
            info.ptMinTrackSize.y += m.top + m.bottom;
            return LRESULT(0);
        }
        WM_ENTERSIZEMOVE => {
            if let (Region::Box(clip), Some(rect)) = (region_box(main), window_rect(main)) {
                SIZING.set(Some(rect.bottom - rect.top - clip.bottom));
            }
        }
        WM_SIZING => {
            if let Some(clipped_height) = SIZING.get() {
                // SAFETY: lParam points to the proposed window rect.
                resize_main(unsafe { *(lp.0 as *const RECT) }, clipped_height);
            }
        }
        WM_EXITSIZEMOVE => {
            SIZING.set(None);
            sync();
        }
        // The default stretches this window alone to the full screen height.
        WM_NCLBUTTONDBLCLK => return LRESULT(0),
        WM_TIMER => {
            if is_window(main) {
                sample_fill();
                sync();
            } else {
                // SAFETY: `hwnd` is owned by this thread.
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            // SAFETY: Ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: Forwards the unmodified message to the default handler.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
