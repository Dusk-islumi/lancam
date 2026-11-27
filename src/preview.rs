//! Ultra-lightweight Win32 GDI preview window for lancam-rx.
//! Runs on its own UI thread so virtual camera writes have ZERO blocking or added latency.
//! Closing the window only hides the preview (press `P` in console to reopen anytime).

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect,
    SetStretchBltMode, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, COLORONCOLOR,
    DIB_RGB_COLORS, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetWindowLongPtrW, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage,
    CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, IDC_ARROW, MSG, SW_HIDE, SW_SHOW,
    WM_APP, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_PAINT, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW,
};

use crate::colorspace::nv12_to_bgra;

const WM_APP_NEW_FRAME: u32 = WM_APP + 1;
const WM_APP_SET_VISIBLE: u32 = WM_APP + 2;
const WM_APP_SET_TITLE: u32 = WM_APP + 3;
const WM_APP_QUIT: u32 = WM_APP + 4;

fn wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

struct FrameSlot {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
    pending_title: Option<String>,
}

struct SharedPreview {
    visible: AtomicBool,
    hwnd: AtomicIsize,
    mirror_flag: Arc<AtomicBool>,
    frame: Mutex<FrameSlot>,
    scratch_bgra: Mutex<Vec<u8>>,
}

#[derive(Clone)]
pub struct PreviewHandle {
    shared: Arc<SharedPreview>,
}

impl PreviewHandle {
    /// Spawn the Win32 preview window on a background thread.
    /// `initial_visible`: whether the preview window starts shown (`true`) or hidden (`false`).
    pub fn spawn(initial_visible: bool, mirror_flag: Arc<AtomicBool>) -> Self {
        let shared = Arc::new(SharedPreview {
            visible: AtomicBool::new(initial_visible),
            hwnd: AtomicIsize::new(0),
            mirror_flag,
            frame: Mutex::new(FrameSlot {
                width: 0,
                height: 0,
                bgra: Vec::new(),
                pending_title: None,
            }),
            scratch_bgra: Mutex::new(Vec::new()),
        });

        let thread_shared = shared.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();

        let _ = std::thread::Builder::new()
            .name("lancam-preview-ui".into())
            .spawn(move || {
                run_ui_loop(thread_shared, initial_visible, ready_tx);
            });

        // Wait briefly for HWND creation
        let _ = ready_rx.recv_timeout(std::time::Duration::from_secs(2));
        Self { shared }
    }

    #[inline]
    pub fn is_visible(&self) -> bool {
        self.shared.visible.load(Ordering::Relaxed)
    }

    /// Toggle preview visibility at runtime. Returns the new visibility state.
    pub fn toggle(&self) -> bool {
        let prev = self.shared.visible.fetch_xor(true, Ordering::SeqCst);
        let now_visible = !prev;
        let raw_hwnd = self.shared.hwnd.load(Ordering::Acquire);
        if raw_hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(raw_hwnd as *mut _),
                    WM_APP_SET_VISIBLE,
                    WPARAM(usize::from(now_visible)),
                    LPARAM(0),
                );
            }
        }
        now_visible
    }

    /// Update the preview window with a fresh NV12 frame.
    /// Does NOTHING (1 atomic load) when preview is hidden!
    #[inline]
    pub fn push_nv12(&self, nv12: &[u8], width: u32, height: u32) {
        if !self.is_visible() {
            return;
        }
        let raw_hwnd = self.shared.hwnd.load(Ordering::Acquire);
        if raw_hwnd == 0 {
            return;
        }

        let mut scratch = self.shared.scratch_bgra.lock().unwrap();
        nv12_to_bgra(nv12, width as usize, height as usize, &mut scratch);

        {
            let mut slot = self.shared.frame.lock().unwrap();
            slot.width = width;
            slot.height = height;
            std::mem::swap(&mut slot.bgra, &mut *scratch);
        }

        unsafe {
            let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_APP_NEW_FRAME, WPARAM(0), LPARAM(0));
        }
    }

    /// Update the preview window title bar (only when visible).
    pub fn set_title(&self, title: String) {
        if !self.is_visible() {
            return;
        }
        let raw_hwnd = self.shared.hwnd.load(Ordering::Acquire);
        if raw_hwnd == 0 {
            return;
        }
        {
            let mut slot = self.shared.frame.lock().unwrap();
            slot.pending_title = Some(title);
        }
        unsafe {
            let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_APP_SET_TITLE, WPARAM(0), LPARAM(0));
        }
    }

    pub fn shutdown(&self) {
        let raw_hwnd = self.shared.hwnd.load(Ordering::Acquire);
        if raw_hwnd != 0 {
            unsafe {
                let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn run_ui_loop(
    shared: Arc<SharedPreview>,
    initial_visible: bool,
    ready_tx: std::sync::mpsc::Sender<()>,
) {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = wide_null("LanCamPreviewWindowClass");
        let title = wide_null("LanCam 预览 | 等待平板连接... (关闭窗口仅隐藏到托盘)");

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = match CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            880,
            520,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                let _ = ready_tx.send(());
                return;
            }
        };

        // Leak one Arc reference for GWLP_USERDATA, reclaimed on WM_DESTROY
        let state_ptr = Arc::into_raw(shared.clone());
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        shared.hwnd.store(hwnd.0 as isize, Ordering::Release);

        if initial_visible {
            let _ = ShowWindow(hwnd, SW_SHOW);
        } else {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }

        let _ = ready_tx.send(());

        let mut msg = MSG::default();
        while windows::Win32::UI::WindowsAndMessaging::GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        shared.hwnd.store(0, Ordering::Release);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SharedPreview;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_APP_NEW_FRAME => {
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_APP_SET_VISIBLE => {
            let show = wparam.0 != 0;
            if show {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
            } else {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_APP_SET_TITLE => {
            if !ptr.is_null() {
                let shared = &*ptr;
                let maybe_title = shared.frame.lock().unwrap().pending_title.take();
                if let Some(t) = maybe_title {
                    let wt = wide_null(&t);
                    let _ = SetWindowTextW(hwnd, PCWSTR(wt.as_ptr()));
                }
            }
            LRESULT(0)
        }
        WM_APP_QUIT => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            // Closing the preview window only hides it; virtual camera keeps running!
            if !ptr.is_null() {
                let shared = &*ptr;
                shared.visible.store(false, Ordering::SeqCst);
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
            println!("\n[PREVIEW] 预览窗口已隐藏（虚拟摄像头仍在后台运行，控制台按 P 键可重新打开）");
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u32;
            // 'P' (0x50) or ESC (0x1B) hides preview
            if vk == 0x50 || vk == 0x1B {
                if !ptr.is_null() {
                    let shared = &*ptr;
                    shared.visible.store(false, Ordering::SeqCst);
                }
                let _ = ShowWindow(hwnd, SW_HIDE);
                println!("\n[PREVIEW] 预览窗口已隐藏（虚拟摄像头仍在后台运行，控制台按 P 键可重新打开）");
                return LRESULT(0);
            }
            // 'M' (0x4D) toggles mirror live
            if vk == 0x4D && !ptr.is_null() {
                let shared = &*ptr;
                let prev = shared.mirror_flag.fetch_xor(true, Ordering::SeqCst);
                println!("\n[INFO] 台式机画面镜像: {}", if !prev { "开启" } else { "关闭" });
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);

            let mut client = RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            let cw = (client.right - client.left).max(1);
            let ch = (client.bottom - client.top).max(1);

            let mut painted = false;
            if !ptr.is_null() {
                let shared = &*ptr;
                let slot = shared.frame.lock().unwrap();
                if slot.width > 0 && slot.height > 0 && slot.bgra.len() >= (slot.width * slot.height * 4) as usize {
                    let fw = slot.width as i32;
                    let fh = slot.height as i32;

                    // Compute aspect-ratio-preserving target rect
                    let (dst_x, dst_y, dst_w, dst_h) = if cw as i64 * fh as i64 > ch as i64 * fw as i64 {
                        let dh = ch;
                        let dw = ((ch as i64 * fw as i64) / fh as i64) as i32;
                        ((cw - dw) / 2, 0, dw, dh)
                    } else {
                        let dw = cw;
                        let dh = ((cw as i64 * fh as i64) / fw as i64) as i32;
                        (0, (ch - dh) / 2, dw, dh)
                    };

                    // Fill letterbox margins if needed
                    if dst_x > 0 || dst_y > 0 {
                        let black = CreateSolidBrush(COLORREF(0));
                        if dst_x > 0 {
                            let left = RECT { left: 0, top: 0, right: dst_x, bottom: ch };
                            let right = RECT { left: dst_x + dst_w, top: 0, right: cw, bottom: ch };
                            FillRect(hdc, &left, black);
                            FillRect(hdc, &right, black);
                        }
                        if dst_y > 0 {
                            let top = RECT { left: 0, top: 0, right: cw, bottom: dst_y };
                            let bot = RECT { left: 0, top: dst_y + dst_h, right: cw, bottom: ch };
                            FillRect(hdc, &top, black);
                            FillRect(hdc, &bot, black);
                        }
                        let _ = DeleteObject(black);
                    }

                    let bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: fw,
                            biHeight: -fh, // negative height = top-down DIB
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };

                    SetStretchBltMode(hdc, COLORONCOLOR);
                    StretchDIBits(
                        hdc,
                        dst_x,
                        dst_y,
                        dst_w,
                        dst_h,
                        0,
                        0,
                        fw,
                        fh,
                        Some(slot.bgra.as_ptr() as *const _),
                        &bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                    painted = true;
                }
            }

            if !painted {
                let dark = CreateSolidBrush(COLORREF(0x001E1E1E));
                FillRect(hdc, &client, dark);
                let _ = DeleteObject(dark);
            }

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = Arc::from_raw(ptr);
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
