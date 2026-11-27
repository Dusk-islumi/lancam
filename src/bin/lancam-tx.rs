//! lancam-tx: Ultra-lightweight native Windows (ARM64 & x64) LAN camera sender (System Tray App).
//! - Runs silently in the Windows System Tray (zero console window).
//! - Video-only (zero audio), native Windows Media Foundation capture (`MF_LOW_LATENCY=1`).
//! - Multi-interface LAN auto-discovery: automatically finds the desktop host (`lancam-rx`) with zero IP config!
//! - Touch-friendly tray menu: both left-click and right-click open the menu to pause/resume,
//!   switch front/back camera, change resolution/quality, toggle mirror, or prevent tablet sleep.
//! - Auto-saves preferences to `lancam-tx.ini` beside the executable.

#![windows_subsystem = "windows"]

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lancam::colorspace::{
    encode_ycbcr_to_jpeg, nv12_to_ycbcr_interleaved, yuy2_to_ycbcr_interleaved,
};
use lancam::discovery::{discover_host_multi_iface, DiscoveredHost};
use lancam::protocol::{
    read_ack, tune_tcp_low_latency, FrameHeader, PixelFormat, DEFAULT_PORT,
};
use lancam::tray::{
    load_ini, portable_config_path, save_ini, wide_null, SingleInstanceGuard, TrayIcon, TrayStatus,
};

use windows::core::{Interface, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSourceReader,
    MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources,
    MFMediaType_Video, MFShutdown, MFStartup, MFVideoFormat_MJPG, MFVideoFormat_NV12,
    MFVideoFormat_YUY2, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_LOW_LATENCY, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_READWRITE_DISABLE_CONVERTERS,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION, MFSTARTUP_NOSOCKET,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::System::Console::{
    AttachConsole, SetConsoleOutputCP, ATTACH_PARENT_PROCESS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu,
    TranslateMessage, GWLP_USERDATA, MB_ICONINFORMATION, MB_OK, MF_CHECKED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON,
    WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
    WNDCLASSEXW,
};

const WM_TRAY_CALLBACK: u32 = WM_APP + 20;
const WM_APP_UPDATE_TRAY: u32 = WM_APP + 21;

const CMD_TOGGLE_STREAMING: usize = 2001;
const CMD_RESCAN_HOST: usize = 2002;
const CMD_TOGGLE_MIRROR: usize = 2003;
const CMD_TOGGLE_KEEP_AWAKE: usize = 2004;
const CMD_EXIT: usize = 2099;

const CMD_CAM_BASE: usize = 2100; // up to 16 cameras (2100..2115)
const CMD_RES_1080P: usize = 2201;
const CMD_RES_720P: usize = 2202;
const CMD_RES_600P: usize = 2203;
const CMD_RES_480P: usize = 2204;

const CMD_MODE_Q60: usize = 2301;
const CMD_MODE_Q75: usize = 2302;
const CMD_MODE_Q88: usize = 2303;
const CMD_MODE_RAW: usize = 2304;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendMode {
    Auto,
    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeFmt {
    Mjpg,
    Nv12,
    Yuy2,
}

impl NativeFmt {
    fn name(self) -> &'static str {
        match self {
            Self::Mjpg => "MJPG",
            Self::Nv12 => "NV12",
            Self::Yuy2 => "YUY2",
        }
    }
}

#[derive(Debug, Clone)]
struct TxSettings {
    manual_host: Option<String>,
    port: u16,
    camera_index: usize,
    width: u32,
    height: u32,
    fps: u32,
    mode: SendMode,
    quality: u8,
    mirror: bool,
    keep_awake: bool,
    streaming_enabled: bool,
}

struct LatestFrameSlot {
    inner: Mutex<SlotState>,
    cv: Condvar,
}

struct SlotState {
    ready: bool,
    buf: Vec<u8>,
    format: PixelFormat,
    width: u32,
    height: u32,
    fps_hint: u16,
    seq: u32,
    capture_us: u64,
    dropped: u64,
}

impl LatestFrameSlot {
    fn new() -> Self {
        Self {
            inner: Mutex::new(SlotState {
                ready: false,
                buf: Vec::new(),
                format: PixelFormat::Nv12,
                width: 0,
                height: 0,
                fps_hint: 30,
                seq: 0,
                capture_us: 0,
                dropped: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn push(
        &self,
        src_buf: &mut Vec<u8>,
        format: PixelFormat,
        width: u32,
        height: u32,
        fps_hint: u16,
        seq: u32,
        capture_us: u64,
    ) {
        let mut guard = self.inner.lock().unwrap();
        if guard.ready {
            guard.dropped += 1;
        }
        std::mem::swap(&mut guard.buf, src_buf);
        guard.format = format;
        guard.width = width;
        guard.height = height;
        guard.fps_hint = fps_hint;
        guard.seq = seq;
        guard.capture_us = capture_us;
        guard.ready = true;
        self.cv.notify_one();
    }

    fn take(
        &self,
        dst_buf: &mut Vec<u8>,
        timeout: Duration,
        stop_flag: &AtomicBool,
    ) -> Option<(PixelFormat, u32, u32, u16, u32, u64, u64)> {
        let mut guard = self.inner.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while !guard.ready && !stop_flag.load(Ordering::Relaxed) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let (g, _) = self.cv.wait_timeout(guard, rem).unwrap();
            guard = g;
        }
        if !guard.ready {
            return None;
        }
        std::mem::swap(&mut guard.buf, dst_buf);
        guard.ready = false;
        let dropped = guard.dropped;
        guard.dropped = 0;
        Some((
            guard.format,
            guard.width,
            guard.height,
            guard.fps_hint,
            guard.seq,
            guard.capture_us,
            dropped,
        ))
    }

    fn clear(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.ready = false;
    }
}

struct SharedTxStatus {
    tray_status: TrayStatus,
    status_line: String,
    host_line: String,
    tooltip: String,
}

struct TxAppState {
    stop_flag: AtomicBool,
    cam_config_gen: AtomicU64,
    net_rescan_gen: AtomicU64,
    tray_hwnd: AtomicIsize,
    cameras: Mutex<Vec<String>>,
    settings: Mutex<TxSettings>,
    status: Mutex<SharedTxStatus>,
    tray_icon: Mutex<Option<TrayIcon>>,
    slot: Arc<LatestFrameSlot>,
    start: Instant,
}

impl TxAppState {
    fn set_status(&self, st: TrayStatus, status_line: String, host_line: String, tooltip: String) {
        {
            let mut g = self.status.lock().unwrap();
            g.tray_status = st;
            g.status_line = status_line;
            g.host_line = host_line;
            g.tooltip = tooltip;
        }
        let raw = self.tray_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut _), WM_APP_UPDATE_TRAY, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn save_current_settings(&self) {
        let s = self.settings.lock().unwrap().clone();
        let mut map = BTreeMap::new();
        if let Some(ref h) = s.manual_host {
            map.insert("host".into(), h.clone());
        }
        map.insert("port".into(), s.port.to_string());
        map.insert("camera".into(), s.camera_index.to_string());
        map.insert("width".into(), s.width.to_string());
        map.insert("height".into(), s.height.to_string());
        map.insert("fps".into(), s.fps.to_string());
        map.insert(
            "mode".into(),
            match s.mode {
                SendMode::Auto => "auto",
                SendMode::Raw => "raw",
            }
            .into(),
        );
        map.insert("quality".into(), s.quality.to_string());
        map.insert("mirror".into(), if s.mirror { "1" } else { "0" }.into());
        map.insert("keep_awake".into(), if s.keep_awake { "1" } else { "0" }.into());
        save_ini(&portable_config_path("lancam-tx.ini"), &map);
    }
}

#[derive(Debug, Clone)]
struct CameraModeInfo {
    fmt: NativeFmt,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
}

impl CameraModeInfo {
    fn fps(&self) -> f64 {
        if self.fps_den == 0 {
            0.0
        } else {
            self.fps_num as f64 / self.fps_den as f64
        }
    }
}

unsafe fn get_friendly_name(activate: &IMFActivate) -> String {
    let mut name_ptr = PWSTR::null();
    let mut len = 0u32;
    if activate
        .GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut name_ptr, &mut len)
        .is_ok()
        && !name_ptr.is_null()
    {
        let slice = std::slice::from_raw_parts(name_ptr.0, len as usize);
        let s = String::from_utf16_lossy(slice);
        CoTaskMemFree(Some(name_ptr.0 as *const _));
        return s;
    }
    "<未知摄像头>".to_string()
}

unsafe fn enum_video_devices() -> windows::core::Result<Vec<(String, IMFActivate)>> {
    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 1)?;
    let attrs = attrs.unwrap();
    attrs.SetGUID(
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    )?;

    let mut pp_devices: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    MFEnumDeviceSources(&attrs, &mut pp_devices, &mut count)?;

    let mut out = Vec::with_capacity(count as usize);
    if !pp_devices.is_null() && count > 0 {
        let slice = std::slice::from_raw_parts_mut(pp_devices, count as usize);
        for slot in slice.iter_mut() {
            if let Some(act) = slot.take() {
                let name = get_friendly_name(&act);
                out.push((name, act));
            }
        }
        CoTaskMemFree(Some(pp_devices as *const _));
    }
    Ok(out)
}

unsafe fn create_low_latency_reader(
    activate: &IMFActivate,
    disable_converters: bool,
) -> windows::core::Result<IMFSourceReader> {
    let source: IMFMediaSource = activate.ActivateObject()?;
    let mut reader_attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut reader_attrs, 2)?;
    let reader_attrs = reader_attrs.unwrap();
    let _ = reader_attrs.SetUINT32(&MF_LOW_LATENCY, 1);
    if disable_converters {
        let _ = reader_attrs.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1);
    }
    MFCreateSourceReaderFromMediaSource(&source, &reader_attrs)
}

fn subtype_to_fmt(g: GUID) -> Option<NativeFmt> {
    if g == MFVideoFormat_MJPG {
        Some(NativeFmt::Mjpg)
    } else if g == MFVideoFormat_NV12 {
        Some(NativeFmt::Nv12)
    } else if g == MFVideoFormat_YUY2 {
        Some(NativeFmt::Yuy2)
    } else {
        None
    }
}

unsafe fn list_native_modes(reader: &IMFSourceReader) -> Vec<(CameraModeInfo, IMFMediaType)> {
    let mut modes = Vec::new();
    let mut idx = 0u32;
    loop {
        match reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, idx) {
            Ok(mt) => {
                if let (Ok(subtype), Ok(size_packed), Ok(fps_packed)) = (
                    mt.GetGUID(&MF_MT_SUBTYPE),
                    mt.GetUINT64(&MF_MT_FRAME_SIZE),
                    mt.GetUINT64(&MF_MT_FRAME_RATE),
                ) {
                    if let Some(fmt) = subtype_to_fmt(subtype) {
                        let width = (size_packed >> 32) as u32;
                        let height = (size_packed & 0xFFFF_FFFF) as u32;
                        let fps_num = (fps_packed >> 32) as u32;
                        let fps_den = (fps_packed & 0xFFFF_FFFF) as u32;
                        if width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0 {
                            modes.push((
                                CameraModeInfo {
                                    fmt,
                                    width,
                                    height,
                                    fps_num,
                                    fps_den,
                                },
                                mt,
                            ));
                        }
                    }
                }
                idx += 1;
            }
            Err(_) => break,
        }
    }
    modes
}

fn pick_best_mode(
    modes: &[(CameraModeInfo, IMFMediaType)],
    settings: &TxSettings,
) -> Option<(usize, bool)> {
    if modes.is_empty() {
        return None;
    }

    let score = |m: &CameraModeInfo| -> i64 {
        let mut s: i64 = 0;
        let fmt_bonus = match settings.mode {
            SendMode::Auto => match m.fmt {
                NativeFmt::Mjpg => 10_000,
                NativeFmt::Nv12 => 5_000,
                NativeFmt::Yuy2 => 4_000,
            },
            SendMode::Raw => match m.fmt {
                NativeFmt::Nv12 => 10_000,
                NativeFmt::Yuy2 => 8_000,
                NativeFmt::Mjpg => 2_000,
            },
        };
        s += fmt_bonus;

        let dw = (m.width as i64 - settings.width as i64).abs();
        let dh = (m.height as i64 - settings.height as i64).abs();
        if dw == 0 && dh == 0 {
            s += 5_000;
        } else {
            s -= (dw + dh) * 2;
        }

        let fps = m.fps();
        if fps >= 15.0 {
            let capped = fps.min(settings.fps as f64);
            s += (capped * 40.0) as i64;
        } else {
            s -= 3_000;
        }
        s
    };

    let best_idx = modes
        .iter()
        .enumerate()
        .max_by_key(|(_, (m, _))| score(m))
        .map(|(i, _)| i)?;

    let chosen = &modes[best_idx].0;
    let use_fastjpeg = match settings.mode {
        SendMode::Raw => false,
        SendMode::Auto => {
            if chosen.fmt == NativeFmt::Mjpg {
                false
            } else {
                // Compress NV12/YUY2 to lightweight JPEG for low Wi-Fi bandwidth (~12 Mbps at 720p Q60)
                (chosen.width * chosen.height) >= (640 * 480)
            }
        }
    };

    Some((best_idx, use_fastjpeg))
}

unsafe fn extract_sample_bytes(
    buf: &windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    fmt: NativeFmt,
    width: u32,
    height: u32,
    out: &mut Vec<u8>,
) -> windows::core::Result<bool> {
    if fmt == NativeFmt::Mjpg {
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut cur_len))?;
        let ok = !ptr.is_null() && cur_len > 2;
        if ok {
            out.clear();
            out.extend_from_slice(std::slice::from_raw_parts(ptr, cur_len as usize));
        }
        let _ = buf.Unlock();
        return Ok(ok);
    }

    let expected = match fmt {
        NativeFmt::Nv12 => (width as usize) * (height as usize) * 3 / 2,
        NativeFmt::Yuy2 => (width as usize) * (height as usize) * 2,
        NativeFmt::Mjpg => unreachable!(),
    };

    if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
        if out.len() != expected {
            out.resize(expected, 0);
        }
        if buf2d.ContiguousCopyTo(&mut out[..expected]).is_ok() {
            return Ok(true);
        }
    }

    let mut ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    buf.Lock(&mut ptr, None, Some(&mut cur_len))?;
    let ok = !ptr.is_null() && (cur_len as usize) >= expected;
    if ok {
        out.clear();
        out.extend_from_slice(std::slice::from_raw_parts(ptr, expected));
    }
    let _ = buf.Unlock();
    Ok(ok)
}

fn quick_probe_camera_names() -> Vec<String> {
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return Vec::new();
        }
        if MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
            CoUninitialize();
            return Vec::new();
        }
        let names = enum_video_devices()
            .unwrap_or_default()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let _ = MFShutdown();
        CoUninitialize();
        names
    }
}

fn pick_default_camera_index(names: &[String]) -> usize {
    // Prefer Front camera by default on Windows tablets (skipping IR cameras)
    for (i, n) in names.iter().enumerate() {
        let lower = n.to_ascii_lowercase();
        if (lower.contains("front") || n.contains("前置")) && !lower.contains("ir") {
            return i;
        }
    }
    0
}

fn run_cli_list_and_exit() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        let _ = SetConsoleOutputCP(65001);
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok() {
            if let Ok(devices) = enum_video_devices() {
                for (cam_idx, (name, act)) in devices.iter().enumerate() {
                    println!("\n=== 摄像头 #{cam_idx}: {name} ===");
                    if let Ok(reader) = create_low_latency_reader(act, true) {
                        let modes = list_native_modes(&reader);
                        let mut seen = std::collections::BTreeSet::new();
                        for (m, _) in &modes {
                            let key = (m.fmt.name(), m.width, m.height, (m.fps() * 10.0) as u32);
                            if seen.insert(key) {
                                println!(
                                    "  [{:<4}] {:4}x{:<4} @ {:5.1} fps",
                                    m.fmt.name(),
                                    m.width,
                                    m.height,
                                    m.fps()
                                );
                            }
                        }
                    }
                }
            }
            let _ = MFShutdown();
        }
        CoUninitialize();
    }
}

fn load_settings(cam_names: &[String]) -> TxSettings {
    let ini = load_ini(&portable_config_path("lancam-tx.ini"));
    let default_cam = pick_default_camera_index(cam_names);
    let default_mirror = cam_names
        .get(default_cam)
        .map(|n| {
            let l = n.to_ascii_lowercase();
            l.contains("front") || n.contains("前置")
        })
        .unwrap_or(true);

    let mut s = TxSettings {
        manual_host: ini.get("host").filter(|v| !v.is_empty()).cloned(),
        port: ini
            .get("port")
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_PORT),
        camera_index: ini
            .get("camera")
            .and_then(|v| v.parse().ok())
            .unwrap_or(default_cam),
        width: ini
            .get("width")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1280),
        height: ini
            .get("height")
            .and_then(|v| v.parse().ok())
            .unwrap_or(720),
        fps: ini.get("fps").and_then(|v| v.parse().ok()).unwrap_or(30),
        mode: match ini.get("mode").map(|v| v.as_str()) {
            Some("raw") => SendMode::Raw,
            _ => SendMode::Auto,
        },
        quality: ini
            .get("quality")
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(60)
            .clamp(30, 95),
        mirror: ini
            .get("mirror")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(default_mirror),
        keep_awake: ini
            .get("keep_awake")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(true),
        streaming_enabled: true,
    };

    // Allow optional CLI overrides
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => {
                s.manual_host = Some(args[i + 1].clone());
                i += 2;
            }
            "--port" if i + 1 < args.len() => {
                s.port = args[i + 1].parse().unwrap_or(s.port);
                i += 2;
            }
            "--camera" if i + 1 < args.len() => {
                s.camera_index = args[i + 1].parse().unwrap_or(s.camera_index);
                i += 2;
            }
            "--width" if i + 1 < args.len() => {
                s.width = args[i + 1].parse().unwrap_or(s.width);
                i += 2;
            }
            "--height" if i + 1 < args.len() => {
                s.height = args[i + 1].parse().unwrap_or(s.height);
                i += 2;
            }
            "--fps" if i + 1 < args.len() => {
                s.fps = args[i + 1].parse().unwrap_or(s.fps);
                i += 2;
            }
            "--quality" if i + 1 < args.len() => {
                s.quality = args[i + 1].parse::<u8>().unwrap_or(s.quality).clamp(30, 95);
                i += 2;
            }
            "--mode" if i + 1 < args.len() => {
                s.mode = if args[i + 1].eq_ignore_ascii_case("raw") {
                    SendMode::Raw
                } else {
                    SendMode::Auto
                };
                i += 2;
            }
            "--mirror" => {
                s.mirror = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    if !cam_names.is_empty() && s.camera_index >= cam_names.len() {
        s.camera_index = 0;
    }
    s
}

/// Camera capture worker: automatically opens/reopens camera on config change,
/// and releases hardware cleanly when paused!
fn run_capture_worker(app: Arc<TxAppState>) {
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return;
        }
        if MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
            CoUninitialize();
            return;
        }

        let mut raw_buf = Vec::with_capacity(1920 * 1080 * 2);
        let mut ycbcr_buf = Vec::new();
        let mut jpeg_buf = Vec::with_capacity(256 * 1024);
        let mut seq = 0u32;

        while !app.stop_flag.load(Ordering::Relaxed) {
            let gen_start = app.cam_config_gen.load(Ordering::Acquire);
            let cfg = app.settings.lock().unwrap().clone();

            if !cfg.streaming_enabled {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
                app.slot.clear();
                std::thread::sleep(Duration::from_millis(80));
                continue;
            }

            if cfg.keep_awake {
                let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
            } else {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }

            let devices = match enum_video_devices() {
                Ok(d) if !d.is_empty() => d,
                _ => {
                    app.set_status(
                        TrayStatus::Paused,
                        "未检测到可用摄像头".into(),
                        "请检查摄像头权限或硬件连接".into(),
                        "LanCam-TX | 未检测到摄像头".into(),
                    );
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
            };

            // Refresh detected camera names list for tray menu
            {
                let names: Vec<String> = devices.iter().map(|(n, _)| n.clone()).collect();
                *app.cameras.lock().unwrap() = names;
            }

            let cam_idx = cfg.camera_index.min(devices.len() - 1);
            let (_cam_name, activate) = &devices[cam_idx];

            let mut reader = match create_low_latency_reader(activate, true) {
                Ok(r) => r,
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };

            let modes = list_native_modes(&reader);
            let (chosen_info, use_fastjpeg) = if let Some((best_idx, fastjpeg)) =
                pick_best_mode(&modes, &cfg)
            {
                let (info, mt) = &modes[best_idx];
                if reader
                    .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, mt)
                    .is_err()
                {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
                (info.clone(), fastjpeg)
            } else {
                drop(reader);
                reader = match create_low_latency_reader(activate, false) {
                    Ok(r) => r,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                };
                let Ok(nv12_mt) = MFCreateMediaType() else {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                };
                let _ = nv12_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                let _ = nv12_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
                if reader
                    .SetCurrentMediaType(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        None,
                        &nv12_mt,
                    )
                    .is_err()
                {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
                let Ok(cur) = reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32) else {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                };
                let size_packed = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or((1280u64 << 32) | 720);
                let fps_packed = cur.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or((30u64 << 32) | 1);
                let info = CameraModeInfo {
                    fmt: NativeFmt::Nv12,
                    width: (size_packed >> 32) as u32,
                    height: (size_packed & 0xFFFF_FFFF) as u32,
                    fps_num: (fps_packed >> 32) as u32,
                    fps_den: (fps_packed & 0xFFFF_FFFF) as u32,
                };
                let fastjpeg = cfg.mode != SendMode::Raw && (info.width * info.height) >= (640 * 480);
                (info, fastjpeg)
            };

            let wire_fmt = if use_fastjpeg || chosen_info.fmt == NativeFmt::Mjpg {
                PixelFormat::Mjpeg
            } else if chosen_info.fmt == NativeFmt::Nv12 {
                PixelFormat::Nv12
            } else {
                PixelFormat::Yuy2
            };

            let w = chosen_info.width;
            let h = chosen_info.height;
            let fps_hint = chosen_info.fps().round().clamp(15.0, 120.0) as u16;
            let native_fmt = chosen_info.fmt;

            // Inner capture loop — exits immediately if user changes camera/res/pause or quits!
            while !app.stop_flag.load(Ordering::Relaxed)
                && app.cam_config_gen.load(Ordering::Acquire) == gen_start
            {
                let mut stream_idx = 0u32;
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut sample = None;
                let res = reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    Some(&mut stream_idx),
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                );
                if res.is_err() {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let Some(sample) = sample else {
                    continue;
                };
                let Ok(media_buf) = sample.ConvertToContiguousBuffer() else {
                    continue;
                };

                let cap_us = app.start.elapsed().as_micros() as u64;
                match extract_sample_bytes(&media_buf, native_fmt, w, h, &mut raw_buf) {
                    Ok(true) => {}
                    _ => continue,
                }

                if use_fastjpeg {
                    match native_fmt {
                        NativeFmt::Nv12 => {
                            nv12_to_ycbcr_interleaved(&raw_buf, w as usize, h as usize, &mut ycbcr_buf);
                        }
                        NativeFmt::Yuy2 => {
                            yuy2_to_ycbcr_interleaved(&raw_buf, w as usize, h as usize, &mut ycbcr_buf);
                        }
                        NativeFmt::Mjpg => {}
                    }
                    if encode_ycbcr_to_jpeg(
                        &ycbcr_buf,
                        w as u16,
                        h as u16,
                        cfg.quality,
                        &mut jpeg_buf,
                    )
                    .is_ok()
                    {
                        app.slot
                            .push(&mut jpeg_buf, wire_fmt, w, h, fps_hint, seq, cap_us);
                        seq = seq.wrapping_add(1);
                    }
                } else {
                    app.slot
                        .push(&mut raw_buf, wire_fmt, w, h, fps_hint, seq, cap_us);
                    seq = seq.wrapping_add(1);
                }
            }

            drop(reader);
            drop(devices);
        }

        let _ = SetThreadExecutionState(ES_CONTINUOUS);
        let _ = MFShutdown();
        CoUninitialize();
    }
}

fn run_network_worker(app: Arc<TxAppState>) {
    let mut send_buf = Vec::with_capacity(2 * 1024 * 1024);
    let mut cached_host: Option<DiscoveredHost> = None;

    while !app.stop_flag.load(Ordering::Relaxed) {
        let cfg = app.settings.lock().unwrap().clone();
        if !cfg.streaming_enabled {
            app.set_status(
                TrayStatus::Paused,
                "已暂停推流（摄像头已释放）".into(),
                cached_host
                    .as_ref()
                    .map(|h| format!("上次主机: {} ({})", h.hostname, h.addr.ip()))
                    .unwrap_or_else(|| "主机: 自动探测模式".into()),
                "LanCam-TX | 已暂停（点击图标恢复推流）".into(),
            );
            std::thread::sleep(Duration::from_millis(120));
            continue;
        }

        let rescan_gen = app.net_rescan_gen.load(Ordering::Acquire);

        // Resolve target host: manual override -> cached host -> multi-NIC LAN auto-discovery!
        let target: DiscoveredHost = if let Some(ref manual) = cfg.manual_host {
            let addr_str = if manual.contains(':') {
                manual.clone()
            } else {
                format!("{manual}:{}", cfg.port)
            };
            if let Ok(addr) = addr_str.parse::<SocketAddr>() {
                DiscoveredHost {
                    addr,
                    hostname: manual.clone(),
                }
            } else {
                app.set_status(
                    TrayStatus::Waiting,
                    format!("无效主机地址: {addr_str}"),
                    "请点击「重新自动探测局域网主机」".into(),
                    "LanCam-TX | 无效主机地址".into(),
                );
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        } else if let Some(ref h) = cached_host {
            h.clone()
        } else {
            app.set_status(
                TrayStatus::Waiting,
                "正在自动探测局域网主机...".into(),
                "请确保台式机已启动 LanCam-RX".into(),
                "LanCam-TX | 正在自动探测局域网主机...".into(),
            );
            match discover_host_multi_iface(Duration::from_secs(2), &app.stop_flag) {
                Some(found) => {
                    cached_host = Some(found.clone());
                    found
                }
                None => continue,
            }
        };

        app.set_status(
            TrayStatus::Waiting,
            format!("正在连接主机 {} ({})...", target.hostname, target.addr.ip()),
            format!("目标主机: {} ({})", target.hostname, target.addr),
            format!("LanCam-TX | 正在连接 {}...", target.addr.ip()),
        );

        let mut stream = match TcpStream::connect_timeout(&target.addr, Duration::from_secs(2)) {
            Ok(s) => s,
            Err(_) => {
                // If cached auto-discovered host failed to connect, drop cache so next loop re-probes!
                cached_host = None;
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };

        let snd_buf = if cfg.mode == SendMode::Raw {
            1024 * 1024
        } else {
            256 * 1024
        };
        tune_tcp_low_latency(&stream, snd_buf, 64 * 1024);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

        let last_half_rtt_us = Arc::new(AtomicU64::new(0));
        let conn_alive = Arc::new(AtomicBool::new(true));
        if let Ok(mut ack_stream) = stream.try_clone() {
            let _ = ack_stream.set_read_timeout(Some(Duration::from_millis(400)));
            let rtt_ref = last_half_rtt_us.clone();
            let alive_ref = conn_alive.clone();
            let app_ref = app.clone();
            let _ = std::thread::Builder::new()
                .name("lancam-ack".into())
                .spawn(move || {
                    while alive_ref.load(Ordering::Relaxed)
                        && !app_ref.stop_flag.load(Ordering::Relaxed)
                    {
                        match read_ack(&mut ack_stream) {
                            Ok((_seq, cap_us)) => {
                                let now_us = app_ref.start.elapsed().as_micros() as u64;
                                if now_us >= cap_us {
                                    rtt_ref.store((now_us - cap_us) / 2, Ordering::Relaxed);
                                }
                            }
                            Err(e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::TimedOut =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                });
        }

        let mut stat_start = Instant::now();
        let mut stat_frames: u64 = 0;
        let mut stat_dropped: u64 = 0;
        let mut stat_bytes: u64 = 0;

        while !app.stop_flag.load(Ordering::Relaxed)
            && app.net_rescan_gen.load(Ordering::Acquire) == rescan_gen
        {
            let cur_cfg = app.settings.lock().unwrap().clone();
            if !cur_cfg.streaming_enabled {
                break;
            }

            let Some((fmt, w, h, fps_hint, seq, cap_us, dropped)) =
                app.slot
                    .take(&mut send_buf, Duration::from_millis(200), &app.stop_flag)
            else {
                continue;
            };

            let hdr = FrameHeader {
                format: fmt,
                flags: if cur_cfg.mirror { 1 } else { 0 },
                fps_hint,
                width: w,
                height: h,
                seq,
                payload_len: send_buf.len() as u32,
                capture_us: cap_us,
            };

            if stream
                .write_all(&hdr.to_bytes())
                .and_then(|_| stream.write_all(&send_buf))
                .is_err()
            {
                cached_host = None;
                break;
            }

            stat_frames += 1;
            stat_dropped += dropped;
            stat_bytes += (hdr.to_bytes().len() + send_buf.len()) as u64;

            let elapsed = stat_start.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                let fps = stat_frames as f64 / elapsed;
                let mbps = (stat_bytes as f64 * 8.0) / (elapsed * 1_000_000.0);
                let half_rtt_ms = last_half_rtt_us.load(Ordering::Relaxed) as f64 / 1000.0;

                let st_line = format!(
                    "推流中: {}x{} {} | {:.1}fps | {:.1}Mbps | ~{:.1}ms",
                    w,
                    h,
                    fmt.name(),
                    fps,
                    mbps,
                    half_rtt_ms
                );
                let host_line = format!("已连主机: {} ({})", target.hostname, target.addr.ip());
                let tip = format!(
                    "LanCam-TX 推流中 -> {}\n{}x{} {:.1}fps {:.1}Mbps (~{:.1}ms)\n丢旧帧:{} | 点击图标管理",
                    target.addr.ip(),
                    w,
                    h,
                    fps,
                    mbps,
                    half_rtt_ms,
                    stat_dropped
                );
                app.set_status(TrayStatus::Live, st_line, host_line, tip);

                stat_start = Instant::now();
                stat_frames = 0;
                stat_dropped = 0;
                stat_bytes = 0;
            }
        }

        conn_alive.store(false, Ordering::Relaxed);
        if app.net_rescan_gen.load(Ordering::Acquire) != rescan_gen {
            // User manually asked to re-probe LAN host: clear manual/cached host!
            cached_host = None;
            app.settings.lock().unwrap().manual_host = None;
            app.save_current_settings();
        }
    }
}

unsafe fn show_tx_menu(hwnd: HWND, app: &TxAppState) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };

    let (st_line, host_line) = {
        let g = app.status.lock().unwrap();
        (g.status_line.clone(), g.host_line.clone())
    };
    let cfg = app.settings.lock().unwrap().clone();
    let cams = app.cameras.lock().unwrap().clone();

    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(wide_null(&st_line).as_ptr()));
    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(wide_null(&host_line).as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);

    let _ = AppendMenuW(
        menu,
        MF_STRING | if cfg.streaming_enabled { MF_CHECKED } else { MF_UNCHECKED },
        CMD_TOGGLE_STREAMING,
        PCWSTR(
            wide_null(if cfg.streaming_enabled {
                "正在推流（点击暂停并关闭镜头）"
            } else {
                "已暂停（点击恢复推流）"
            })
            .as_ptr(),
        ),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_RESCAN_HOST,
        PCWSTR(wide_null("重新自动探测局域网主机").as_ptr()),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);

    // Submenu: Camera Selection
    if let Ok(cam_sub) = CreatePopupMenu() {
        if cams.is_empty() {
            let _ = AppendMenuW(
                cam_sub,
                MF_STRING | MF_GRAYED,
                0,
                PCWSTR(wide_null("(未检测到摄像头)").as_ptr()),
            );
        } else {
            for (idx, name) in cams.iter().take(16).enumerate() {
                let label = format!("#{idx} {name}");
                let _ = AppendMenuW(
                    cam_sub,
                    MF_STRING | if idx == cfg.camera_index { MF_CHECKED } else { MF_UNCHECKED },
                    CMD_CAM_BASE + idx,
                    PCWSTR(wide_null(&label).as_ptr()),
                );
            }
        }
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            cam_sub.0 as usize,
            PCWSTR(wide_null("选择摄像头").as_ptr()),
        );
    }

    // Submenu: Resolution
    if let Ok(res_sub) = CreatePopupMenu() {
        let items = [
            (CMD_RES_1080P, 1920u32, 1080u32, "1920 x 1080 (1080p)"),
            (CMD_RES_720P, 1280, 720, "1280 x 720 (720p 推荐)"),
            (CMD_RES_600P, 800, 600, "800 x 600"),
            (CMD_RES_480P, 640, 480, "640 x 480 (最省性能)"),
        ];
        for (id, w, h, label) in items {
            let checked = cfg.width == w && cfg.height == h;
            let _ = AppendMenuW(
                res_sub,
                MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED },
                id,
                PCWSTR(wide_null(label).as_ptr()),
            );
        }
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            res_sub.0 as usize,
            PCWSTR(wide_null("分辨率").as_ptr()),
        );
    }

    // Submenu: Quality / Mode
    if let Ok(mode_sub) = CreatePopupMenu() {
        let is_raw = cfg.mode == SendMode::Raw;
        let _ = AppendMenuW(
            mode_sub,
            MF_STRING | if !is_raw && cfg.quality <= 65 { MF_CHECKED } else { MF_UNCHECKED },
            CMD_MODE_Q60,
            PCWSTR(wide_null("省带宽轻量 JPEG (Q=60, ~12 Mbps 推荐)").as_ptr()),
        );
        let _ = AppendMenuW(
            mode_sub,
            MF_STRING
                | if !is_raw && cfg.quality > 65 && cfg.quality <= 80 {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                },
            CMD_MODE_Q75,
            PCWSTR(wide_null("标准轻量 JPEG (Q=75, ~20 Mbps)").as_ptr()),
        );
        let _ = AppendMenuW(
            mode_sub,
            MF_STRING | if !is_raw && cfg.quality > 80 { MF_CHECKED } else { MF_UNCHECKED },
            CMD_MODE_Q88,
            PCWSTR(wide_null("高清轻量 JPEG (Q=88, ~35 Mbps)").as_ptr()),
        );
        let _ = AppendMenuW(mode_sub, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(
            mode_sub,
            MF_STRING | if is_raw { MF_CHECKED } else { MF_UNCHECKED },
            CMD_MODE_RAW,
            PCWSTR(wide_null("零编码裸传 RAW (CPU 最低，占 ~330 Mbps)").as_ptr()),
        );
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            mode_sub.0 as usize,
            PCWSTR(wide_null("画质与带宽模式").as_ptr()),
        );
    }

    let _ = AppendMenuW(
        menu,
        MF_STRING | if cfg.mirror { MF_CHECKED } else { MF_UNCHECKED },
        CMD_TOGGLE_MIRROR,
        PCWSTR(wide_null("左右镜像画面（前置推荐，平板零开销）").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING | if cfg.keep_awake { MF_CHECKED } else { MF_UNCHECKED },
        CMD_TOGGLE_KEEP_AWAKE,
        PCWSTR(wide_null("推流时阻止平板休眠断流").as_ptr()),
    );

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_EXIT,
        PCWSTR(wide_null("退出 LanCam-TX").as_ptr()),
    );

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

unsafe extern "system" fn tx_tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TxAppState;

    match msg {
        WM_TRAY_CALLBACK => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if !ptr.is_null() {
                let app = &*ptr;
                // On tablets/touchscreens, BOTH left-click and right-click open the menu!
                if ev == WM_LBUTTONUP || ev == WM_RBUTTONUP || ev == WM_LBUTTONDBLCLK {
                    show_tx_menu(hwnd, app);
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            if !ptr.is_null() {
                let app = &*ptr;
                let cmd = (wparam.0 & 0xFFFF) as usize;
                let mut reinit_cam = false;
                let mut save = false;

                match cmd {
                    CMD_TOGGLE_STREAMING => {
                        let mut s = app.settings.lock().unwrap();
                        s.streaming_enabled = !s.streaming_enabled;
                        reinit_cam = true;
                    }
                    CMD_RESCAN_HOST => {
                        app.net_rescan_gen.fetch_add(1, Ordering::Release);
                    }
                    CMD_TOGGLE_MIRROR => {
                        let mut s = app.settings.lock().unwrap();
                        s.mirror = !s.mirror;
                        save = true;
                    }
                    CMD_TOGGLE_KEEP_AWAKE => {
                        let mut s = app.settings.lock().unwrap();
                        s.keep_awake = !s.keep_awake;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_RES_1080P => {
                        let mut s = app.settings.lock().unwrap();
                        s.width = 1920;
                        s.height = 1080;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_RES_720P => {
                        let mut s = app.settings.lock().unwrap();
                        s.width = 1280;
                        s.height = 720;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_RES_600P => {
                        let mut s = app.settings.lock().unwrap();
                        s.width = 800;
                        s.height = 600;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_RES_480P => {
                        let mut s = app.settings.lock().unwrap();
                        s.width = 640;
                        s.height = 480;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_MODE_Q60 => {
                        let mut s = app.settings.lock().unwrap();
                        s.mode = SendMode::Auto;
                        s.quality = 60;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_MODE_Q75 => {
                        let mut s = app.settings.lock().unwrap();
                        s.mode = SendMode::Auto;
                        s.quality = 75;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_MODE_Q88 => {
                        let mut s = app.settings.lock().unwrap();
                        s.mode = SendMode::Auto;
                        s.quality = 88;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_MODE_RAW => {
                        let mut s = app.settings.lock().unwrap();
                        s.mode = SendMode::Raw;
                        reinit_cam = true;
                        save = true;
                    }
                    CMD_EXIT => {
                        app.stop_flag.store(true, Ordering::SeqCst);
                        app.cam_config_gen.fetch_add(1, Ordering::Release);
                        let _ = DestroyWindow(hwnd);
                    }
                    c if (CMD_CAM_BASE..CMD_CAM_BASE + 16).contains(&c) => {
                        let idx = c - CMD_CAM_BASE;
                        let mut s = app.settings.lock().unwrap();
                        s.camera_index = idx;
                        reinit_cam = true;
                        save = true;
                    }
                    _ => {}
                }

                if save {
                    app.save_current_settings();
                }
                if reinit_cam {
                    app.cam_config_gen.fetch_add(1, Ordering::Release);
                }
            }
            LRESULT(0)
        }
        WM_APP_UPDATE_TRAY => {
            if !ptr.is_null() {
                let app = &*ptr;
                let (st, tip) = {
                    let g = app.status.lock().unwrap();
                    (g.tray_status, g.tooltip.clone())
                };
                if let Some(ref icon) = *app.tray_icon.lock().unwrap() {
                    icon.update(st, &tip);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                let app = &*ptr;
                *app.tray_icon.lock().unwrap() = None;
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    if std::env::args().any(|a| a == "--list") {
        run_cli_list_and_exit();
        return;
    }

    let Some(_guard) = SingleInstanceGuard::acquire("Local\\LanCamTxSingleInstance") else {
        unsafe {
            let t = wide_null("LanCam-TX 已在运行");
            let b = wide_null("LanCam-TX 已经在系统托盘运行中！\n点击任务栏右下角托盘图标即可切换摄像头、分辨率或暂停。");
            MessageBoxW(None, PCWSTR(b.as_ptr()), PCWSTR(t.as_ptr()), MB_OK | MB_ICONINFORMATION);
        }
        return;
    };

    let cam_names = quick_probe_camera_names();
    let settings = load_settings(&cam_names);
    let chosen_cam_label = cam_names
        .get(settings.camera_index)
        .cloned()
        .unwrap_or_else(|| format!("摄像头 #{}", settings.camera_index));

    let app = Arc::new(TxAppState {
        stop_flag: AtomicBool::new(false),
        cam_config_gen: AtomicU64::new(0),
        net_rescan_gen: AtomicU64::new(0),
        tray_hwnd: AtomicIsize::new(0),
        cameras: Mutex::new(cam_names),
        settings: Mutex::new(settings),
        status: Mutex::new(SharedTxStatus {
            tray_status: TrayStatus::Waiting,
            status_line: "正在自动探测局域网主机...".into(),
            host_line: format!("已选镜头: {chosen_cam_label}"),
            tooltip: "LanCam-TX | 正在自动探测局域网主机...".into(),
        }),
        tray_icon: Mutex::new(None),
        slot: Arc::new(LatestFrameSlot::new()),
        start: Instant::now(),
    });

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = wide_null("LanCamTxTrayHostClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tx_tray_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(wide_null("LanCam-TX").as_ptr()),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .expect("CreateWindowExW failed");

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&app) as isize);
        app.tray_hwnd.store(hwnd.0 as isize, Ordering::Release);

        let tray = TrayIcon::add(
            hwnd,
            2,
            WM_TRAY_CALLBACK,
            TrayStatus::Waiting,
            "LanCam-TX | 正在自动探测局域网主机...",
        );
        tray.notify_balloon(
            "LanCam-TX 已隐藏到系统托盘",
            &format!("已自动选择 {chosen_cam_label}，正在探测局域网主机。\n点击右下角托盘图标可随时切换摄像头/画质/暂停。"),
        );
        *app.tray_icon.lock().unwrap() = Some(tray);

        let cap_app = app.clone();
        let cap_thread = std::thread::Builder::new()
            .name("lancam-tx-cap".into())
            .spawn(move || run_capture_worker(cap_app))
            .expect("spawn capture thread");

        let net_app = app.clone();
        let net_thread = std::thread::Builder::new()
            .name("lancam-tx-net".into())
            .spawn(move || run_network_worker(net_app))
            .expect("spawn network thread");

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        app.stop_flag.store(true, Ordering::SeqCst);
        app.cam_config_gen.fetch_add(1, Ordering::Release);
        let _ = cap_thread.join();
        let _ = net_thread.join();
    }
}
