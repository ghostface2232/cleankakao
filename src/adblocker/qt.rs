// Ad removal for the Qt-based client (KakaoTalkUI.exe).
//
// The main view is a single HWND, so no pane can be stretched over the ad. The
// ad slot below the content comes in two forms: painted by KakaoTalk into the
// main window itself, or covered by a separate WebView2 window owned by it.
// Clip the slot off the main window with a window region, which handles the
// first form, and hide the WebView2 window for the second. The main window is
// grown by the slot height first, so its visible size stays what the user chose
// and the content fills the former slot.
//
// Only the accessibility tree tells the content area and the slot apart.

mod frame;

use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use log::{debug, warn};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateRoundRectRgn, DeleteObject, GetWindowRgnBox, RGN_ERROR, SetWindowRgn,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, TreeScope_Children, TreeScope_Subtree,
    UIA_BoundingRectanglePropertyId, UIA_ClassNamePropertyId,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClientRect, GetWindowPlacement, IsZoomed, SW_HIDE, SW_MAXIMIZE, SW_RESTORE,
    SW_SHOWMINNOACTIVE, SW_SHOWNA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
    SWP_NOSENDCHANGING, SWP_NOZORDER, SetWindowLongW, SetWindowPlacement, SetWindowPos, ShowWindow,
    WINDOWPLACEMENT, WS_CAPTION, WS_POPUP, WS_THICKFRAME,
};

use super::{
    enum_related_process_windows, get_style, has_chrome_descendant, is_bottom_banner_rect,
    is_corner_anchored, is_iconic, is_kakaotalk_process, is_rich_pop_content_rect,
    monitor_work_area, parent_hwnd, window_pid, window_rect,
};
use crate::config::config_dir;
use crate::win32::{class_name, is_qt_window_class, is_window_visible};
use frame::FrameWindow;

const SLOT_HEIGHT: f32 = 100.0;
const SLOT_HEIGHT_TOLERANCE: f32 = 3.0;
// A hung KakaoTalk must not stall the worker threads for UIA's default 20 s.
const UIA_TIMEOUT_MS: u32 = 500;

/// Logical px. The reported 300 px card may have been captured at up to 150%
/// scaling. Context menus are narrower and can share its aspect ratio.
const RICH_POP_WIDTHS: RangeInclusive<i32> = 180..=400;

/// DWM draws a border and shadow around the unclipped window as long as it has
/// either style. `FrameWindow` replaces them at the visible size.
const FRAME_STYLE: u32 = WS_CAPTION.0 | WS_THICKFRAME.0;

/// The slot also goes missing while KakaoTalk switches views or re-lays out.
const SLOT_MISSING_GRACE: Duration = Duration::from_millis(700);
/// KakaoTalk occasionally drops the region for a moment while being resized, so
/// only a long run of failures means that it really rejects regions.
const MAX_REGION_FAILURES: u32 = 20;

/// The frame window resizes and clips the main window from its own thread.
/// Hold this from measuring the window until its region is set.
static REGION_LOCK: Mutex<()> = Mutex::new(());

pub(super) struct QtAds {
    main: HWND,
    pid: u32,
    /// The WebView2 banner window we hid, if any.
    banner: Option<HWND>,
    /// Height clipped off the main window, in physical px.
    clipped: Option<i32>,
    frame: Option<FrameWindow>,
    slot_missing_since: Option<Instant>,
    /// Consecutive failures; at the maximum we give up instead of retrying
    /// forever.
    region_failures: u32,
}

impl QtAds {
    pub(super) fn find(main: HWND, pid: u32) -> Option<Self> {
        if !is_qt_window_class(&class_name(main)) {
            return None;
        }
        // Chat windows can share the main window's title, so require an ad.
        let banner = find_banner(main, pid);
        if banner.is_none() && !matches!(find_slot(main), Ok(Some(_))) {
            return None;
        }
        debug!("Qt ads found: main={:?} banner={banner:?}", main.0);
        Some(Self {
            main,
            pid,
            banner: None,
            clipped: None,
            frame: None,
            slot_missing_since: None,
            region_failures: 0,
        })
    }

    pub(super) fn is_live(&self) -> bool {
        window_pid(self.main) == self.pid
    }

    pub(super) fn apply(&mut self) {
        if let Some(banner) = find_banner(self.main, self.pid) {
            self.banner = Some(banner);
            // SAFETY: `banner` belongs to the verified KakaoTalk PID.
            let _ = unsafe { ShowWindow(banner, SW_HIDE) };
        }

        match find_slot(self.main) {
            Ok(Some(slot)) => {
                self.slot_missing_since = None;
                self.clip(slot);
            }
            Ok(None) => {
                let since = *self.slot_missing_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= SLOT_MISSING_GRACE {
                    self.unclip();
                }
            }
            // Keep the current state rather than flicker on a transient failure.
            Err(e) => debug!("failed to query the Qt ad slot: {e}"),
        }
    }

    /// Returns whether nothing is left to restore. The window layout is always
    /// restored at once, since CleanKakao may be about to exit. The banner has
    /// to wait for a visible main window; it would float on the desktop.
    pub(super) fn restore(&mut self) -> bool {
        if !self.is_live() || !is_kakaotalk_process(self.pid) {
            return true;
        }
        self.unclip();
        if self.banner.is_some() && (is_iconic(self.main) || !is_window_visible(self.main)) {
            return false;
        }
        if let Some(banner) = self
            .banner
            .filter(|hwnd| window_pid(*hwnd) == self.pid && parent_hwnd(*hwnd) == Some(self.main))
        {
            // SAFETY: `banner` belongs to the verified KakaoTalk PID.
            let _ = unsafe { ShowWindow(banner, SW_SHOWNA) };
        }
        true
    }

    fn clip(&mut self, slot: i32) {
        if self.region_failures >= MAX_REGION_FAILURES {
            return;
        }
        // Window regions are in physical pixels.
        let _dpi = PhysicalPixels::enter();
        self.clipped = Some(slot);
        if get_style(self.main) as u32 & FRAME_STYLE != 0 {
            at_normal_size(self.main, || remove_frame(self.main, slot));
        }
        // KakaoTalk asks for round corners, which makes DWM draw a border and
        // shadow even without a frame. The value cannot be read back and
        // KakaoTalk may set it again, so override it every time.
        set_corners(self.main, DWMWCP_DONOTROUND);

        if is_zoomed(self.main) {
            // KakaoTalk pins its content to the work area while maximized, so
            // the slot cannot be pushed out of view.
            if region_box(self.main) != Region::None {
                set_region(self.main, None);
            }
            // Windows maximizes a frameless window over the taskbar.
            if let Some(work) = monitor_work_area(self.main)
                && window_rect(self.main) != Some(work)
            {
                set_style(self.main, get_style(self.main) as u32, work);
            }
            return;
        }
        let region_lock = REGION_LOCK.lock().unwrap();
        let Some(rect) = window_rect(self.main) else {
            return;
        };
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        if height <= slot {
            return;
        }
        save_grown_height(height);

        let clip = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height - slot,
        };
        if region_box(self.main) != Region::Box(clip) {
            let radius = frame::region_radius(window_dpi(self.main));
            set_region(self.main, Some((clip.right, clip.bottom, radius)));
        }
        let applied = region_box(self.main) != Region::None;
        drop(region_lock);

        if applied {
            self.region_failures = 0;
            if self.frame.is_none() {
                self.frame = FrameWindow::spawn(self.main);
            }
        } else {
            self.region_failures += 1;
            if self.region_failures == MAX_REGION_FAILURES {
                warn!("KakaoTalk main window rejects clipping; leaving the ad slot visible");
                self.unclip();
            }
        }
    }

    fn unclip(&mut self) {
        let Some(slot) = self.clipped.take() else {
            return;
        };
        self.frame = None;
        let _dpi = PhysicalPixels::enter();
        set_region(self.main, None);
        set_corners(self.main, DWMWCP_ROUND);
        let margins = frame::margins(window_dpi(self.main));
        let original = |mut client: RECT| {
            client.bottom -= slot;
            frame::expand(client, margins)
        };
        let style = get_style(self.main) as u32 | FRAME_STYLE;
        let hidden = !is_window_visible(self.main);
        if is_iconic(self.main) || (hidden && is_zoomed(self.main)) {
            // The current rect is not the one the window returns to.
            set_normal_rect(self.main, style, hidden, original);
        } else {
            at_normal_size(self.main, || {
                if let Some(client) = window_rect(self.main) {
                    set_style(self.main, style, original(client));
                }
            });
        }
        forget_grown_height();
    }
}

fn remove_frame(main: HWND, slot: i32) {
    let Some(mut client) = client_rect_on_screen(main) else {
        return;
    };
    // KakaoTalk restores its last size on launch, which is already grown if it
    // was closed while clipped.
    if grown_height().is_none_or(|h| (h - (client.bottom - client.top)).abs() > 2) {
        client.bottom += slot;
    }
    // Shrinking to the client area keeps the size KakaoTalk persists.
    set_style(main, get_style(main) as u32 & !FRAME_STYLE, client);
}

/// Runs `change` on the restored window so that it survives un-maximizing.
fn at_normal_size(main: HWND, change: impl FnOnce()) {
    let zoomed = is_zoomed(main);
    if zoomed {
        // SAFETY: `main` is the verified KakaoTalk main window.
        let _ = unsafe { ShowWindow(main, SW_RESTORE) };
    }
    change();
    if zoomed {
        // SAFETY: As above.
        let _ = unsafe { ShowWindow(main, SW_MAXIMIZE) };
    }
}

/// Changes the style and restored rect of a window without showing it.
fn set_normal_rect(hwnd: HWND, style: u32, hidden: bool, change: impl FnOnce(RECT) -> RECT) {
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `hwnd` is the verified KakaoTalk main window and `placement` is
    // live with its length set.
    unsafe {
        SetWindowLongW(hwnd, GWL_STYLE, style as i32);
        if GetWindowPlacement(hwnd, &mut placement).is_ok() {
            placement.rcNormalPosition = change(placement.rcNormalPosition);
            let show = if hidden { SW_HIDE } else { SW_SHOWMINNOACTIVE };
            placement.showCmd = show.0 as u32;
            let _ = SetWindowPlacement(hwnd, &placement);
        }
    }
}

fn grown_height_path() -> PathBuf {
    config_dir().join("kakaotalk_height")
}

fn grown_height() -> Option<i32> {
    std::fs::read_to_string(grown_height_path())
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn save_grown_height(height: i32) {
    if grown_height() != Some(height)
        && let Err(e) = std::fs::write(grown_height_path(), height.to_string())
    {
        warn!("failed to save the KakaoTalk window height: {e}");
    }
}

fn forget_grown_height() {
    let _ = std::fs::remove_file(grown_height_path());
}

fn is_zoomed(hwnd: HWND) -> bool {
    // SAFETY: IsZoomed accepts any HWND value.
    unsafe { IsZoomed(hwnd) }.as_bool()
}

fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: GetDpiForWindow accepts any HWND value.
    unsafe { GetDpiForWindow(hwnd) }
}

fn find_banner(main: HWND, pid: u32) -> Option<HWND> {
    let main_rect = window_rect(main)?;
    enum_related_process_windows(main, pid)
        .into_iter()
        .find(|hwnd| {
            is_window_visible(*hwnd)
                && (get_style(*hwnd) as u32) & WS_POPUP.0 != 0
                // GetParent returns the owner for popup windows.
                && parent_hwnd(*hwnd) == Some(main)
                && is_qt_window_class(&class_name(*hwnd))
                && window_rect(*hwnd).is_some_and(|rect| is_bottom_banner_rect(&main_rect, &rect))
                && has_chrome_descendant(*hwnd)
        })
}

/// The client ships a `richpop` ad module, but its window has not been observed
/// yet. Expect the card of the legacy client, or web content or an element named
/// after the module at any other size.
pub(super) fn is_popup_ad(hwnd: HWND, rect: &RECT) -> bool {
    if get_style(hwnd) as u32 & FRAME_STYLE != 0
        || !monitor_work_area(hwnd).is_some_and(|work| is_corner_anchored(&work, rect))
    {
        return false;
    }
    let is_ad = is_rich_pop_card(rect)
        || has_chrome_descendant(hwnd)
        || has_element_class(hwnd, "richpop").unwrap_or(false);
    debug!("Qt corner window {:?} {rect:?}: ad={is_ad}", hwnd.0);
    is_ad
}

fn is_rich_pop_card(rect: &RECT) -> bool {
    RICH_POP_WIDTHS.contains(&(rect.right - rect.left)) && is_rich_pop_content_rect(rect, rect)
}

/// Whether a UI Automation class name in the window contains `name`, which must
/// be lowercase.
fn has_element_class(hwnd: HWND, name: &str) -> windows::core::Result<bool> {
    // SAFETY: Plain COM calls on interfaces owned by this function. `hwnd` may
    // be any HWND value; a dead window yields an error.
    unsafe {
        let uia = ui_automation()?;
        let cache = uia.CreateCacheRequest()?;
        cache.AddProperty(UIA_ClassNamePropertyId)?;
        let elements = uia.ElementFromHandle(hwnd)?.FindAllBuildCache(
            TreeScope_Subtree,
            &uia.CreateTrueCondition()?,
            &cache,
        )?;
        for i in 0..elements.Length()? {
            let class = elements.GetElement(i)?.CachedClassName()?.to_string();
            if class.to_lowercase().contains(name) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn ui_automation() -> windows::core::Result<IUIAutomation2> {
    static MTA: OnceLock<bool> = OnceLock::new();
    // SAFETY: Keeps an MTA alive for the process so that worker threads can use
    // COM without initializing it themselves. The cookie is never released.
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.is_ok());

    // SAFETY: Plain COM calls on an interface owned by this function.
    unsafe {
        let uia: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        uia.SetConnectionTimeout(UIA_TIMEOUT_MS)?;
        uia.SetTransactionTimeout(UIA_TIMEOUT_MS)?;
        Ok(uia)
    }
}

/// Returns the height of the ad slot below the main window's content in physical
/// px, or `None` when there is no slot.
fn find_slot(main: HWND) -> windows::core::Result<Option<i32>> {
    let _dpi = PhysicalPixels::enter();
    // SAFETY: Plain COM calls on interfaces owned by this function. `main` may
    // be any HWND value; a dead window yields an error.
    let (window, content) = unsafe {
        let uia = ui_automation()?;
        let cache = uia.CreateCacheRequest()?;
        cache.AddProperty(UIA_ClassNamePropertyId)?;
        cache.AddProperty(UIA_BoundingRectanglePropertyId)?;

        let root = uia.ElementFromHandleBuildCache(main, &cache)?;
        let children =
            root.FindAllBuildCache(TreeScope_Children, &uia.CreateTrueCondition()?, &cache)?;
        let mut content = None;
        for i in 0..children.Length()? {
            let child = children.GetElement(i)?;
            // QML appends a build-specific suffix, e.g. `StackView_QMLTYPE_326`.
            if child
                .CachedClassName()?
                .to_string()
                .starts_with("StackView")
            {
                content = Some(child.CachedBoundingRectangle()?);
                break;
            }
        }
        (root.CachedBoundingRectangle()?, content)
    };

    // Both rects come from Qt; the real window size can be ahead of its layout.
    Ok(content
        .filter(|content| is_slot(&window, content, window_dpi(main)))
        .map(|content| window.bottom - content.bottom))
}

fn is_slot(window: &RECT, content: &RECT, dpi: u32) -> bool {
    let height = (window.bottom - content.bottom) as f32 * 96.0 / dpi.max(96) as f32;
    content.bottom > content.top && (height - SLOT_HEIGHT).abs() <= SLOT_HEIGHT_TOLERANCE
}

#[derive(Debug, PartialEq)]
enum Region {
    None,
    Box(RECT),
}

fn region_box(hwnd: HWND) -> Region {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live stack RECT; the call accepts any HWND value.
    match unsafe { GetWindowRgnBox(hwnd, &mut rect) } {
        RGN_ERROR => Region::None,
        _ => Region::Box(rect),
    }
}

/// Keeps the top-left `(width, height)` of the window with rounded corners.
/// `None` removes the region, making the whole window visible again.
fn set_region(hwnd: HWND, clip: Option<(i32, i32, i32)>) {
    // SAFETY: CreateRoundRectRgn takes plain coordinates and returns an owned region.
    // The rounded region excludes one more pixel at the far edges.
    let region = clip.map(|(width, height, radius)| unsafe {
        CreateRoundRectRgn(0, 0, width + 1, height + 1, 2 * radius, 2 * radius)
    });
    // SAFETY: `region` is a region we own or None. On success the system takes
    // ownership of it.
    if unsafe { SetWindowRgn(hwnd, region, true) } == 0
        && let Some(region) = region
    {
        // SAFETY: SetWindowRgn failed, so we still own `region`.
        let _ = unsafe { DeleteObject(region.into()) };
    }
}

fn client_rect_on_screen(hwnd: HWND) -> Option<RECT> {
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: Both out pointers are live stack values; an invalid HWND fails.
    unsafe {
        GetClientRect(hwnd, &mut client).ok()?;
        ClientToScreen(hwnd, &mut origin).ok().ok()?;
    }
    Some(RECT {
        left: origin.x,
        top: origin.y,
        right: origin.x + client.right,
        bottom: origin.y + client.bottom,
    })
}

fn set_corners(hwnd: HWND, preference: DWM_WINDOW_CORNER_PREFERENCE) {
    // SAFETY: `preference` is live and its size matches the attribute. Fails
    // harmlessly before Windows 11.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const preference).cast(),
            size_of_val(&preference) as u32,
        )
    };
}

fn set_style(hwnd: HWND, style: u32, rect: RECT) {
    // The grown window may be taller than the screen, which the default
    // WM_WINDOWPOSCHANGING handling would clamp; SWP_NOSENDCHANGING skips it.
    // SAFETY: `hwnd` is the verified KakaoTalk main window. SetWindowPos with
    // SWP_FRAMECHANGED is the documented way to commit a style change.
    unsafe {
        SetWindowLongW(hwnd, GWL_STYLE, style as i32);
        let _ = SetWindowPos(
            hwnd,
            None,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOZORDER
                | SWP_NOOWNERZORDER
                | SWP_NOACTIVATE
                | SWP_FRAMECHANGED
                | SWP_NOSENDCHANGING,
        );
    }
}

/// Runs the current thread in per-monitor DPI awareness until dropped. The
/// process itself is DPI-unaware and sees virtualized coordinates.
struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

impl PhysicalPixels {
    fn enter() -> Self {
        // SAFETY: The argument is a predefined awareness context.
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: Restores the context returned by the matching call in `enter`.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn slot_matches_observed_layout_only() {
        // Observed at 150% scaling.
        let window = rect(3153, 212, 3753, 1653);
        let content = rect(3153, 212, 3753, 1501);

        assert!(is_slot(&window, &content, 144));
        // Content filling the window leaves no slot.
        assert!(!is_slot(&window, &window, 144));
        // The same pixel gap is not the ad slot at another scale.
        assert!(!is_slot(&window, &content, 96));
        assert!(!is_slot(&window, &rect(3153, 1501, 3753, 1501), 144));
    }

    #[test]
    fn rich_pop_card_excludes_alerts_and_menus() {
        assert!(is_rich_pop_card(&rect(0, 0, 300, 189)));
        assert!(is_rich_pop_card(&rect(0, 0, 200, 126)));
        assert!(!is_rich_pop_card(&rect(0, 0, 300, 90)));
        assert!(!is_rich_pop_card(&rect(0, 0, 132, 82)));
        assert!(!is_rich_pop_card(&rect(0, 0, 800, 500)));
    }

    #[test]
    fn matches_only_versioned_qt_top_level_classes() {
        assert!(is_qt_window_class("Qt6103QWindowIcon"));
        assert!(is_qt_window_class("Qt6103QWindowToolTipSaveBits"));
        assert!(!is_qt_window_class("Qt6103TrayIconMessageWindowClass"));
        assert!(!is_qt_window_class("EVA_Window"));
    }

    /// Runs the popup detector against fake Qt windows of this process, which
    /// briefly appear on screen. Run with:
    ///     cargo test -- --ignored --nocapture qt_popup_fake_windows
    #[test]
    #[ignore]
    fn qt_popup_fake_windows() {
        use std::sync::mpsc;
        use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG,
            PostThreadMessageW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_QUIT, WNDCLASSW,
            WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_VISIBLE,
        };
        use windows::core::{PCWSTR, w};

        unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            // SAFETY: Forwards the unmodified message to the default handler.
            unsafe { DefWindowProcW(h, m, w, l) }
        }

        const QT: PCWSTR = w!("Qt6103QWindowToolSaveBits");
        const RICH_POP: PCWSTR = w!("RichPopView_QMLTYPE_1");
        const PLAIN: PCWSTR = w!("MessageAlert_QMLTYPE_1");
        const WEB: (PCWSTR, PCWSTR) = (PLAIN, w!("Chrome Legacy Window"));
        const NAMED: (PCWSTR, PCWSTR) = (RICH_POP, w!(""));
        const PLAIN_VIEW: (PCWSTR, PCWSTR) = (PLAIN, w!(""));
        for class in [QT, RICH_POP, PLAIN] {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                lpszClassName: class,
                ..Default::default()
            };
            // SAFETY: `wc` is fully initialized and `class` is a static literal.
            assert_ne!(unsafe { RegisterClassW(&wc) }, 0);
        }

        let work = monitor_work_area(HWND::default()).unwrap();
        let corner = |w, h| {
            let (right, bottom) = (work.right - 10, work.bottom - 10);
            rect(right - w, bottom - h, right, bottom)
        };
        let (card, square) = (corner(300, 189), corner(300, 300));
        let (alert, menu) = (corner(300, 90), corner(132, 82));
        let elsewhere = rect(200, 200, 500, 389);
        let framed = WINDOW_STYLE(FRAME_STYLE);
        let bare = WINDOW_STYLE(0);
        let cases = [
            ("card in the corner", PLAIN_VIEW, card, bare, true),
            ("web content in the corner", WEB, square, bare, true),
            ("rich pop element in the corner", NAMED, square, bare, true),
            (
                "message alert in the corner",
                PLAIN_VIEW,
                alert,
                bare,
                false,
            ),
            ("menu in the corner", PLAIN_VIEW, menu, bare, false),
            (
                "unknown window in the corner",
                PLAIN_VIEW,
                square,
                bare,
                false,
            ),
            ("framed window in the corner", WEB, card, framed, false),
            ("card elsewhere", PLAIN_VIEW, elsewhere, bare, false),
            ("web content elsewhere", WEB, elsewhere, bare, false),
        ];

        struct Content((PCWSTR, PCWSTR));
        // SAFETY: Only holds pointers to static strings.
        unsafe impl Send for Content {}

        for (name, content, frame, style, expected) in cases {
            let content = Content(content);
            let (send, receive) = mpsc::channel();
            // UI Automation needs the windows to belong to a pumping thread.
            let owner = std::thread::spawn(move || {
                let Content((class, title)) = { content };
                let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
                // SAFETY: Classes are registered above, strings are static, and
                // the windows die with this thread.
                unsafe {
                    let top = CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        QT,
                        w!("KakaoTalkUI"),
                        WS_POPUP | WS_VISIBLE | style,
                        frame.left,
                        frame.top,
                        width,
                        height,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                    CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        class,
                        title,
                        WS_CHILD | WS_VISIBLE,
                        0,
                        0,
                        width,
                        height,
                        Some(top),
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                    send.send((top.0 as isize, GetCurrentThreadId())).unwrap();
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
            });
            let (top, thread) = receive.recv().unwrap();
            let started = Instant::now();
            let found = super::super::find_popup_ads(None, std::process::id())
                .iter()
                .any(|ad| ad.hwnd().0 as isize == top);
            println!("{name}: ad={found} in {:?}", started.elapsed());
            // SAFETY: Posts to the live thread that owns the windows.
            unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) }.unwrap();
            owner.join().unwrap();
            assert_eq!(found, expected, "{name}");
        }
    }

    /// The class search must work on real Qt elements, not only on child HWNDs.
    /// Needs the main window. Run with:
    ///     cargo test -- --ignored --nocapture qt_element_class_live
    #[test]
    #[ignore]
    fn qt_element_class_live() {
        let main = super::super::find_kakaotalk_window().expect("KakaoTalk is not running");
        assert_eq!(has_element_class(main, "stackview"), Ok(true));
        assert_eq!(has_element_class(main, "richpop"), Ok(false));
    }

    /// Quitting while KakaoTalk is minimized or in the tray must not leave it
    /// clipped. Needs the main window and an ad visible. Run with:
    ///     cargo test -- --ignored --nocapture qt_restore_while_hidden_live
    #[test]
    #[ignore]
    fn qt_restore_while_hidden_live() {
        let pause = || std::thread::sleep(Duration::from_millis(800));
        let main = super::super::find_kakaotalk_window().expect("KakaoTalk is not running");
        let _dpi = PhysicalPixels::enter();
        let before = window_rect(main);

        for hide in [SW_SHOWMINNOACTIVE, SW_HIDE] {
            let mut ads = QtAds::find(main, window_pid(main)).expect("no Qt ad found");
            ads.apply();
            assert_ne!(region_box(main), Region::None);
            // SAFETY: `main` is the live KakaoTalk main window.
            let _ = unsafe { ShowWindow(main, hide) };
            pause();

            let finished = ads.restore();
            assert_eq!(finished, ads.banner.is_none());
            assert!(is_iconic(main) || !is_window_visible(main));
            assert!(ads.banner.is_none_or(|banner| !is_window_visible(banner)));
            assert_eq!(get_style(main) as u32 & FRAME_STYLE, FRAME_STYLE);
            assert_eq!(region_box(main), Region::None);

            let show = if hide == SW_HIDE {
                SW_SHOWNA
            } else {
                SW_RESTORE
            };
            // SAFETY: As above.
            let _ = unsafe { ShowWindow(main, show) };
            pause();
            println!("{hide:?}: {before:?} -> {:?}", window_rect(main));
            assert_eq!(window_rect(main), before);
            assert!(ads.restore());
            pause();
        }
    }

    /// Needs KakaoTalkUI.exe running with its main window and an ad visible.
    /// Holds the clipped layout for 8 seconds, or `CLEANKAKAO_HOLD_SECS`; the
    /// final size check assumes that the window is left alone. Run with:
    ///     cargo test -- --ignored --nocapture qt_ads_live
    #[test]
    #[ignore]
    fn qt_ads_live() {
        let main = super::super::find_kakaotalk_window().expect("KakaoTalk is not running");
        let physical = || {
            let _dpi = PhysicalPixels::enter();
            (window_rect(main), client_rect_on_screen(main))
        };
        let before = physical();
        let slot = find_slot(main).unwrap();
        let mut ads = QtAds::find(main, window_pid(main)).expect("no Qt ad found");

        ads.apply();
        let during = physical();
        println!(
            "before {before:?}\nduring {during:?}\nbanner {:?}",
            ads.banner
        );
        let clipped = ads.clipped.is_some() && ads.region_failures == 0;

        let started = Instant::now();
        let hold = std::env::var("CLEANKAKAO_HOLD_SECS")
            .ok()
            .and_then(|secs| secs.parse().ok())
            .unwrap_or(8);
        while started.elapsed() < Duration::from_secs(hold) {
            ads.apply();
            std::thread::sleep(Duration::from_millis(100));
        }
        ads.restore();
        assert!(clipped, "the clip region did not stick");
        let height = |r: Option<RECT>| r.map(|r| r.bottom - r.top);
        assert_eq!(
            height(during.1),
            height(before.1).zip(slot).map(|(h, s)| h + s)
        );
        assert_eq!(physical(), before);
        assert_eq!(region_box(main), Region::None);
    }
}
