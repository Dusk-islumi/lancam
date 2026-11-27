//! Ultra-fast zero-allocation color conversions for LAN camera bridge.
//! All hot paths avoid floating-point math and write directly into pre-allocated NV12 buffers.

use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

/// Convert tightly packed YUY2 (Y0 U0 Y1 V0, 2 bytes/pixel) directly into NV12 (Y plane + interleaved UV 4:2:0).
pub fn yuy2_to_nv12(yuy2: &[u8], width: usize, height: usize, nv12_out: &mut [u8]) {
    let y_size = width * height;
    debug_assert!(yuy2.len() >= y_size * 2);
    debug_assert!(nv12_out.len() >= y_size * 3 / 2);

    let (y_plane, uv_plane) = nv12_out.split_at_mut(y_size);
    let row_bytes = width * 2;

    for row in (0..height).step_by(2) {
        let src0 = &yuy2[row * row_bytes..(row + 1) * row_bytes];
        let src1 = &yuy2[(row + 1) * row_bytes..(row + 2) * row_bytes];
        let (y0_dst, y1_dst) = y_plane[row * width..(row + 2) * width].split_at_mut(width);
        let uv_dst = &mut uv_plane[(row / 2) * width..(row / 2 + 1) * width];

        let mut x = 0;
        let mut s = 0;
        while x < width {
            y0_dst[x] = src0[s];
            y0_dst[x + 1] = src0[s + 2];
            y1_dst[x] = src1[s];
            y1_dst[x + 1] = src1[s + 2];

            // Average U and V vertically across the 2x2 block
            uv_dst[x] = ((src0[s + 1] as u16 + src1[s + 1] as u16 + 1) >> 1) as u8;
            uv_dst[x + 1] = ((src0[s + 3] as u16 + src1[s + 3] as u16 + 1) >> 1) as u8;

            x += 2;
            s += 4;
        }
    }
}

/// Convert interleaved YCbCr (3 bytes/pixel, output of zune-jpeg ColorSpace::YCbCr) directly into NV12!
/// Zero color-space matrix math: pure integer byte shuffle + 2x2 chroma average.
#[inline]
pub fn ycbcr_interleaved_to_nv12(ycbcr: &[u8], width: usize, height: usize, nv12_out: &mut [u8]) {
    let y_size = width * height;
    debug_assert!(ycbcr.len() >= y_size * 3);
    debug_assert!(nv12_out.len() >= y_size * 3 / 2);

    let (y_plane, uv_plane) = nv12_out.split_at_mut(y_size);
    let row_bytes = width * 3;

    for row in (0..height).step_by(2) {
        let src0 = &ycbcr[row * row_bytes..(row + 1) * row_bytes];
        let src1 = &ycbcr[(row + 1) * row_bytes..(row + 2) * row_bytes];
        let (y0_dst, y1_dst) = y_plane[row * width..(row + 2) * width].split_at_mut(width);
        let uv_dst = &mut uv_plane[(row / 2) * width..(row / 2 + 1) * width];

        let mut x = 0;
        let mut s = 0;
        while x < width {
            // Row 0: pixel x and x+1
            y0_dst[x] = src0[s];
            y0_dst[x + 1] = src0[s + 3];
            // Row 1: pixel x and x+1
            y1_dst[x] = src1[s];
            y1_dst[x + 1] = src1[s + 3];

            // Average Cb and Cr over 2x2 block
            let cb = (src0[s + 1] as u16
                + src0[s + 4] as u16
                + src1[s + 1] as u16
                + src1[s + 4] as u16
                + 2)
                >> 2;
            let cr = (src0[s + 2] as u16
                + src0[s + 5] as u16
                + src1[s + 2] as u16
                + src1[s + 5] as u16
                + 2)
                >> 2;

            uv_dst[x] = cb as u8;
            uv_dst[x + 1] = cr as u8;

            x += 2;
            s += 6;
        }
    }
}

/// Standard ISO/IEC 10918-1 Annex K Huffman table (DHT marker) for hardware MJPEG cameras
/// that omit DHT tables in each frame.
const STANDARD_MJPEG_DHT: &[u8] = &[
    0xFF, 0xC4, 0x01, 0xA2,
    // DC Luminance (class 0, id 0)
    0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
    // DC Chrominance (class 0, id 1)
    0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
    // AC Luminance (class 1, id 0)
    0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, 0x00, 0x00, 0x01,
    0x7D, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61,
    0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1,
    0xF0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27,
    0x28, 0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88,
    0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6,
    0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4,
    0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7,
    0xF8, 0xF9, 0xFA,
    // AC Chrominance (class 1, id 1)
    0x11, 0x00, 0x02, 0x01, 0x02, 0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02,
    0x77, 0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61,
    0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52,
    0xF0, 0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A,
    0x26, 0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47,
    0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67,
    0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86,
    0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4,
    0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2,
    0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9,
    0xDA, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7,
    0xF8, 0xF9, 0xFA,
];

/// Scan JPEG markers up to SOS (0xFFDA). If no DHT (0xFFC4) is found, returns `Some(sos_offset)`
/// so we can inject `STANDARD_MJPEG_DHT` right before SOS (handles DHT-less hardware MJPEG cameras!).
fn find_missing_dht_insert_pos(data: &[u8]) -> Option<usize> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    let mut has_dht = false;
    while i + 1 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        match marker {
            0xC4 => has_dht = true,
            0xDA => {
                // Start of Scan: if we never saw DHT, insert standard DHT right before 0xFF 0xDA
                return if has_dht { None } else { Some(i - 2) };
            }
            0xD8 | 0xD9 | 0x01 | 0xD0..=0xD7 => continue,
            _ => {
                if i + 2 > data.len() {
                    break;
                }
                let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
                if seg_len < 2 || i + seg_len > data.len() {
                    break;
                }
                i += seg_len;
            }
        }
    }
    None
}

/// Decode a JPEG/MJPEG frame straight to NV12 using `zune-jpeg` SIMD YCbCr decoding (skips RGB conversion!).
/// Automatically handles hardware MJPEG frames that omit standard Huffman tables (DHT).
pub fn decode_mjpeg_to_nv12(
    jpeg_bytes: &[u8],
    expected_w: usize,
    expected_h: usize,
    scratch_ycbcr: &mut Vec<u8>,
    nv12_out: &mut [u8],
) -> Result<(), String> {
    let patched_storage: Vec<u8>;
    let input: &[u8] = if let Some(pos) = find_missing_dht_insert_pos(jpeg_bytes) {
        let mut v = Vec::with_capacity(jpeg_bytes.len() + STANDARD_MJPEG_DHT.len());
        v.extend_from_slice(&jpeg_bytes[..pos]);
        v.extend_from_slice(STANDARD_MJPEG_DHT);
        v.extend_from_slice(&jpeg_bytes[pos..]);
        patched_storage = v;
        &patched_storage
    } else {
        jpeg_bytes
    };

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::YCbCr);
    let mut decoder = JpegDecoder::new_with_options(input, options);
    decoder
        .decode_headers()
        .map_err(|e| format!("jpeg header err: {e:?}"))?;

    let (w, h) = decoder
        .dimensions()
        .ok_or_else(|| "jpeg missing dimensions".to_string())?;
    if w != expected_w || h != expected_h {
        return Err(format!(
            "jpeg dimension mismatch: got {w}x{h}, expected {expected_w}x{expected_h}"
        ));
    }

    let required = decoder
        .output_buffer_size()
        .ok_or_else(|| "jpeg output size unknown".to_string())?;
    if scratch_ycbcr.len() < required {
        scratch_ycbcr.resize(required, 0);
    }

    decoder
        .decode_into(&mut scratch_ycbcr[..required])
        .map_err(|e| format!("jpeg decode err: {e:?}"))?;

    ycbcr_interleaved_to_nv12(&scratch_ycbcr[..required], expected_w, expected_h, nv12_out);
    Ok(())
}

/// Convert NV12 to tightly packed interleaved YCbCr (3 bytes/pixel) for fast zero-matrix JPEG encoding.
pub fn nv12_to_ycbcr_interleaved(nv12: &[u8], width: usize, height: usize, out: &mut Vec<u8>) {
    let y_size = width * height;
    let needed = y_size * 3;
    if out.len() != needed {
        out.resize(needed, 0);
    }
    let (y_plane, uv_plane) = nv12.split_at(y_size);
    let row_out = width * 3;

    for row in (0..height).step_by(2) {
        let y0 = &y_plane[row * width..(row + 1) * width];
        let y1 = &y_plane[(row + 1) * width..(row + 2) * width];
        let uv = &uv_plane[(row / 2) * width..(row / 2 + 1) * width];

        let (top_part, bot_part) = out[row * row_out..(row + 2) * row_out].split_at_mut(row_out);

        let mut x = 0;
        let mut d = 0;
        while x < width {
            let cb = uv[x];
            let cr = uv[x + 1];

            top_part[d] = y0[x];
            top_part[d + 1] = cb;
            top_part[d + 2] = cr;
            top_part[d + 3] = y0[x + 1];
            top_part[d + 4] = cb;
            top_part[d + 5] = cr;

            bot_part[d] = y1[x];
            bot_part[d + 1] = cb;
            bot_part[d + 2] = cr;
            bot_part[d + 3] = y1[x + 1];
            bot_part[d + 4] = cb;
            bot_part[d + 5] = cr;

            x += 2;
            d += 6;
        }
    }
}

/// Convert YUY2 directly to interleaved YCbCr (3 bytes/pixel) for fast zero-matrix JPEG encoding.
pub fn yuy2_to_ycbcr_interleaved(yuy2: &[u8], width: usize, height: usize, out: &mut Vec<u8>) {
    let needed = width * height * 3;
    if out.len() != needed {
        out.resize(needed, 0);
    }
    let mut s = 0;
    let mut d = 0;
    let total_pairs = (width * height) / 2;
    for _ in 0..total_pairs {
        let y0 = yuy2[s];
        let cb = yuy2[s + 1];
        let y1 = yuy2[s + 2];
        let cr = yuy2[s + 3];

        out[d] = y0;
        out[d + 1] = cb;
        out[d + 2] = cr;
        out[d + 3] = y1;
        out[d + 4] = cb;
        out[d + 5] = cr;

        s += 4;
        d += 6;
    }
}

/// Encode interleaved YCbCr into JPEG bytes using `jpeg-encoder` (pure Rust, fast on ARM64).
pub fn encode_ycbcr_to_jpeg(
    ycbcr: &[u8],
    width: u16,
    height: u16,
    quality: u8,
    out_buf: &mut Vec<u8>,
) -> Result<(), String> {
    out_buf.clear();
    let mut encoder = jpeg_encoder::Encoder::new(&mut *out_buf, quality);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
    encoder
        .encode(ycbcr, width, height, jpeg_encoder::ColorType::Ycbcr)
        .map_err(|e| format!("jpeg encode err: {e:?}"))
}

/// Horizontal mirror of NV12 in place (optional `--mirror` flag).
pub fn mirror_nv12_in_place(nv12: &mut [u8], width: usize, height: usize) {
    let y_size = width * height;
    let (y_plane, uv_plane) = nv12.split_at_mut(y_size);

    for row in 0..height {
        let line = &mut y_plane[row * width..(row + 1) * width];
        line.reverse();
    }

    let uv_pairs = width / 2;
    for row in 0..(height / 2) {
        let line = &mut uv_plane[row * width..(row + 1) * width];
        for p in 0..(uv_pairs / 2) {
            let l = p * 2;
            let r = (uv_pairs - 1 - p) * 2;
            line.swap(l, r);
            line.swap(l + 1, r + 1);
        }
    }
}

/// Fast integer NV12 -> BGRA (32-bit top-down DIB for Win32 StretchDIBits preview).
/// Only called when the preview window is currently open/visible.
pub fn nv12_to_bgra(nv12: &[u8], width: usize, height: usize, bgra_out: &mut Vec<u8>) {
    let y_size = width * height;
    let needed = y_size * 4;
    if bgra_out.len() != needed {
        bgra_out.resize(needed, 255);
    }
    let (y_plane, uv_plane) = nv12.split_at(y_size);

    for row in 0..height {
        let y_row = &y_plane[row * width..(row + 1) * width];
        let uv_row = &uv_plane[(row >> 1) * width..((row >> 1) + 1) * width];
        let dst_row = &mut bgra_out[row * width * 4..(row + 1) * width * 4];

        let mut x = 0;
        let mut d = 0;
        while x < width {
            let u = uv_row[x] as i32 - 128;
            let v = uv_row[x + 1] as i32 - 128;

            // Fixed-point BT.601 full/video balanced coefficients (shift >> 8)
            let r_uv = (359 * v) >> 8;
            let g_uv = (-88 * u - 183 * v) >> 8;
            let b_uv = (454 * u) >> 8;

            // Pixel x
            let y0 = y_row[x] as i32;
            dst_row[d] = (y0 + b_uv).clamp(0, 255) as u8;
            dst_row[d + 1] = (y0 + g_uv).clamp(0, 255) as u8;
            dst_row[d + 2] = (y0 + r_uv).clamp(0, 255) as u8;
            dst_row[d + 3] = 255;

            // Pixel x + 1
            let y1 = y_row[x + 1] as i32;
            dst_row[d + 4] = (y1 + b_uv).clamp(0, 255) as u8;
            dst_row[d + 5] = (y1 + g_uv).clamp(0, 255) as u8;
            dst_row[d + 6] = (y1 + r_uv).clamp(0, 255) as u8;
            dst_row[d + 7] = 255;

            x += 2;
            d += 8;
        }
    }
}
