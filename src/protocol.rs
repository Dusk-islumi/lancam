use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: u16 = 28901;
pub const DISCOVERY_PORT: u16 = 28900;

pub const FRAME_MAGIC: [u8; 4] = *b"LCAM";
pub const ACK_MAGIC: [u8; 4] = *b"LACK";
pub const DISCOVER_REQ: &[u8] = b"LANCAM_DISCOVER_V1";
pub const DISCOVER_RESP_PREFIX: &[u8] = b"LANCAM_HERE_V1:";

pub const HEADER_SIZE: usize = 32;
pub const ACK_SIZE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PixelFormat {
    Nv12 = 1,
    Yuy2 = 2,
    Mjpeg = 3,
}

impl PixelFormat {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Nv12),
            2 => Some(Self::Yuy2),
            3 => Some(Self::Mjpeg),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12(RAW)",
            Self::Yuy2 => "YUY2(RAW)",
            Self::Mjpeg => "MJPEG",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FrameHeader {
    pub format: PixelFormat,
    pub flags: u8,
    pub fps_hint: u16,
    pub width: u32,
    pub height: u32,
    pub seq: u32,
    pub payload_len: u32,
    pub capture_us: u64,
}

impl FrameHeader {
    pub fn to_bytes(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(&FRAME_MAGIC);
        buf[4] = self.format as u8;
        buf[5] = self.flags;
        buf[6..8].copy_from_slice(&self.fps_hint.to_le_bytes());
        buf[8..12].copy_from_slice(&self.width.to_le_bytes());
        buf[12..16].copy_from_slice(&self.height.to_le_bytes());
        buf[16..20].copy_from_slice(&self.seq.to_le_bytes());
        buf[20..24].copy_from_slice(&self.payload_len.to_le_bytes());
        buf[24..32].copy_from_slice(&self.capture_us.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8; HEADER_SIZE]) -> io::Result<Self> {
        if buf[0..4] != FRAME_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid frame magic",
            ));
        }
        let format = PixelFormat::from_u8(buf[4]).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "unknown pixel format")
        })?;
        let flags = buf[5];
        let fps_hint = u16::from_le_bytes([buf[6], buf[7]]);
        let width = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let height = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        let seq = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let payload_len = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let capture_us = u64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
        ]);
        // Sanity check bounds (max 32 MB per frame)
        if width == 0 || height == 0 || width > 7680 || height > 4320 || payload_len > 32 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame dimensions or payload out of bounds",
            ));
        }
        Ok(Self {
            format,
            flags,
            fps_hint,
            width,
            height,
            seq,
            payload_len,
            capture_us,
        })
    }
}

pub fn write_ack(stream: &mut TcpStream, seq: u32, capture_us: u64) -> io::Result<()> {
    let mut buf = [0u8; ACK_SIZE];
    buf[0..4].copy_from_slice(&ACK_MAGIC);
    buf[4..8].copy_from_slice(&seq.to_le_bytes());
    buf[8..16].copy_from_slice(&capture_us.to_le_bytes());
    stream.write_all(&buf)
}

pub fn read_ack(stream: &mut TcpStream) -> io::Result<(u32, u64)> {
    let mut buf = [0u8; ACK_SIZE];
    stream.read_exact(&mut buf)?;
    if buf[0..4] != ACK_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad ack magic"));
    }
    let seq = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let capture_us = u64::from_le_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);
    Ok((seq, capture_us))
}

/// Tune TCP socket for minimum latency (disable Nagle, keep buffers bounded).
pub fn tune_tcp_low_latency(stream: &TcpStream, send_buf: usize, recv_buf: usize) {
    let _ = stream.set_nodelay(true);
    let sock_ref = socket2::SockRef::from(stream);
    let _ = sock_ref.set_send_buffer_size(send_buf);
    let _ = sock_ref.set_recv_buffer_size(recv_buf);
    let _ = sock_ref.set_keepalive(true);
}

/// Spawn UDP discovery responder on the receiver (desktop) side.
pub fn spawn_discovery_responder(tcp_port: u16) -> io::Result<()> {
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DISCOVERY_PORT))?;
    sock.set_broadcast(true)?;
    std::thread::Builder::new()
        .name("lancam-discover".into())
        .spawn(move || {
            let mut buf = [0u8; 128];
            let resp = format!(
                "{}{}",
                std::str::from_utf8(DISCOVER_RESP_PREFIX).unwrap(),
                tcp_port
            );
            loop {
                if let Ok((n, peer)) = sock.recv_from(&mut buf) {
                    if &buf[..n] == DISCOVER_REQ {
                        let _ = sock.send_to(resp.as_bytes(), peer);
                    }
                }
            }
        })?;
    Ok(())
}

/// Discover receiver on LAN via UDP broadcast.
pub fn discover_receiver(timeout: Duration) -> Option<SocketAddr> {
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).ok()?;
    sock.set_broadcast(true).ok()?;
    sock.set_read_timeout(Some(Duration::from_millis(250))).ok()?;

    let broadcast_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), DISCOVERY_PORT);
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 128];

    while Instant::now() < deadline {
        let _ = sock.send_to(DISCOVER_REQ, broadcast_addr);
        if let Ok((n, peer)) = sock.recv_from(&mut buf) {
            if let Ok(text) = std::str::from_utf8(&buf[..n]) {
                if let Some(port_str) = text.strip_prefix(std::str::from_utf8(DISCOVER_RESP_PREFIX).unwrap()) {
                    if let Ok(port) = port_str.trim().parse::<u16>() {
                        return Some(SocketAddr::new(peer.ip(), port));
                    }
                }
            }
        }
    }
    None
}
