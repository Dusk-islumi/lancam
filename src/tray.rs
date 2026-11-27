//! Shared Win32 System Tray utilities:
//! - Programmatic crisp 32x32 ARGB camera icons (zero external .ico files!)
//! - Shell_NotifyIconW add/update/remove & balloon notifications
//! - Single-instance mutex guard
//! - Tiny zero-dependency INI settings helper

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, HICON, ICONINFO};

pub fn wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn copy_wide_fixed<const N: usize>(dst: &mut [u16; N], s: &str) {
    dst.fill(0);
    for (i, ch) in s.encode_utf16().take(N.saturating_sub(1)).enumerate() {
        dst[i] = ch;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    /// Streaming live (Green)
    Live,
    /// Waiting / Searching for peer (Amber)
    Waiting,
    /// Paused / Idle (Slate Gray)
    Paused,
}

/// Dynamically draw a crisp 32x32 rounded camera icon with a live status dot.
/// Zero external `.ico` assets needed!
pub fn create_camera_icon(status: TrayStatus) -> HICON {
    let (bg_r, bg_g, bg_b) = match status {
        TrayStatus::Live => (34u8, 197u8, 94u8),     // Emerald Green
        TrayStatus::Waiting => (245u8, 158u8, 11u8), // Warm Amber
        TrayStatus::Paused => (100u8, 116u8, 139u8), // Cool Slate
    };

    const S: i32 = 32;
    let mut pixels = vec![0u32; (S * S) as usize];

    for y in 0..S {
        for x in 0..S {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;

            // Outer rounded badge
            let dx = (fx - 16.0).abs();
            let dy = (fy - 16.0).abs();
            let inside_badge = if dx <= 10.0 && dy <= 14.0 {
                true
            } else if dy <= 10.0 && dx <= 14.0 {
                true
            } else {
                let cx = (dx - 10.0).max(0.0);
                let cy = (dy - 10.0).max(0.0);
                cx * cx + cy * cy <= 16.0
            };

            if !inside_badge {
                continue;
            }

            // Camera body (white) inside badge
            let in_body = (6.0..=26.0).contains(&fx) && (10.5..=23.5).contains(&fy);
            // Camera top bump
            let in_top = (11.5..=20.5).contains(&fx) && (7.5..=11.0).contains(&fy);
            // Center lens ring
            let ldx = fx - 16.0;
            let ldy = fy - 17.0;
            let ldist2 = ldx * ldx + ldy * ldy;
            let in_lens_outer = ldist2 <= 4.6 * 4.6;
            let in_lens_inner = ldist2 <= 2.3 * 2.3;

            let (r, g, b, a) = if in_lens_inner {
                (255, 255, 255, 255)
            } else if in_lens_outer {
                (24, 32, 46, 255)
            } else if in_body || in_top {
                (250, 252, 255, 255)
            } else {
                (bg_r, bg_g, bg_b, 255)
            };

            // 32-bit BGRA premultiplied
            let px = ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
            pixels[(y * S + x) as usize] = px;
        }
    }

    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: S,
                biHeight: -S, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP = match CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => return HICON::default(),
        };
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(
                pixels.as_ptr() as *const u8,
                bits as *mut u8,
                pixels.len() * 4,
            );
        }

        // Monochrome mask bitmap (all 0 = use alpha channel of 32-bit color bitmap)
        let mask_data = vec![0u8; ((S * S) / 8) as usize];
        let mask_bmp: HBITMAP = CreateBitmap(S, S, 1, 1, Some(mask_data.as_ptr() as *const _));

        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let hicon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        hicon
    }
}

pub struct TrayIcon {
    hwnd: HWND,
    uid: u32,
    callback_msg: u32,
    icon_live: HICON,
    icon_waiting: HICON,
    icon_paused: HICON,
    added: bool,
}

unsafe impl Send for TrayIcon {}

impl TrayIcon {
    pub fn add(hwnd: HWND, uid: u32, callback_msg: u32, status: TrayStatus, tip: &str) -> Self {
        let icon_live = create_camera_icon(TrayStatus::Live);
        let icon_waiting = create_camera_icon(TrayStatus::Waiting);
        let icon_paused = create_camera_icon(TrayStatus::Paused);

        let mut s = Self {
            hwnd,
            uid,
            callback_msg,
            icon_live,
            icon_waiting,
            icon_paused,
            added: false,
        };

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: uid,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: callback_msg,
            hIcon: s.icon_for(status),
            ..Default::default()
        };
        copy_wide_fixed(&mut nid.szTip, tip);
        unsafe {
            s.added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
        }
        s
    }

    fn icon_for(&self, status: TrayStatus) -> HICON {
        match status {
            TrayStatus::Live => self.icon_live,
            TrayStatus::Waiting => self.icon_waiting,
            TrayStatus::Paused => self.icon_paused,
        }
    }

    pub fn update(&self, status: TrayStatus, tip: &str) {
        if !self.added {
            return;
        }
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: self.uid,
            uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
            uCallbackMessage: self.callback_msg,
            hIcon: self.icon_for(status),
            ..Default::default()
        };
        copy_wide_fixed(&mut nid.szTip, tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn notify_balloon(&self, title: &str, body: &str) {
        if !self.added {
            return;
        }
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: self.uid,
            uFlags: NIF_INFO,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        copy_wide_fixed(&mut nid.szInfoTitle, title);
        copy_wide_fixed(&mut nid.szInfo, body);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            if self.added {
                let nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: self.hwnd,
                    uID: self.uid,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            if !self.icon_live.is_invalid() {
                let _ = DestroyIcon(self.icon_live);
            }
            if !self.icon_waiting.is_invalid() {
                let _ = DestroyIcon(self.icon_waiting);
            }
            if !self.icon_paused.is_invalid() {
                let _ = DestroyIcon(self.icon_paused);
            }
        }
    }
}

/// Single-instance named mutex guard. Returns `None` if another instance is already running.
pub struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    pub fn acquire(name: &str) -> Option<Self> {
        let w = wide_null(name);
        unsafe {
            let h = CreateMutexW(None, false, PCWSTR(w.as_ptr())).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(h);
                return None;
            }
            Some(Self(h))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Resolve path to a config file sitting right beside the executable (portable!).
pub fn portable_config_path(filename: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(filename)))
        .unwrap_or_else(|| PathBuf::from(filename))
}

pub fn load_ini(path: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(path) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }
    map
}

pub fn save_ini(path: &Path, map: &BTreeMap<String, String>) {
    let mut out = String::from("# LanCam portable settings (auto-saved)\n");
    for (k, v) in map {
        out.push_str(k);
        out.push('=');
        out.push_str(v);
        out.push('\n');
    }
    let _ = std::fs::write(path, out);
}
