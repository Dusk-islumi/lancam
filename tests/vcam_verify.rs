use lancam::colorspace::{
    decode_mjpeg_to_nv12, encode_ycbcr_to_jpeg, nv12_to_bgra, nv12_to_ycbcr_interleaved,
};
use lancam::discovery::{
    best_lan_ipv4, discover_host_multi_iface_on, enumerate_ipv4_interfaces,
    spawn_host_beacon_and_responder_on,
};
use lancam::obs_vcam::ObsVirtualCam;
use lancam::preview::PreviewHandle;
use lancam::tray::{create_camera_icon, TrayStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;
use windows::core::{Interface, GUID};
use windows::Win32::Media::DirectShow::{IAMStreamConfig, IBaseFilter, IEnumPins, IPin};
use windows::Win32::Media::MediaFoundation::AM_MEDIA_TYPE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};

#[repr(C)]
struct VideoInfoHeader {
    rc_source: [i32; 4],
    rc_target: [i32; 4],
    dw_bit_rate: u32,
    dw_bit_error_rate: u32,
    avg_time_per_frame: i64,
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

// Official OBS Virtual Camera DirectShow CLSID: {A3FCE0F5-3493-419F-958A-ABA1250EC20B}
const CLSID_OBS_VIRTUAL_CAM: GUID = GUID::from_u128(0xA3FCE0F5_3493_419F_958A_ABA1250EC20B);

#[test]
fn verify_mjpeg_ycbcr_nv12_roundtrip() {
    let w = 640usize;
    let h = 480usize;
    let mut nv12 = vec![0u8; w * h * 3 / 2];
    for row in 0..h {
        for x in 0..w {
            nv12[row * w + x] = ((x * 255) / w) as u8;
        }
    }
    for i in (w * h)..nv12.len() {
        nv12[i] = 128;
    }

    let mut ycbcr = Vec::new();
    nv12_to_ycbcr_interleaved(&nv12, w, h, &mut ycbcr);

    let mut jpeg = Vec::new();
    encode_ycbcr_to_jpeg(&ycbcr, w as u16, h as u16, 80, &mut jpeg).expect("jpeg encode");
    assert!(jpeg.len() > 500 && jpeg.len() < 100_000);

    let mut scratch = Vec::new();
    let mut nv12_out = vec![0u8; w * h * 3 / 2];
    decode_mjpeg_to_nv12(&jpeg, w, h, &mut scratch, &mut nv12_out).expect("jpeg decode");

    // Verify gradient survived cleanly
    assert!(nv12_out[10] < 30, "left edge should be dark, got {}", nv12_out[10]);
    assert!(nv12_out[w - 10] > 220, "right edge should be bright, got {}", nv12_out[w - 10]);

    // Also test DHT-stripped hardware MJPEG compatibility!
    let mut stripped = Vec::with_capacity(jpeg.len());
    let mut i = 0;
    while i < jpeg.len() {
        if i + 3 < jpeg.len() && jpeg[i] == 0xFF && jpeg[i + 1] == 0xC4 {
            let seg_len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
            i += 2 + seg_len;
        } else {
            stripped.push(jpeg[i]);
            i += 1;
        }
    }
    assert!(stripped.len() < jpeg.len(), "DHT should have been stripped");
    let mut nv12_dht_out = vec![0u8; w * h * 3 / 2];
    decode_mjpeg_to_nv12(&stripped, w, h, &mut scratch, &mut nv12_dht_out)
        .expect("DHT-less MJPEG decode should succeed via standard Annex K table injection");
    assert!(nv12_dht_out[10] < 30);
    assert!(nv12_dht_out[w - 10] > 220);
}

#[test]
fn verify_obs_virtualcam_dll_reads_our_shared_memory() {
    // Use distinctive non-default resolution 960x540 @ 60Hz so we prove
    // obs-virtualcam-module64.dll genuinely parsed OUR QueueHeader!
    let mut vcam = ObsVirtualCam::create(960, 540, 60)
        .expect("ObsVirtualCam::create failed (is OBS virtual cam already running?)");
    let frame = vec![128u8; vcam.nv12_size()];
    vcam.write_nv12(&frame, 166_666);

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let filter: IBaseFilter = CoCreateInstance(&CLSID_OBS_VIRTUAL_CAM, None, CLSCTX_INPROC_SERVER)
            .expect("Failed to instantiate OBS Virtual Camera DirectShow filter");

        let enum_pins: IEnumPins = filter.EnumPins().expect("EnumPins");
        let mut pins: [Option<IPin>; 1] = [None];
        let mut fetched = 0u32;
        enum_pins.Next(&mut pins, Some(&mut fetched)).ok().expect("Next pin");
        assert_eq!(fetched, 1, "OBS Virtual Camera should have 1 output pin");

        let pin = pins[0].take().unwrap();
        let stream_cfg: IAMStreamConfig = pin.cast().expect("IAMStreamConfig");
        let pmt: *mut AM_MEDIA_TYPE = stream_cfg.GetFormat().expect("GetFormat");
        assert!(!pmt.is_null());

        let mt = &*pmt;
        assert!(!mt.pbFormat.is_null());
        assert!(mt.cbFormat as usize >= std::mem::size_of::<VideoInfoHeader>());

        let vih = &*(mt.pbFormat as *const VideoInfoHeader);
        let bw = vih.bi_width;
        let bh = vih.bi_height.abs();
        let avg_time = vih.avg_time_per_frame;
        println!(
            "REAL obs-virtualcam-module64.dll reported: {}x{}, AvgTimePerFrame={} (expected 960x540, 166666)",
            bw, bh, avg_time
        );

        CoTaskMemFree(Some(mt.pbFormat as *const _));
        CoTaskMemFree(Some(pmt as *const _));

        assert_eq!(bw, 960, "OBS Virtual Camera DLL did not read our cx=960!");
        assert_eq!(bh, 540, "OBS Virtual Camera DLL did not read our cy=540!");
        assert_eq!(avg_time, 166_666, "OBS Virtual Camera DLL did not read our 60Hz interval!");

        drop(stream_cfg);
        drop(pin);
        drop(enum_pins);
        drop(filter);
        CoUninitialize();
    }
    drop(vcam);
}

#[test]
fn verify_preview_toggle_and_nv12_to_bgra() {
    let w = 64usize;
    let h = 64usize;
    // Neutral mid-gray Y=128, U=128, V=128 -> B=128, G=128, R=128, A=255
    let nv12 = vec![128u8; w * h * 3 / 2];
    let mut bgra = Vec::new();
    nv12_to_bgra(&nv12, w, h, &mut bgra);
    assert_eq!(bgra.len(), w * h * 4);
    assert_eq!(&bgra[0..4], &[128, 128, 128, 255]);

    // Test PreviewHandle spawn (hidden -> toggle on -> push frame -> toggle off -> shutdown)
    let mirror = Arc::new(AtomicBool::new(false));
    let pv = PreviewHandle::spawn(false, mirror);
    assert!(!pv.is_visible());
    // Push while hidden should be a no-op
    pv.push_nv12(&nv12, w as u32, h as u32);

    assert!(pv.toggle());
    assert!(pv.is_visible());
    pv.push_nv12(&nv12, w as u32, h as u32);
    pv.set_title("LanCam Unit Test".into());
    std::thread::sleep(std::time::Duration::from_millis(50));

    assert!(!pv.toggle());
    assert!(!pv.is_visible());
    pv.shutdown();
}

#[test]
fn verify_multi_nic_lan_discovery_and_tray_icons() {
    // 1. Verify programmatic tray icons build cleanly for all 3 states
    for st in [TrayStatus::Live, TrayStatus::Waiting, TrayStatus::Paused] {
        let icon = create_camera_icon(st);
        assert!(!icon.is_invalid(), "tray icon should be valid for {st:?}");
        unsafe {
            let _ = DestroyIcon(icon);
        }
    }

    // 2. Verify IPv4 interface enumeration prefers RFC1918 LAN IP
    let ifaces = enumerate_ipv4_interfaces();
    println!("Detected IPv4 interfaces: {ifaces:?}");
    assert!(!ifaces.is_empty(), "should detect at least one IPv4 interface");
    let best = best_lan_ipv4().expect("best_lan_ipv4");
    println!("Best LAN IPv4: {best}");

    // 3. Verify live UDP beacon + multi-interface discovery finds our responder on an isolated test port!
    let stop = Arc::new(AtomicBool::new(false));
    spawn_host_beacon_and_responder_on(28999, 28955, stop.clone()).expect("spawn beacon/responder");
    let found = discover_host_multi_iface_on(28955, Duration::from_secs(3), &stop)
        .expect("discover_host_multi_iface should find local host responder");
    println!("Auto-discovered host: {found:?}");
    assert_eq!(found.addr.port(), 28999);
    assert!(!found.hostname.is_empty());
    stop.store(true, Ordering::SeqCst);
}
