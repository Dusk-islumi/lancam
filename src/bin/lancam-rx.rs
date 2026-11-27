//! lancam-rx: Desktop ultra-low-latency LAN virtual camera receiver (System Tray App).
//! - Runs silently in the Windows System Tray (zero console window).
//! - Video-only (zero audio latency/overhead).
//! - Writes directly into `OBSVirtualCamVideo` shared memory — completely bypassing OBS Studio!
//! - Broadcasts multi-interface LAN beacons so ARM64 tablets auto-discover this host effortlessly.
//! - Left-click tray icon toggles the live preview window; closing preview hides with 0% CPU overhead.

#![windows_subsystem = "windows"]

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lancam::colorspace::{decode_mjpeg_to_nv12, mirror_nv12_in_place, yuy2_to_nv12};
use lancam::discovery::{best_lan_ipv4, spawn_host_beacon_and_responder};
use lancam::obs_vcam::ObsVirtualCam;
use lancam::preview::PreviewHandle;
use lancam::protocol::{
    tune_tcp_low_latency, write_ack, FrameHeader, PixelFormat, DEFAULT_PORT, HEADER_SIZE,
};
use lancam::tray::{
    load_ini, portable_config_path, save_ini, wide_null, SingleInstanceGuard, TrayIcon, TrayStatus,
};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu,
    TranslateMessage, GWLP_USERDATA, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MF_CHECKED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SW_SHOWNORMAL, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
};

const WM_TRAY_CALLBACK: u32 = WM_APP + 10;
const WM_APP_UPDATE_TRAY: u32 = WM_APP + 11;
const WM_APP_FATAL: u32 = WM_APP + 12;

const CMD_TOGGLE_PREVIEW: usize = 1001;
const CMD_TOGGLE_MIRROR: usize = 1002;
const CMD_TOGGLE_TEST: usize = 1003;
const CMD_ALLOW_FIREWALL: usize = 1004;
const CMD_EXIT: usize = 1099;

struct CliConfig {
    port: u16,
    poll_fps: u32,
    start_preview: bool,
    mirror: bool,
    test_pattern: bool,
}

fn load_config() -> CliConfig {
    let ini_path = portable_config_path("lancam-rx.ini");
    let ini = load_ini(&ini_path);

    let mut cfg = CliConfig {
        port: ini
            .get("port")
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_PORT),
        poll_fps: ini
            .get("poll_fps")
            .and_then(|v| v.parse().ok())
            .unwrap_or(60),
        start_preview: ini
            .get("start_preview")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        mirror: ini
            .get("mirror")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        test_pattern: false,
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" if i + 1 < args.len() => {
                cfg.port = args[i + 1].parse().unwrap_or(cfg.port);
                i += 2;
            }
            "--poll-fps" if i + 1 < args.len() => {
                cfg.poll_fps = args[i + 1].parse().unwrap_or(cfg.poll_fps);
                i += 2;
            }
            "--preview" => {
                cfg.start_preview = true;
                i += 1;
            }
            "--no-preview" => {
                cfg.start_preview = false;
                i += 1;
            }
            "--mirror" => {
                cfg.mirror = true;
                i += 1;
            }
            "--test-pattern" => {
                cfg.test_pattern = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    cfg
}

fn save_rx_settings(port: u16, poll_fps: u32, mirror: bool) {
    let mut map = BTreeMap::new();
    map.insert("port".into(), port.to_string());
    map.insert("poll_fps".into(), poll_fps.to_string());
    map.insert("mirror".into(), if mirror { "1" } else { "0" }.into());
    save_ini(&portable_config_path("lancam-rx.ini"), &map);
}

struct SharedStatus {
    tray_status: TrayStatus,
    status_line: String,
    tooltip: String,
    fatal_error: Option<String>,
}

struct RxAppState {
    port: u16,
    poll_fps: u32,
    local_ip_label: String,
    stop_flag: Arc<AtomicBool>,
    mirror_flag: Arc<AtomicBool>,
    test_flag: Arc<AtomicBool>,
    preview: PreviewHandle,
    tray_hwnd: AtomicIsize,
    status: Mutex<SharedStatus>,
    tray_icon: Mutex<Option<TrayIcon>>,
}

impl RxAppState {
    fn set_status(&self, st: TrayStatus, status_line: String, tooltip: String) {
        {
            let mut g = self.status.lock().unwrap();
            g.tray_status = st;
            g.status_line = status_line;
            g.tooltip = tooltip;
        }
        let raw = self.tray_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut _), WM_APP_UPDATE_TRAY, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn post_fatal(&self, msg: String) {
        {
            let mut g = self.status.lock().unwrap();
            g.fatal_error = Some(msg);
        }
        let raw = self.tray_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut _), WM_APP_FATAL, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn elapsed_100ns(start: Instant) -> u64 {
    (start.elapsed().as_nanos() / 100) as u64
}

fn ensure_vcam_size(
    vcam_opt: &mut Option<ObsVirtualCam>,
    w: u32,
    h: u32,
    poll_fps: u32,
) -> io::Result<&mut ObsVirtualCam> {
    let need_recreate = match vcam_opt {
        Some(v) => v.width() != w || v.height() != h,
        None => true,
    };
    if need_recreate {
        *vcam_opt = None;
        std::thread::sleep(Duration::from_millis(20));
        let v = ObsVirtualCam::create(w, h, poll_fps)?;
        *vcam_opt = Some(v);
    }
    Ok(vcam_opt.as_mut().unwrap())
}

fn write_test_bar_frame(vcam: &mut ObsVirtualCam, frame_no: usize, do_mirror: bool, ts: u64) {
    let w = vcam.width() as usize;
    let h = vcam.height() as usize;
    let shift = (frame_no * 8) % w;
    vcam.write_nv12_in_place(ts, |dst| {
        let y_size = w * h;
        let (y_plane, uv_plane) = dst.split_at_mut(y_size);
        for row in 0..h {
            let line = &mut y_plane[row * w..(row + 1) * w];
            for x in 0..w {
                let bar = ((x + shift) * 8 / w) % 8;
                line[x] = [235, 210, 170, 145, 106, 81, 41, 16][bar];
            }
        }
        for row in 0..(h / 2) {
            let line = &mut uv_plane[row * w..(row + 1) * w];
            for x in (0..w).step_by(2) {
                let bar = ((x + shift) * 8 / w) % 8;
                let (u, v) = [
                    (128, 128),
                    (16, 146),
                    (166, 16),
                    (54, 34),
                    (202, 222),
                    (90, 240),
                    (240, 110),
                    (128, 128),
                ][bar];
                line[x] = u;
                line[x + 1] = v;
            }
        }
        if do_mirror {
            mirror_nv12_in_place(dst, w, h);
        }
    });
}

fn handle_client(
    mut stream: TcpStream,
    peer: SocketAddr,
    vcam_opt: &mut Option<ObsVirtualCam>,
    app: &Arc<RxAppState>,
    start: Instant,
) {
    tune_tcp_low_latency(&stream, 64 * 1024, 4 * 1024 * 1024);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));

    app.set_status(
        TrayStatus::Live,
        format!("已连接平板: {}", peer.ip()),
        format!("LanCam-RX | 已连接 {}", peer.ip()),
    );

    let mut hdr_buf = [0u8; HEADER_SIZE];
    let mut payload = Vec::with_capacity(2 * 1024 * 1024);
    let mut scratch_ycbcr = Vec::with_capacity(1920 * 1080 * 3);

    let mut stat_start = Instant::now();
    let mut stat_frames: u64 = 0;
    let mut stat_bytes: u64 = 0;
    let mut stat_decode_us: u64 = 0;
    let mut last_frame_time = Instant::now();
    let mut last_keepalive = Instant::now();

    while !app.stop_flag.load(Ordering::Relaxed) && !app.test_flag.load(Ordering::Relaxed) {
        match stream.read_exact(&mut hdr_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                if last_keepalive.elapsed() >= Duration::from_millis(100) {
                    if let Some(v) = vcam_opt.as_mut() {
                        v.keepalive_repeat_last(elapsed_100ns(start));
                    }
                    last_keepalive = Instant::now();
                }
                if last_frame_time.elapsed() >= Duration::from_secs(5) {
                    break;
                }
                continue;
            }
            Err(_) => break,
        }

        let Ok(hdr) = FrameHeader::from_bytes(&hdr_buf) else {
            break;
        };

        let len = hdr.payload_len as usize;
        if payload.len() != len {
            payload.resize(len, 0);
        }

        let mut read_off = 0;
        let payload_deadline = Instant::now() + Duration::from_secs(2);
        let mut payload_ok = true;
        while read_off < len && !app.stop_flag.load(Ordering::Relaxed) {
            match stream.read(&mut payload[read_off..len]) {
                Ok(0) => {
                    payload_ok = false;
                    break;
                }
                Ok(n) => read_off += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                    if Instant::now() > payload_deadline {
                        payload_ok = false;
                        break;
                    }
                }
                Err(_) => {
                    payload_ok = false;
                    break;
                }
            }
        }
        if !payload_ok {
            break;
        }

        if hdr.seq % 15 == 0 {
            let _ = write_ack(&mut stream, hdr.seq, hdr.capture_us);
        }

        let t_dec = Instant::now();
        let Ok(vcam) = ensure_vcam_size(vcam_opt, hdr.width, hdr.height, app.poll_fps) else {
            break;
        };

        let w = hdr.width as usize;
        let h = hdr.height as usize;
        let do_mirror = app.mirror_flag.load(Ordering::Relaxed) ^ ((hdr.flags & 1) != 0);
        let ts = elapsed_100ns(start);
        let mut ok = true;

        match hdr.format {
            PixelFormat::Nv12 => {
                let expected = w * h * 3 / 2;
                if payload.len() >= expected {
                    vcam.write_nv12_in_place(ts, |dst| {
                        dst.copy_from_slice(&payload[..expected]);
                        if do_mirror {
                            mirror_nv12_in_place(dst, w, h);
                        }
                    });
                } else {
                    ok = false;
                }
            }
            PixelFormat::Yuy2 => {
                let expected = w * h * 2;
                if payload.len() >= expected {
                    vcam.write_nv12_in_place(ts, |dst| {
                        yuy2_to_nv12(&payload[..expected], w, h, dst);
                        if do_mirror {
                            mirror_nv12_in_place(dst, w, h);
                        }
                    });
                } else {
                    ok = false;
                }
            }
            PixelFormat::Mjpeg => {
                vcam.write_nv12_in_place(ts, |dst| {
                    if decode_mjpeg_to_nv12(&payload, w, h, &mut scratch_ycbcr, dst).is_err() {
                        ok = false;
                    } else if do_mirror {
                        mirror_nv12_in_place(dst, w, h);
                    }
                });
            }
        }

        if !ok {
            continue;
        }

        let dec_us = t_dec.elapsed().as_micros() as u64;
        if app.preview.is_visible() {
            app.preview.push_nv12(vcam.latest_nv12(), hdr.width, hdr.height);
        }

        last_frame_time = Instant::now();
        last_keepalive = last_frame_time;
        stat_frames += 1;
        stat_bytes += (HEADER_SIZE + len) as u64;
        stat_decode_us += dec_us;

        let elapsed = stat_start.elapsed().as_secs_f64();
        if elapsed >= 1.0 {
            let fps = stat_frames as f64 / elapsed;
            let mbps = (stat_bytes as f64 * 8.0) / (elapsed * 1_000_000.0);
            let avg_dec_ms = (stat_decode_us as f64 / stat_frames.max(1) as f64) / 1000.0;

            let line = format!(
                "直播中: {}x{} {} | {:.1} fps | {:.1} Mbps | {:.2}ms",
                hdr.width,
                hdr.height,
                hdr.format.name(),
                fps,
                mbps,
                avg_dec_ms
            );
            let tip = format!(
                "LanCam-RX 直播中\n{}x{} {:.1}fps {:.1}Mbps\n左键开关预览 | 右键菜单",
                hdr.width, hdr.height, fps, mbps
            );
            app.set_status(TrayStatus::Live, line, tip);
            app.preview.set_title(format!(
                "LanCam 预览 | {}x{} {} | {:.1} fps | {:.1} Mbps | 写入 {:.2} ms (关闭仅隐藏)",
                hdr.width,
                hdr.height,
                hdr.format.name(),
                fps,
                mbps,
                avg_dec_ms
            ));

            stat_start = Instant::now();
            stat_frames = 0;
            stat_bytes = 0;
            stat_decode_us = 0;
        }
    }
}

fn run_receiver_worker(app: Arc<RxAppState>) {
    let start = Instant::now();
    let mut vcam_opt: Option<ObsVirtualCam> = None;

    if let Err(e) = ensure_vcam_size(&mut vcam_opt, 1280, 720, app.poll_fps) {
        app.post_fatal(format!(
            "无法创建虚拟摄像头共享内存 (OBSVirtualCamVideo):\n{e}\n\n请先关闭 OBS Studio 里的「虚拟摄像机」或其他正在运行的 LanCam-RX。"
        ));
        return;
    }

    let _ = spawn_host_beacon_and_responder(app.port, app.stop_flag.clone());

    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), app.port);
    let listener = match TcpListener::bind(bind_addr) {
        Ok(l) => l,
        Err(e) => {
            app.post_fatal(format!("监听局域网端口 {} 失败:\n{e}", app.port));
            return;
        }
    };
    let _ = listener.set_nonblocking(true);

    let mut test_frame_no: usize = 0;
    let mut last_keepalive = Instant::now();
    let mut was_test = false;

    while !app.stop_flag.load(Ordering::Relaxed) {
        if app.test_flag.load(Ordering::Relaxed) {
            if !was_test {
                was_test = true;
                let _ = ensure_vcam_size(&mut vcam_opt, 1280, 720, app.poll_fps);
                app.set_status(
                    TrayStatus::Live,
                    "本地测试彩条运行中 (1280x720 @ 60Hz)".into(),
                    "LanCam-RX | 本地彩条测试中\n选择 OBS Virtual Camera 查看".into(),
                );
                app.preview
                    .set_title("LanCam 预览 | 本地测试彩条 1280x720 (关闭仅隐藏)".into());
            }
            if let Some(vcam) = vcam_opt.as_mut() {
                let ts = elapsed_100ns(start);
                let mir = app.mirror_flag.load(Ordering::Relaxed);
                write_test_bar_frame(vcam, test_frame_no, mir, ts);
                if app.preview.is_visible() {
                    app.preview.push_nv12(vcam.latest_nv12(), vcam.width(), vcam.height());
                }
                test_frame_no = test_frame_no.wrapping_add(1);
            }
            std::thread::sleep(Duration::from_millis(16));
            continue;
        } else if was_test {
            was_test = false;
            app.set_status(
                TrayStatus::Waiting,
                format!("等待平板自动连接 ({})", app.local_ip_label),
                format!("LanCam-RX 等待连接 ({})\n左键开关预览 | 右键菜单", app.local_ip_label),
            );
            app.preview.set_title("LanCam 预览 | 等待平板连接...".into());
        }

        match listener.accept() {
            Ok((stream, peer)) => {
                let _ = stream.set_nonblocking(false);
                handle_client(stream, peer, &mut vcam_opt, &app, start);
                if !app.stop_flag.load(Ordering::Relaxed) && !app.test_flag.load(Ordering::Relaxed) {
                    app.set_status(
                        TrayStatus::Waiting,
                        format!("等待平板重新连接 ({})", app.local_ip_label),
                        format!("LanCam-RX 等待重连 ({})\n左键开关预览 | 右键菜单", app.local_ip_label),
                    );
                    app.preview.set_title("LanCam 预览 | 等待平板重连...".into());
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if last_keepalive.elapsed() >= Duration::from_millis(100) {
                    if let Some(v) = vcam_opt.as_mut() {
                        v.keepalive_repeat_last(elapsed_100ns(start));
                    }
                    last_keepalive = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn launch_firewall_allow_uac(port: u16) {
    let ps_cmd = format!(
        "-NoProfile -ExecutionPolicy Bypass -Command \"Remove-NetFirewallRule -DisplayName 'LanCam-RX*' -ErrorAction SilentlyContinue; \
         New-NetFirewallRule -DisplayName 'LanCam-RX TCP {port}' -Direction Inbound -Protocol TCP -LocalPort {port} -Profile Private -Action Allow | Out-Null; \
         New-NetFirewallRule -DisplayName 'LanCam-RX UDP 28900' -Direction Inbound -Protocol UDP -LocalPort 28900 -Profile Private -Action Allow | Out-Null; \
         Write-Host 'LanCam-RX 防火墙放行成功！' -ForegroundColor Green; Start-Sleep -Seconds 2\""
    );
    let verb = wide_null("runas");
    let file = wide_null("powershell.exe");
    let params = wide_null(&ps_cmd);
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            None,
            SW_SHOWNORMAL,
        );
    }
}

unsafe fn show_rx_menu(hwnd: HWND, app: &RxAppState) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };

    let status_text = app.status.lock().unwrap().status_line.clone();
    let ip_text = format!("本机监听: {} (已开启局域网自动广播)", app.local_ip_label);
    let pv_on = app.preview.is_visible();
    let mir_on = app.mirror_flag.load(Ordering::Relaxed);
    let test_on = app.test_flag.load(Ordering::Relaxed);

    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(wide_null(&status_text).as_ptr()));
    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(wide_null(&ip_text).as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);

    let _ = AppendMenuW(
        menu,
        MF_STRING | if pv_on { MF_CHECKED } else { MF_UNCHECKED },
        CMD_TOGGLE_PREVIEW,
        PCWSTR(wide_null("显示实时预览画面（左键托盘图标快捷切换）").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING | if mir_on { MF_CHECKED } else { MF_UNCHECKED },
        CMD_TOGGLE_MIRROR,
        PCWSTR(wide_null("左右镜像画面").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING | if test_on { MF_CHECKED } else { MF_UNCHECKED },
        CMD_TOGGLE_TEST,
        PCWSTR(wide_null("本地彩条测试（验证 OBS Virtual Camera）").as_ptr()),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_ALLOW_FIREWALL,
        PCWSTR(wide_null("一键放行局域网防火墙（首次连不上时点此）...").as_ptr()),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_EXIT,
        PCWSTR(wide_null("退出 LanCam-RX").as_ptr()),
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

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RxAppState;

    match msg {
        WM_TRAY_CALLBACK => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if !ptr.is_null() {
                let app = &*ptr;
                match ev {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        app.preview.toggle();
                    }
                    WM_RBUTTONUP => {
                        show_rx_menu(hwnd, app);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            if !ptr.is_null() {
                let app = &*ptr;
                let cmd = (wparam.0 & 0xFFFF) as usize;
                match cmd {
                    CMD_TOGGLE_PREVIEW => {
                        app.preview.toggle();
                    }
                    CMD_TOGGLE_MIRROR => {
                        let prev = app.mirror_flag.fetch_xor(true, Ordering::SeqCst);
                        save_rx_settings(app.port, app.poll_fps, !prev);
                    }
                    CMD_TOGGLE_TEST => {
                        app.test_flag.fetch_xor(true, Ordering::SeqCst);
                    }
                    CMD_ALLOW_FIREWALL => {
                        launch_firewall_allow_uac(app.port);
                    }
                    CMD_EXIT => {
                        app.stop_flag.store(true, Ordering::SeqCst);
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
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
        WM_APP_FATAL => {
            if !ptr.is_null() {
                let app = &*ptr;
                let err_msg = app
                    .status
                    .lock()
                    .unwrap()
                    .fatal_error
                    .clone()
                    .unwrap_or_else(|| "发生未知错误".into());
                let title = wide_null("LanCam-RX 启动失败");
                let body = wide_null(&err_msg);
                MessageBoxW(hwnd, PCWSTR(body.as_ptr()), PCWSTR(title.as_ptr()), MB_OK | MB_ICONERROR);
                app.stop_flag.store(true, Ordering::SeqCst);
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                let app = &*ptr;
                *app.tray_icon.lock().unwrap() = None;
                app.preview.shutdown();
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    let Some(_guard) = SingleInstanceGuard::acquire("Local\\LanCamRxSingleInstance") else {
        unsafe {
            let t = wide_null("LanCam-RX 已在运行");
            let b = wide_null("LanCam-RX 已经在系统托盘运行中！\n请查看屏幕右下角任务栏托盘图标（左键打开预览，右键打开菜单）。");
            MessageBoxW(None, PCWSTR(b.as_ptr()), PCWSTR(t.as_ptr()), MB_OK | MB_ICONINFORMATION);
        }
        return;
    };

    let cfg = load_config();
    let ip_str = best_lan_ipv4()
        .map(|ip| format!("{ip}:{}", cfg.port))
        .unwrap_or_else(|| format!("0.0.0.0:{}", cfg.port));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let mirror_flag = Arc::new(AtomicBool::new(cfg.mirror));
    let test_flag = Arc::new(AtomicBool::new(cfg.test_pattern));
    let preview = PreviewHandle::spawn(cfg.start_preview, mirror_flag.clone());

    let app = Arc::new(RxAppState {
        port: cfg.port,
        poll_fps: cfg.poll_fps,
        local_ip_label: ip_str.clone(),
        stop_flag: stop_flag.clone(),
        mirror_flag,
        test_flag,
        preview,
        tray_hwnd: AtomicIsize::new(0),
        status: Mutex::new(SharedStatus {
            tray_status: TrayStatus::Waiting,
            status_line: format!("等待平板自动连接 ({ip_str})"),
            tooltip: format!("LanCam-RX 等待连接 ({ip_str})\n左键开关预览 | 右键菜单"),
            fatal_error: None,
        }),
        tray_icon: Mutex::new(None),
    });

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = wide_null("LanCamRxTrayHostClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(wide_null("LanCam-RX").as_ptr()),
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

        let tip = app.status.lock().unwrap().tooltip.clone();
        let tray = TrayIcon::add(hwnd, 1, WM_TRAY_CALLBACK, TrayStatus::Waiting, &tip);
        tray.notify_balloon(
            "LanCam-RX 已最小化到系统托盘",
            &format!("已开启局域网自动广播 ({ip_str})，平板端打开即可自动连接。\n左键托盘图标开关预览，右键管理。"),
        );
        *app.tray_icon.lock().unwrap() = Some(tray);

        let worker_app = app.clone();
        let worker = std::thread::Builder::new()
            .name("lancam-rx-worker".into())
            .spawn(move || run_receiver_worker(worker_app))
            .expect("spawn rx worker");

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        stop_flag.store(true, Ordering::SeqCst);
        let _ = worker.join();
    }
}
