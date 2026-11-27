//! Direct zero-OBS writer to OBS Virtual Camera's shared-memory ring buffer (`OBSVirtualCamVideo`).
//! Matches `obsproject/obs-studio/plugins/win-dshow/shared-memory-queue.c` byte-for-byte.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{fence, Ordering};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

const VIDEO_NAME: &str = "OBSVirtualCamVideo";
const FRAME_HEADER_SIZE: usize = 32;

const SHARED_QUEUE_STATE_STARTING: u32 = 1;
const SHARED_QUEUE_STATE_READY: u32 = 2;
const SHARED_QUEUE_STATE_STOPPING: u32 = 3;

#[repr(C)]
struct QueueHeader {
    write_idx: u32,
    read_idx: u32,
    state: u32,
    offsets: [u32; 3],
    queue_type: u32,
    cx: u32,
    cy: u32,
    // 4-byte implicit padding on 64-bit matches MSVC C struct layout for u64 alignment
    interval: u64,
    reserved: [u32; 8],
}

const fn align_size(size: usize, align: usize) -> usize {
    (size + (align - 1)) & !(align - 1)
}

fn wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub struct ObsVirtualCam {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    header: *mut QueueHeader,
    ts: [*mut u64; 3],
    frame: [*mut u8; 3],
    cx: u32,
    cy: u32,
    interval: u64,
}

unsafe impl Send for ObsVirtualCam {}

impl ObsVirtualCam {
    /// Create the `OBSVirtualCamVideo` shared memory queue for the given resolution and FPS.
    /// `poll_fps` controls how frequently `obs-virtualcam-module64.dll` polls shared memory
    /// (setting 60 even for 30fps input halves DirectShow polling latency!).
    pub fn create(cx: u32, cy: u32, poll_fps: u32) -> io::Result<Self> {
        // Verify struct size matches C `sizeof(struct queue_header) == 80`
        debug_assert_eq!(std::mem::size_of::<QueueHeader>(), 80);

        let poll_fps = poll_fps.clamp(15, 120) as u64;
        let interval: u64 = 10_000_000 / poll_fps;
        let frame_size = (cx as usize) * (cy as usize) * 3 / 2;

        let mut size = align_size(std::mem::size_of::<QueueHeader>(), 32);
        let mut offsets = [0u32; 3];
        for off in &mut offsets {
            *off = size as u32;
            size = align_size(size + frame_size + FRAME_HEADER_SIZE, 32);
        }

        let name_w = wide_null(VIDEO_NAME);

        unsafe {
            // Check if OBS Studio or another instance already holds the virtual camera queue
            if let Ok(existing) = OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(name_w.as_ptr())) {
                if !existing.is_invalid() {
                    let _ = CloseHandle(existing);
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "OBSVirtualCamVideo 已被占用（请先关闭 OBS 里的虚拟摄像机或其它 lancam-rx 实例）",
                    ));
                }
            }

            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size as u32,
                PCWSTR(name_w.as_ptr()),
            )
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("CreateFileMappingW failed: {e}")))?;

            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, 0);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return Err(io::Error::last_os_error());
            }

            let base = view.Value as *mut u8;
            let header = base as *mut QueueHeader;
            ptr::write_bytes(header, 0, 1);

            (*header).state = SHARED_QUEUE_STATE_STARTING;
            (*header).cx = cx;
            (*header).cy = cy;
            (*header).interval = interval;
            (*header).offsets = offsets;

            let mut ts = [ptr::null_mut(); 3];
            let mut frame = [ptr::null_mut(); 3];
            for i in 0..3 {
                let off = offsets[i] as usize;
                ts[i] = base.add(off) as *mut u64;
                frame[i] = base.add(off + FRAME_HEADER_SIZE);
            }

            // Initialize first black NV12 frame so apps see READY immediately
            let y_len = (cx as usize) * (cy as usize);
            let uv_len = y_len / 2;
            ptr::write_bytes(frame[0], 16, y_len);
            ptr::write_bytes(frame[0].add(y_len), 128, uv_len);
            ptr::write_volatile(ts[0], 0);
            fence(Ordering::Release);
            ptr::write_volatile(&mut (*header).write_idx, 0);
            ptr::write_volatile(&mut (*header).read_idx, 0);
            ptr::write_volatile(&mut (*header).state, SHARED_QUEUE_STATE_READY);

            Ok(Self {
                handle,
                view,
                header,
                ts,
                frame,
                cx,
                cy,
                interval,
            })
        }
    }

    pub fn width(&self) -> u32 {
        self.cx
    }

    pub fn height(&self) -> u32 {
        self.cy
    }

    pub fn interval(&self) -> u64 {
        self.interval
    }

    pub fn nv12_size(&self) -> usize {
        (self.cx as usize) * (self.cy as usize) * 3 / 2
    }

    /// Write a tightly-packed NV12 frame directly into the next ring buffer slot and publish atomically.
    #[inline]
    pub fn write_nv12(&mut self, nv12: &[u8], timestamp_100ns: u64) {
        let expected = self.nv12_size();
        debug_assert_eq!(nv12.len(), expected);
        unsafe {
            let qh = self.header;
            let inc = ptr::read_volatile(&(*qh).write_idx).wrapping_add(1);
            ptr::write_volatile(&mut (*qh).write_idx, inc);
            let idx = (inc as usize) % 3;

            ptr::write_volatile(self.ts[idx], timestamp_100ns);
            ptr::copy_nonoverlapping(nv12.as_ptr(), self.frame[idx], expected);

            fence(Ordering::Release);
            ptr::write_volatile(&mut (*qh).read_idx, inc);
            ptr::write_volatile(&mut (*qh).state, SHARED_QUEUE_STATE_READY);
        }
    }

    /// Zero-copy write via closure: fills the shared memory NV12 slot directly in place!
    #[inline]
    pub fn write_nv12_in_place<F>(&mut self, timestamp_100ns: u64, fill: F)
    where
        F: FnOnce(&mut [u8]),
    {
        let expected = self.nv12_size();
        unsafe {
            let qh = self.header;
            let inc = ptr::read_volatile(&(*qh).write_idx).wrapping_add(1);
            ptr::write_volatile(&mut (*qh).write_idx, inc);
            let idx = (inc as usize) % 3;

            ptr::write_volatile(self.ts[idx], timestamp_100ns);
            let dst = std::slice::from_raw_parts_mut(self.frame[idx], expected);
            fill(dst);

            fence(Ordering::Release);
            ptr::write_volatile(&mut (*qh).read_idx, inc);
            ptr::write_volatile(&mut (*qh).state, SHARED_QUEUE_STATE_READY);
        }
    }

    /// Borrow the most recently written NV12 slot (valid until the next write call on `&mut self`).
    #[inline]
    pub fn latest_nv12(&self) -> &[u8] {
        let expected = self.nv12_size();
        unsafe {
            let cur_inc = ptr::read_volatile(&(*self.header).read_idx);
            let idx = (cur_inc as usize) % 3;
            std::slice::from_raw_parts(self.frame[idx], expected)
        }
    }

    /// Re-publish the most recent frame to prevent OBS VCamFilter's `dup_counter == 10` timeout
    /// during brief sender hiccups or lower-fps sources.
    pub fn keepalive_repeat_last(&mut self, timestamp_100ns: u64) {
        let expected = self.nv12_size();
        unsafe {
            let qh = self.header;
            let cur_inc = ptr::read_volatile(&(*qh).read_idx);
            let cur_idx = (cur_inc as usize) % 3;
            let next_inc = cur_inc.wrapping_add(1);
            let next_idx = (next_inc as usize) % 3;

            ptr::write_volatile(&mut (*qh).write_idx, next_inc);
            ptr::write_volatile(self.ts[next_idx], timestamp_100ns);
            ptr::copy_nonoverlapping(self.frame[cur_idx], self.frame[next_idx], expected);

            fence(Ordering::Release);
            ptr::write_volatile(&mut (*qh).read_idx, next_inc);
            ptr::write_volatile(&mut (*qh).state, SHARED_QUEUE_STATE_READY);
        }
    }
}

impl Drop for ObsVirtualCam {
    fn drop(&mut self) {
        unsafe {
            if !self.header.is_null() {
                ptr::write_volatile(&mut (*self.header).state, SHARED_QUEUE_STATE_STOPPING);
                fence(Ordering::SeqCst);
            }
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}
