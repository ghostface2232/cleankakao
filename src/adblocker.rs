// Core ad-blocking logic for KakaoTalk windows.
//
// The KakaoTalk main window exposes named EVA_ChildWindow panes such as
// OnlineMainView and LockModeView. Resize those known panes to cover the
// bottom ad strip, and hide only narrow, well-scoped ad windows. Avoid
// SetWindowRgn on KakaoTalk/CEF windows: clipping those compositor-backed
// children can leave the main client area black until KakaoTalk repaints or
// restarts.
//
// The above applies to the legacy EVA client; the Qt client is handled in `qt`.

mod qt;

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Arc, RwLock};

use log::{debug, info};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, RDW_ALLCHILDREN,
    RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW, REDRAW_WINDOW_FLAGS, RedrawWindow,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumThreadWindows, EnumWindows, FindWindowW, GWL_STYLE, GetParent,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, HWND_TOP, IsIconic, IsWindow, SW_HIDE,
    SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos, ShowWindow,
    WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use crate::config::Config;
use crate::constants::is_kakaotalk_exe;
use crate::process_watcher::find_kakaotalk_main_hwnd;
use crate::win32::{class_name, is_qt_window_class, is_window_visible, window_text};
use qt::QtAds;

// The bottom ad strip is covered by shrinking the main-view height by 31 px;
// the lock-screen view only needs the 2 px shadow compensation on width.
const LAYOUT_SHADOW_PADDING: i32 = 2;
const MAIN_VIEW_BOTTOM_PADDING: i32 = 31;

// Conservative fallback for a direct empty EVA_ChildWindow ad slot. Retain
// the legacy 91 px height and accept the observed 100 logical px slot
// (150 physical px at 150% scaling). Keep both height bands tight to avoid
// hiding legitimate KakaoTalk panes that merely look like small empty windows.
const DIRECT_BANNER_HEIGHTS: [i32; 2] = [91, 100];
const DIRECT_BANNER_HEIGHT_TOLERANCE_PX: i32 = 2;
const DIRECT_BANNER_MIN_WIDTH_RATIO: f32 = 0.70;
const DIRECT_BANNER_BOTTOM_TOLERANCE_PX: i32 = 12;

const POPUP_MIN_DIM: i32 = 80;
const POPUP_MAX_DIM: i32 = 900;

// Rich-pop ads are rendered natively (no CEF child) as a card anchored to the
// bottom-right corner of the work area, where KakaoTalk message alerts also
// appear. Alerts are short strips, so the card-like aspect ratio of the single
// content pane (observed 300x189) is what separates the two.
const RICH_POP_CORNER_TOLERANCE_PX: i32 = 64;
const RICH_POP_MIN_ASPECT: f32 = 1.5;
const RICH_POP_MAX_ASPECT: f32 = 1.7;
const RICH_POP_MIN_CONTENT_WIDTH_RATIO: f32 = 0.8;

#[derive(Debug, Clone, Copy)]
struct WindowState {
    pid: u32,
    rect: RECT,
    visible: bool,
    kind: RestoreKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreKind {
    ResizedPane,
    HiddenWindow,
    HiddenPopup,
}

#[derive(Debug, Clone, Copy)]
pub enum AdWindow {
    MainView { hwnd: HWND, width: i32, height: i32 },
    BannerSlot { hwnd: HWND },
    Popup { hwnd: HWND },
}

impl AdWindow {
    pub fn hwnd(&self) -> HWND {
        match *self {
            AdWindow::MainView { hwnd, .. }
            | AdWindow::BannerSlot { hwnd }
            | AdWindow::Popup { hwnd } => hwnd,
        }
    }
}

pub struct AdBlocker {
    config: Arc<RwLock<Config>>,
    main_hwnd: Option<HWND>,
    original: HashMap<isize, WindowState>,
    qt_ads: Option<QtAds>,
}

// SAFETY: HWND values are opaque Win32 handles that may be passed between
// threads. AdBlocker mutates its cached handles and restore state only through
// external synchronization (`Mutex<AdBlocker>` in main), so moving it to the
// watcher/reapply worker threads is sound.
unsafe impl Send for AdBlocker {}

impl AdBlocker {
    pub fn new(config: Arc<RwLock<Config>>) -> Self {
        Self {
            config,
            main_hwnd: None,
            original: HashMap::new(),
            qt_ads: None,
        }
    }

    pub fn main_hwnd(&self) -> Option<HWND> {
        self.main_hwnd.filter(|h| is_window(*h))
    }

    pub fn reset(&mut self) {
        self.main_hwnd = None;
        self.original.clear();
        self.qt_ads = None;
    }

    pub fn has_pending_restore(&self) -> bool {
        !self.original.is_empty() || self.qt_ads.is_some()
    }

    pub fn apply_all(&mut self) {
        if let Some(main) = self.locate_main_window() {
            self.apply(Some(main), window_pid(main));
        }
    }

    pub fn apply_for_pid(&mut self, pid: u32) {
        let main = self
            .main_hwnd()
            .filter(|hwnd| window_pid(*hwnd) == pid)
            .or_else(|| find_kakaotalk_main_hwnd(pid));
        self.main_hwnd = main;
        self.apply(main, pid);
    }

    fn apply(&mut self, main: Option<HWND>, pid: u32) {
        if pid == 0 || !is_kakaotalk_process(pid) {
            return;
        }

        let cfg = self.config.read().unwrap().clone();

        if cfg.ad_block_popup {
            for ad in find_popup_ads(main, pid) {
                self.remove_ad(&ad, pid);
            }
        }

        // Resizing a hidden CEF pane leaves it black on restore. Defer
        // changes to the main layout until KakaoTalk shows the window.
        let Some(main) = main.filter(|hwnd| !is_iconic(*hwnd) && is_window_visible(*hwnd)) else {
            return;
        };

        if cfg.ad_block_banner {
            for ad in self.find_main_window_ads(main, pid) {
                self.remove_ad(&ad, pid);
            }
            self.sync_qt_ads(main, pid);
        } else {
            self.restore_qt_ads();
        }

        if cfg.ad_block_popup
            && let Some(main_rect) = window_rect(main)
        {
            for hwnd in enum_related_process_windows(main, pid) {
                if is_bottom_banner_frame(hwnd, main, &main_rect) {
                    self.remove_ad(&AdWindow::BannerSlot { hwnd }, pid);
                }
            }
        }
    }

    fn sync_qt_ads(&mut self, main: HWND, pid: u32) {
        self.qt_ads.take_if(|ads| !ads.is_live());
        if self.qt_ads.is_none() {
            self.qt_ads = QtAds::find(main, pid);
        }
        if let Some(ads) = &mut self.qt_ads {
            ads.apply();
        }
    }

    fn restore_qt_ads(&mut self) {
        if self.qt_ads.as_mut().is_some_and(QtAds::restore) {
            self.qt_ads = None;
        }
    }

    pub fn restore_all(&mut self) {
        self.restore_qt_ads();
        if self.original.is_empty() {
            return;
        }

        let restore_layout = self
            .main_hwnd()
            .or_else(|| self.locate_main_window())
            .is_none_or(|main| !is_iconic(main) && is_window_visible(main));

        let mut states: Vec<_> = self
            .original
            .extract_if(|_, state| restore_layout || state.kind == RestoreKind::HiddenPopup)
            .collect();
        states.sort_by_key(|(_, state)| state.kind != RestoreKind::ResizedPane);

        let mut redraw_main_for_pid = None;
        for (raw, state) in states {
            let hwnd = HWND(raw as *mut c_void);
            if window_pid(hwnd) != state.pid || !is_kakaotalk_process(state.pid) {
                continue;
            }

            if state.kind != RestoreKind::HiddenPopup {
                redraw_main_for_pid = Some(state.pid);
            }

            match state.kind {
                RestoreKind::ResizedPane => {
                    let width = state.rect.right - state.rect.left;
                    let height = state.rect.bottom - state.rect.top;
                    if width > 0 && height > 0 {
                        // SAFETY: `hwnd` is live. We only restore the saved
                        // size because child-window x/y values from
                        // GetWindowRect are in screen coordinates, while
                        // SetWindowPos expects parent client coordinates for
                        // children.
                        let _ = unsafe {
                            SetWindowPos(
                                hwnd,
                                Some(HWND_TOP),
                                0,
                                0,
                                width,
                                height,
                                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
                            )
                        };
                    }
                }
                RestoreKind::HiddenWindow => {
                    let cmd = if state.visible { SW_SHOW } else { SW_HIDE };
                    // SAFETY: `hwnd` is live and ShowWindow accepts any valid
                    // HWND. Restore hidden ad windows only after resized panes
                    // are back to their original size, so compositor-backed
                    // ad children do not paint over the expanded main view.
                    let _ = unsafe { ShowWindow(hwnd, cmd) };
                    update_window(hwnd);
                }
                RestoreKind::HiddenPopup => {
                    // SAFETY: The popup belongs to the verified KakaoTalk PID.
                    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
                }
            }
        }

        if let Some(main) = self.main_hwnd()
            && redraw_main_for_pid == Some(window_pid(main))
        {
            update_window(main);
        }
    }

    fn locate_main_window(&mut self) -> Option<HWND> {
        if let Some(h) = self.main_hwnd {
            if is_window(h) {
                return Some(h);
            }
        }

        let h = find_kakaotalk_window();
        self.main_hwnd = h;
        if let Some(h) = h {
            info!("acquired KakaoTalk main hwnd: {:?}", h.0);
        }
        h
    }

    fn find_main_window_ads(&self, main: HWND, pid: u32) -> Vec<AdWindow> {
        let main_rect = match window_rect(main) {
            Some(r) => r,
            None => return Vec::new(),
        };
        let main_width = main_rect.right - main_rect.left;
        let main_height = main_rect.bottom - main_rect.top;
        if main_width <= 0 || main_height <= 0 {
            return Vec::new();
        }

        let children = enum_direct_children(main);
        let mut out = Vec::new();
        let mut has_known_main_view = false;

        for &child in &children {
            if window_pid(child) != pid {
                continue;
            }

            let class = class_name(child);
            if class != "EVA_ChildWindow" {
                continue;
            }

            let text = window_text(child);
            if text.starts_with("OnlineMainView") {
                has_known_main_view = true;
                out.push(AdWindow::MainView {
                    hwnd: child,
                    width: main_width - LAYOUT_SHADOW_PADDING,
                    height: main_height - MAIN_VIEW_BOTTOM_PADDING,
                });
            } else if text.starts_with("LockModeView") {
                has_known_main_view = true;
                out.push(AdWindow::MainView {
                    hwnd: child,
                    width: main_width - LAYOUT_SHADOW_PADDING,
                    height: main_height,
                });
            }
        }

        if has_known_main_view {
            for child in children {
                if self.is_direct_banner_slot(main, child, pid, &main_rect) {
                    out.push(AdWindow::BannerSlot { hwnd: child });
                }
            }
        }

        out
    }

    fn is_direct_banner_slot(&self, main: HWND, child: HWND, pid: u32, main_rect: &RECT) -> bool {
        if window_pid(child) != pid || !is_window_visible(child) {
            return false;
        }
        if parent_hwnd(child).map(|p| p.0) != Some(main.0) {
            return false;
        }
        let class = class_name(child);
        let is_banner_class = class == "EVA_ChildWindow" || class == "EVA_Window_Dblclk";
        if !is_banner_class || !window_text(child).is_empty() {
            return false;
        }
        // KakaoTalk uses _EVA_ descendants for custom scroll surfaces. The
        // reference implementation avoids closing these, and we avoid hiding
        // them for the same false-positive reason.
        if has_descendant_class_prefix(child, "_EVA_") {
            return false;
        }

        let rect = match window_rect(child) {
            Some(r) => r,
            None => return false,
        };
        is_bottom_banner_rect(main_rect, &rect)
    }

    fn remove_ad(&mut self, ad: &AdWindow, pid: u32) {
        if window_pid(ad.hwnd()) != pid {
            return;
        }

        match *ad {
            AdWindow::MainView {
                hwnd,
                width,
                height,
            } => {
                if !is_window(hwnd) || width <= 0 || height <= 0 {
                    return;
                }

                let current = match window_rect(hwnd) {
                    Some(r) => r,
                    None => return,
                };
                let current_w = current.right - current.left;
                let current_h = current.bottom - current.top;
                if current_w == width && current_h == height {
                    return;
                }

                self.save_state(hwnd, pid, RestoreKind::ResizedPane);
                update_window(hwnd);
                // SAFETY: `hwnd` is live. SWP_NOMOVE avoids mixing screen
                // and parent-client coordinates. This is a child main-view
                // window, so moving it to the top of its sibling stack lets
                // the expanded content cover the old banner slot without
                // affecting top-level KakaoTalk/chat-window ordering.
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        0,
                        0,
                        width,
                        height,
                        SWP_NOACTIVATE | SWP_NOMOVE,
                    )
                };
                if let Some(main) = self.main_hwnd {
                    update_window(main);
                }
            }
            AdWindow::BannerSlot { hwnd } | AdWindow::Popup { hwnd } => {
                if !is_window(hwnd) || !is_window_visible(hwnd) {
                    return;
                }
                let kind = match ad {
                    AdWindow::Popup { .. } => RestoreKind::HiddenPopup,
                    _ => RestoreKind::HiddenWindow,
                };
                self.save_state(hwnd, pid, kind);
                // SAFETY: `hwnd` is live and this is the documented way to
                // hide a child/top-level window without clipping the CEF
                // compositor tree into a black frame.
                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
                if kind == RestoreKind::HiddenWindow
                    && let Some(main) = self.main_hwnd
                {
                    update_window(main);
                }
            }
        }
    }

    fn save_state(&mut self, hwnd: HWND, pid: u32, kind: RestoreKind) {
        let key = hwnd.0 as isize;
        if self.original.contains_key(&key) {
            return;
        }

        if let Some(rect) = window_rect(hwnd) {
            self.original.insert(
                key,
                WindowState {
                    pid,
                    rect,
                    visible: is_window_visible(hwnd),
                    kind,
                },
            );
        }
    }
}

pub fn find_kakaotalk_window() -> Option<HWND> {
    let titles: [PCWSTR; 3] = [w!("카카오톡"), w!("KakaoTalk"), w!("カカオトーク")];
    for title in titles {
        // SAFETY: `title` is a static null-terminated UTF-16 literal. A null
        // class name is FindWindowW's documented "any class" sentinel.
        if let Ok(h) = unsafe { FindWindowW(PCWSTR::null(), title) } {
            if !h.is_invalid() {
                return Some(h);
            }
        }
    }

    let mut found: Option<HWND> = None;
    let lparam = LPARAM(&mut found as *mut Option<HWND> as isize);
    // SAFETY: `found` outlives this synchronous EnumWindows call; the
    // callback writes through `lparam` into the live Option<HWND>.
    let _ = unsafe { EnumWindows(Some(enum_top_level_by_image), lparam) };
    found
}

unsafe extern "system" fn enum_top_level_by_image(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = lparam.0 as *mut Option<HWND>;

    if !is_window_visible(hwnd) {
        return BOOL(1);
    }
    let pid = window_pid(hwnd);
    if pid == 0 || !is_kakaotalk_process(pid) {
        return BOOL(1);
    }
    if (get_style(hwnd) as u32) & WS_POPUP.0 != 0 {
        return BOOL(1);
    }
    if window_text(hwnd).is_empty() {
        return BOOL(1);
    }

    // SAFETY: `out` points to the live Option<HWND> passed by
    // find_kakaotalk_window during this synchronous EnumWindows call.
    unsafe { *out = Some(hwnd) };
    BOOL(0)
}

fn enum_descendants(parent: HWND) -> Vec<HWND> {
    let mut buf: Vec<HWND> = Vec::new();
    let lparam = LPARAM(&mut buf as *mut Vec<HWND> as isize);
    // SAFETY: `buf` outlives this synchronous EnumChildWindows call; the
    // callback writes into the live Vec via `lparam`.
    let _ = unsafe { EnumChildWindows(Some(parent), Some(collect_descendant), lparam) };
    buf
}

unsafe extern "system" fn collect_descendant(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let buf = lparam.0 as *mut Vec<HWND>;
    // SAFETY: `buf` points to the live Vec passed by enum_descendants.
    unsafe { (*buf).push(hwnd) };
    BOOL(1)
}

fn enum_direct_children(parent: HWND) -> Vec<HWND> {
    enum_descendants(parent)
        .into_iter()
        .filter(|h| parent_hwnd(*h).map(|p| p.0) == Some(parent.0))
        .collect()
}

fn has_descendant_class_prefix(hwnd: HWND, prefix: &str) -> bool {
    enum_descendants(hwnd)
        .into_iter()
        .any(|child| class_name(child).starts_with(prefix))
}

fn has_chrome_descendant(hwnd: HWND) -> bool {
    enum_descendants(hwnd).into_iter().any(|child| {
        let text = window_text(child);
        text == "Chrome Legacy Window"
    })
}

fn is_bottom_banner_rect(main_rect: &RECT, rect: &RECT) -> bool {
    let main_width = main_rect.right - main_rect.left;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let near_bottom = (main_rect.bottom - rect.bottom).abs() <= DIRECT_BANNER_BOTTOM_TOLERANCE_PX;
    let wide_enough = (width as f32) >= (main_width as f32) * DIRECT_BANNER_MIN_WIDTH_RATIO;
    let exact_height = DIRECT_BANNER_HEIGHTS
        .iter()
        .any(|expected| (height - expected).abs() <= DIRECT_BANNER_HEIGHT_TOLERANCE_PX);

    near_bottom && wide_enough && exact_height
}

struct PopupCtx {
    main: Option<HWND>,
    main_rect: Option<RECT>,
    pid: u32,
    seen: HashSet<isize>,
    out: Vec<AdWindow>,
}

fn find_popup_ads(main: Option<HWND>, pid: u32) -> Vec<AdWindow> {
    let mut ctx = PopupCtx {
        main,
        main_rect: main.and_then(window_rect),
        pid,
        seen: HashSet::new(),
        out: Vec::new(),
    };
    let lparam = LPARAM(&mut ctx as *mut PopupCtx as isize);
    // SAFETY: ctx outlives this synchronous EnumWindows call.
    let _ = unsafe { EnumWindows(Some(collect_popup), lparam) };
    if let Some(thread_id) = main.map(window_thread_id).filter(|id| *id != 0) {
        // SAFETY: ctx still outlives this synchronous EnumThreadWindows call.
        let _ = unsafe { EnumThreadWindows(thread_id, Some(collect_popup), lparam) };
    }
    ctx.out
}

fn enum_related_process_windows(main_hwnd: HWND, pid: u32) -> Vec<HWND> {
    struct Ctx {
        pid: u32,
        out: Vec<HWND>,
    }

    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points at the live Ctx created in
        // enum_related_process_windows.
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        if window_pid(hwnd) == ctx.pid {
            ctx.out.push(hwnd);
        }
        BOOL(1)
    }

    let mut ctx = Ctx {
        pid,
        out: Vec::new(),
    };
    let lparam = LPARAM(&mut ctx as *mut Ctx as isize);
    // SAFETY: ctx outlives this synchronous EnumWindows call.
    let _ = unsafe { EnumWindows(Some(collect), lparam) };
    let thread_id = window_thread_id(main_hwnd);
    if thread_id != 0 {
        // SAFETY: ctx outlives this synchronous EnumThreadWindows call.
        let _ = unsafe { EnumThreadWindows(thread_id, Some(collect), lparam) };
    }
    let parents = ctx.out.clone();
    for parent in parents {
        for child in enum_descendants(parent) {
            if window_pid(child) == pid {
                ctx.out.push(child);
            }
        }
    }
    ctx.out.sort_by_key(|h| h.0 as isize);
    ctx.out.dedup_by_key(|h| h.0 as isize);
    ctx.out
}

fn is_bottom_banner_frame(hwnd: HWND, main: HWND, main_rect: &RECT) -> bool {
    if !is_window_visible(hwnd) {
        return false;
    }
    if class_name(hwnd) != "EVA_Window_Dblclk" || !window_text(hwnd).is_empty() {
        return false;
    }
    if parent_hwnd(hwnd) != Some(main) {
        return false;
    }
    let rect = match window_rect(hwnd) {
        Some(r) => r,
        None => return false,
    };
    is_bottom_banner_rect(main_rect, &rect)
}

unsafe extern "system" fn collect_popup(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points at the live PopupCtx on find_popup_ads's
    // stack frame; the callback runs synchronously.
    let ctx = unsafe { &mut *(lparam.0 as *mut PopupCtx) };
    let key = hwnd.0 as isize;

    if Some(hwnd) == ctx.main || !ctx.seen.insert(key) {
        return BOOL(1);
    }
    if !is_window_visible(hwnd) {
        return BOOL(1);
    }
    if window_pid(hwnd) != ctx.pid {
        return BOOL(1);
    }
    if (get_style(hwnd) as u32) & WS_POPUP.0 == 0 {
        return BOOL(1);
    }

    let rect = match window_rect(hwnd) {
        Some(r) => r,
        None => return BOOL(1),
    };
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if !(POPUP_MIN_DIM..=POPUP_MAX_DIM).contains(&w)
        || !(POPUP_MIN_DIM..=POPUP_MAX_DIM).contains(&h)
    {
        return BOOL(1);
    }

    let title = window_text(hwnd);
    let class = class_name(hwnd);
    let parent = parent_hwnd(hwnd);
    let owned_by_main = parent.is_some() && parent == ctx.main;
    if owned_by_main
        && (class == "EVA_Window_Dblclk" || is_qt_window_class(&class))
        && ctx
            .main_rect
            .as_ref()
            .is_some_and(|main| is_bottom_banner_rect(main, &rect))
    {
        return BOOL(1);
    }

    let is_kakaotalk_ad_popup_shape = match class.as_str() {
        "EVA_Window" => title.is_empty() && parent.is_none(),
        "EVA_Window_Dblclk" => title.is_empty() && owned_by_main,
        _ => false,
    };
    let is_ad = (is_kakaotalk_ad_popup_shape && has_chrome_descendant(hwnd))
        || is_corner_rich_popup(hwnd, &class, &title, &rect)
        || (is_qt_window_class(&class) && qt::is_popup_ad(hwnd, &rect));
    if !is_ad {
        return BOOL(1);
    }

    debug!(
        "popup candidate hwnd={:?} class={} size={}x{} title={:?}",
        hwnd.0, class, w, h, title
    );
    ctx.out.push(AdWindow::Popup { hwnd });
    BOOL(1)
}

fn is_corner_rich_popup(hwnd: HWND, class: &str, title: &str, rect: &RECT) -> bool {
    if !matches!(class, "EVA_Window" | "EVA_Window_Dblclk") || !title.is_empty() {
        return false;
    }
    if !monitor_work_area(hwnd).is_some_and(|work| is_corner_anchored(&work, rect)) {
        return false;
    }
    enum_direct_children(hwnd).into_iter().any(|child| {
        is_window_visible(child)
            && class_name(child) == "EVA_ChildWindow"
            && window_text(child).is_empty()
            && window_rect(child).is_some_and(|content| is_rich_pop_content_rect(rect, &content))
    })
}

fn is_corner_anchored(work: &RECT, rect: &RECT) -> bool {
    (work.right - rect.right).abs() <= RICH_POP_CORNER_TOLERANCE_PX
        && (work.bottom - rect.bottom).abs() <= RICH_POP_CORNER_TOLERANCE_PX
}

fn is_rich_pop_content_rect(frame: &RECT, content: &RECT) -> bool {
    let frame_width = frame.right - frame.left;
    let width = content.right - content.left;
    let height = content.bottom - content.top;
    if frame_width <= 0 || width <= 0 || height <= 0 {
        return false;
    }
    let aspect = width as f32 / height as f32;
    (width as f32) >= (frame_width as f32) * RICH_POP_MIN_CONTENT_WIDTH_RATIO
        && (RICH_POP_MIN_ASPECT..=RICH_POP_MAX_ASPECT).contains(&aspect)
}

fn monitor_work_area(hwnd: HWND) -> Option<RECT> {
    // SAFETY: MonitorFromWindow accepts any HWND; MONITOR_DEFAULTTONEAREST
    // always yields a monitor handle for a live window.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a live stack MONITORINFO with cbSize initialized as
    // GetMonitorInfoW requires.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid: u32 = 0;
    // SAFETY: `pid` is a live stack u32. GetWindowThreadProcessId accepts a
    // HWND and writes the owning process id when available.
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

fn window_thread_id(hwnd: HWND) -> u32 {
    // SAFETY: Passing None for the PID out parameter is documented; the
    // return value is the owning thread id or 0 for invalid HWNDs.
    unsafe { GetWindowThreadProcessId(hwnd, None) }
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live stack RECT. GetWindowRect either fills it
    // and returns Ok or leaves it untouched and returns Err.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok().map(|_| rect)
}

fn is_window(hwnd: HWND) -> bool {
    // SAFETY: IsWindow accepts any handle value and returns FALSE for
    // invalid handles.
    unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

fn is_iconic(hwnd: HWND) -> bool {
    // SAFETY: IsIconic accepts any HWND value.
    unsafe { IsIconic(hwnd) }.as_bool()
}

fn get_style(hwnd: HWND) -> i32 {
    // SAFETY: GetWindowLongW reads a 32-bit per-window slot.
    unsafe { GetWindowLongW(hwnd, GWL_STYLE) }
}

fn parent_hwnd(hwnd: HWND) -> Option<HWND> {
    // SAFETY: GetParent accepts any HWND and returns no parent/invalid via
    // Err or an invalid HWND.
    match unsafe { GetParent(hwnd) } {
        Ok(p) if !p.is_invalid() => Some(p),
        _ => None,
    }
}

fn update_window(hwnd: HWND) {
    if !is_window(hwnd) {
        return;
    }
    const FLAGS: REDRAW_WINDOW_FLAGS =
        REDRAW_WINDOW_FLAGS(RDW_INVALIDATE.0 | RDW_ERASE.0 | RDW_ALLCHILDREN.0 | RDW_UPDATENOW.0);
    // SAFETY: `hwnd` was verified live; None update-rect and update-region
    // mean "the entire window".
    let _ = unsafe { RedrawWindow(Some(hwnd), None, None, FLAGS) };
}

fn is_kakaotalk_process(pid: u32) -> bool {
    // SAFETY: OpenProcess with PROCESS_QUERY_LIMITED_INFORMATION is the
    // documented minimum access for QueryFullProcessImageNameW.
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => h,
        Err(_) => return false,
    };

    let mut buf = [0u16; 1024];
    let mut size: u32 = buf.len() as u32;
    // SAFETY: `handle` is live; `size` bounds the write into `buf`.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
    }
    .is_ok();
    // SAFETY: `handle` was returned by OpenProcess and is not used after
    // CloseHandle.
    let _ = unsafe { CloseHandle(handle) };

    if !ok || size == 0 {
        return false;
    }
    let full = String::from_utf16_lossy(&buf[..size as usize]);
    full.rsplit(['\\', '/'])
        .next()
        .is_some_and(is_kakaotalk_exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_banner_rect_matches_expected_geometry() {
        let main = rect(100, 100, 700, 900);
        let banner = rect(120, 809, 680, 900);

        assert!(is_bottom_banner_rect(&main, &banner));
    }

    #[test]
    fn bottom_banner_rect_allows_small_height_and_bottom_tolerance() {
        let main = rect(0, 0, 600, 800);

        assert!(is_bottom_banner_rect(&main, &rect(0, 707, 600, 798)));
        assert!(is_bottom_banner_rect(&main, &rect(0, 709, 600, 802)));
    }

    #[test]
    fn bottom_banner_rect_rejects_wrong_height_bottom_or_width() {
        let main = rect(0, 0, 600, 800);

        assert!(!is_bottom_banner_rect(&main, &rect(0, 680, 600, 800)));
        assert!(!is_bottom_banner_rect(&main, &rect(0, 709, 600, 780)));
        assert!(!is_bottom_banner_rect(&main, &rect(0, 709, 419, 800)));
    }

    #[test]
    fn bottom_banner_rect_accepts_only_supported_height_bands() {
        let main = rect(0, 0, 600, 800);

        for height in [89, 91, 93, 98, 100, 102] {
            assert!(is_bottom_banner_rect(
                &main,
                &rect(0, 800 - height, 600, 800)
            ));
        }
        for height in [88, 94, 97, 103, 120, 150] {
            assert!(!is_bottom_banner_rect(
                &main,
                &rect(0, 800 - height, 600, 800)
            ));
        }
        assert!(!is_bottom_banner_rect(&main, &rect(0, 650, 419, 800)));
        assert!(!is_bottom_banner_rect(&main, &rect(0, 630, 600, 780)));
    }

    #[test]
    fn qt_banner_geometry_matches_observed_window() {
        // Observed at 150% scaling, in the logical pixels this DPI-unaware
        // process sees.
        let main = rect(2006, 197, 2421, 979);
        let banner = rect(2013, 871, 2413, 971);

        assert!(is_bottom_banner_rect(&main, &banner));
    }

    #[test]
    fn rich_pop_matches_reported_corner_card() {
        // Reported rich pop on a 2560x1440 screen with a 48 px taskbar.
        let work = rect(0, 0, 2560, 1392);
        let card = rect(2250, 1180, 2550, 1369);

        assert!(is_corner_anchored(&work, &card));
        assert!(is_rich_pop_content_rect(&card, &card));
    }

    #[test]
    fn rich_pop_rejects_off_corner_or_alert_strip() {
        let work = rect(0, 0, 2560, 1392);

        // Centered dialog of the same size.
        assert!(!is_corner_anchored(&work, &rect(1130, 600, 1430, 789)));
        // Bottom-left corner.
        assert!(!is_corner_anchored(&work, &rect(10, 1180, 310, 1369)));
        // Short message-alert strip in the same corner.
        let alert = rect(2250, 1279, 2550, 1369);
        assert!(!is_rich_pop_content_rect(&alert, &alert));
        // Content pane much narrower than its frame.
        assert!(!is_rich_pop_content_rect(
            &rect(2150, 1180, 2550, 1369),
            &rect(2250, 1180, 2550, 1369)
        ));
    }

    /// Spawns real top-level windows that mimic the reported rich pop (and
    /// near-miss shapes) in this test process, then runs the popup detector
    /// and hider against them. The KakaoTalk image check lives in `apply`, so
    /// the detector can be pointed at this process's PID. Windows briefly
    /// appear in the bottom-right corner. Run with:
    ///     cargo test -- --ignored --nocapture rich_pop_fake_windows
    #[test]
    #[ignore]
    fn rich_pop_fake_windows() {
        use windows::Win32::Foundation::{LRESULT, POINT, WPARAM};
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE,
            WNDCLASSW, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_VISIBLE,
        };

        unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            // SAFETY: Forwards the unmodified message to the default handler.
            unsafe { DefWindowProcW(h, m, w, l) }
        }

        const FAKE: PCWSTR = w!("CleanKakao_FakeWindow");
        for class in [
            w!("EVA_Window"),
            w!("EVA_Window_Dblclk"),
            w!("EVA_ChildWindow"),
            FAKE,
        ] {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                lpszClassName: class,
                ..Default::default()
            };
            // SAFETY: `wc` is fully initialized and `class` is a static literal.
            unsafe { RegisterClassW(&wc) };
        }

        // SAFETY: MonitorFromPoint accepts any point; DEFAULTTOPRIMARY always
        // returns a monitor.
        let primary = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a live MONITORINFO with cbSize set.
        assert!(unsafe { GetMonitorInfoW(primary, &mut info) }.as_bool());
        let work = info.rcWork;

        struct Case {
            name: &'static str,
            class: PCWSTR,
            title: PCWSTR,
            frame: RECT,
            content: RECT,
            content_title: PCWSTR,
            expect: bool,
        }

        let mut seed: u64 = 0x5eed_c1ea_4ca0;
        let mut next = |lo: i32, hi: i32| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            lo + ((seed >> 33) as i32).rem_euclid(hi - lo + 1)
        };

        let pid = std::process::id();
        let rounds = 30;
        let mut checked = 0;
        let mut failures = Vec::new();

        for round in 0..rounds {
            let mr = next(0, 40);
            let mb = next(0, 40);
            let card_h = next(178, 198);
            // Frame anchored at the bottom-right corner, `w` x `h`.
            let corner = |w: i32, h: i32| {
                rect(
                    work.right - mr - w,
                    work.bottom - mb - h,
                    work.right - mr,
                    work.bottom - mb,
                )
            };
            let full = |w: i32, h: i32| rect(0, 0, w, h);
            let center_x = (work.left + work.right) / 2;
            let center_y = (work.top + work.bottom) / 2;

            let cases = [
                Case {
                    name: "corner card EVA_Window",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: true,
                },
                Case {
                    name: "corner card EVA_Window_Dblclk",
                    class: w!("EVA_Window_Dblclk"),
                    title: w!(""),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: true,
                },
                Case {
                    name: "corner alert strip",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, 90),
                    content: full(300, 90),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "corner too wide (1.76)",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, 170),
                    content: full(300, 170),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "corner too tall (1.43)",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, 210),
                    content: full(300, 210),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "centered card",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: rect(center_x - 150, center_y - 95, center_x + 150, center_y + 94),
                    content: full(300, 189),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "bottom-left card",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: rect(
                        work.left + mr,
                        work.bottom - mb - card_h,
                        work.left + mr + 300,
                        work.bottom - mb,
                    ),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "card above corner",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: rect(
                        work.right - mr - 300,
                        work.bottom - 150 - card_h,
                        work.right - mr,
                        work.bottom - 150,
                    ),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "titled frame",
                    class: w!("EVA_Window"),
                    title: w!("Notice"),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "titled content",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!("NotificationView"),
                    expect: false,
                },
                Case {
                    name: "narrow content in wide frame",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(400, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "non-EVA class",
                    class: FAKE,
                    title: w!(""),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
            ];

            for case in cases {
                let f = case.frame;
                let c = case.content;
                // SAFETY: Classes are registered above; all strings are static.
                let frame = unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        case.class,
                        case.title,
                        WS_POPUP | WS_VISIBLE,
                        f.left,
                        f.top,
                        f.right - f.left,
                        f.bottom - f.top,
                        None,
                        None,
                        None,
                        None,
                    )
                }
                .expect("create frame");
                // SAFETY: `frame` is a live window owned by this thread.
                let _ = unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        w!("EVA_ChildWindow"),
                        case.content_title,
                        WS_CHILD | WS_VISIBLE,
                        c.left,
                        c.top,
                        c.right - c.left,
                        c.bottom - c.top,
                        Some(frame),
                        None,
                        None,
                        None,
                    )
                }
                .expect("create content");

                let detected = find_popup_ads(None, pid)
                    .iter()
                    .any(|ad| ad.hwnd() == frame);
                let mut ok = detected == case.expect;
                if detected {
                    let mut blocker = AdBlocker::new(Arc::new(RwLock::new(Config::default())));
                    blocker.remove_ad(&AdWindow::Popup { hwnd: frame }, pid);
                    ok &= !is_window_visible(frame);
                }
                if !ok {
                    failures.push(format!(
                        "round {round} '{}': expected {}, detected {detected}, frame={:?}",
                        case.name, case.expect, f
                    ));
                }
                checked += 1;
                // SAFETY: `frame` is owned by this thread; destroying it also
                // destroys its child.
                let _ = unsafe { DestroyWindow(frame) };
            }
        }

        println!(
            "work area {work:?}: {checked} cases, {} failures",
            failures.len()
        );
        for failure in &failures {
            println!("  {failure}");
        }
        assert!(failures.is_empty());
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Ignored by default; meaningful only when KakaoTalk is running on the
    /// host. Run with:
    ///     cargo test -- --ignored --nocapture adblocker_live
    #[test]
    #[ignore]
    fn adblocker_live() {
        let _ = env_logger::builder()
            .filter_module("cleankakao", log::LevelFilter::Debug)
            .is_test(true)
            .try_init();

        let cfg = Arc::new(RwLock::new(Config::default()));
        let mut blocker = AdBlocker::new(cfg);

        let hwnd = find_kakaotalk_window();
        println!("find_kakaotalk_window() = {hwnd:?}");
        let hwnd = hwnd.expect("KakaoTalk main window not found - is it running?");

        let pid = window_pid(hwnd);
        println!("main hwnd pid = {pid}");
        assert!(pid != 0);

        blocker.apply_all();
        println!("saved {} window states:", blocker.original.len());
        for (raw, state) in &blocker.original {
            let h = HWND(*raw as *mut c_void);
            println!(
                "  hwnd=0x{:X} class={} title={:?} rect={:?} visible_before={}",
                *raw,
                class_name(h),
                window_text(h),
                state.rect,
                state.visible
            );
        }

        blocker.restore_all();
        assert!(blocker.original.is_empty());
    }

    /// Diagnostic test that leaves the ad-blocked layout visible for a short
    /// window so it can be checked by eye.
    #[test]
    #[ignore]
    fn adblocker_live_hold() {
        let _ = env_logger::builder()
            .filter_module("cleankakao", log::LevelFilter::Debug)
            .is_test(true)
            .try_init();

        let cfg = Arc::new(RwLock::new(Config::default()));
        let mut blocker = AdBlocker::new(cfg);

        assert!(
            find_kakaotalk_window().is_some(),
            "KakaoTalk main window not found - is it running?"
        );

        blocker.apply_all();
        println!("saved {} window states:", blocker.original.len());
        for (raw, state) in &blocker.original {
            let h = HWND(*raw as *mut c_void);
            println!(
                "  before hwnd=0x{:X} class={} title={:?} rect={:?} visible={}",
                *raw,
                class_name(h),
                window_text(h),
                state.rect,
                state.visible
            );
            println!(
                "   after hwnd=0x{:X} rect={:?} visible={}",
                *raw,
                window_rect(h),
                is_window_visible(h)
            );
        }
        println!("ad-blocked layout is being held for 10 seconds");
        std::thread::sleep(std::time::Duration::from_secs(10));
        blocker.restore_all();
    }
}
