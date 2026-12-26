// Derived from herdr src/client/hc_native_clipboard/windows/jpeg.rs (Apache-2.0).
//! JPEG, DIB, and general image normalization into bounded PNG payloads.

use std::io::{Cursor, Write};

use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder, ImageFormat, Limits};

use super::{
    DecodeFailure, MAX_CLIPBOARD_IMAGE_BYTES, MAX_DECODED_BYTES, MAX_DIB_BYTES, MAX_DIMENSION,
    MAX_PIXELS,
};

fn check_dimensions(width: u32, height: u32) -> Result<(), DecodeFailure> {
    if width == 0 || height == 0 {
        return Err(DecodeFailure::Invalid);
    }
    if width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || width as usize * height as usize > MAX_PIXELS
    {
        return Err(DecodeFailure::TooLarge);
    }
    Ok(())
}

pub(super) fn jpeg_to_png(bytes: &[u8]) -> Result<Vec<u8>, DecodeFailure> {
    let (_width, _height, end) = jpeg_bounds(bytes)?;
    normalize_with_format(&bytes[..end], ImageFormat::Jpeg)
}

/// Validates JPEG marker framing, baseline/progressive 8-bit SOF dimensions,
/// scan presence, and trailing EOI before passing bytes to the decoder.
fn jpeg_bounds(bytes: &[u8]) -> Result<(u32, u32, usize), DecodeFailure> {
    if !bytes.starts_with(b"\xff\xd8") {
        return Err(DecodeFailure::Invalid);
    }
    let mut input = &bytes[2..];
    let mut size = None;
    let mut in_scan = false;
    let mut saw_scan = false;
    loop {
        if in_scan {
            let offset = input
                .iter()
                .position(|&byte| byte == 0xff)
                .ok_or(DecodeFailure::Invalid)?;
            input = &input[offset..];
        }
        if input.first() != Some(&0xff) {
            return Err(DecodeFailure::Invalid);
        }
        let mut prefix = input
            .iter()
            .position(|&byte| byte != 0xff)
            .ok_or(DecodeFailure::Invalid)?;
        let marker = input[prefix];
        prefix += 1;
        input = &input[prefix..];
        if in_scan && matches!(marker, 0x00 | 0xd0..=0xd7) {
            continue;
        }
        in_scan = false;
        if marker == 0xd9 && saw_scan {
            let (width, height) = size.ok_or(DecodeFailure::Invalid)?;
            return Ok((width, height, bytes.len() - input.len()));
        }
        if !matches!(
            marker,
            0xc0 | 0xc2 | 0xc4 | 0xda | 0xdb | 0xdd | 0xe0..=0xef | 0xfe
        ) {
            return Err(DecodeFailure::Invalid);
        }
        let [hi, lo, ..] = input else {
            return Err(DecodeFailure::Invalid);
        };
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        let segment = input.get(2..len).ok_or(DecodeFailure::Invalid)?;
        input = &input[len..];
        match marker {
            0xc0 | 0xc2 => {
                let [8, h1, h2, w1, w2, channels, ..] = segment else {
                    return Err(DecodeFailure::Invalid);
                };
                if size.is_some()
                    || !matches!(channels, 1 | 3 | 4)
                    || segment.len() != 6 + usize::from(*channels) * 3
                {
                    return Err(DecodeFailure::Invalid);
                }
                let width = u32::from(u16::from_be_bytes([*w1, *w2]));
                let height = u32::from(u16::from_be_bytes([*h1, *h2]));
                check_dimensions(width, height)?;
                size = Some((width, height));
            }
            0xda if size.is_some() => {
                saw_scan = true;
                in_scan = true;
            }
            0xda => return Err(DecodeFailure::Invalid),
            _ => (),
        }
    }
}

pub(super) fn normalize_with_format(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<Vec<u8>, DecodeFailure> {
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODED_BYTES as u64);
    reader.limits(limits);
    let img = reader.decode().map_err(|_| DecodeFailure::Invalid)?;
    let (width, height) = (img.width(), img.height());
    check_dimensions(width, height)?;
    let has_alpha = img.color().has_alpha();
    let (color, data) = if has_alpha {
        (ColorType::Rgba8, img.into_rgba8().into_raw())
    } else {
        (ColorType::Rgb8, img.into_rgb8().into_raw())
    };
    encode_png(width, height, color, &data)
}

pub(super) fn dib_to_png(bytes: &[u8]) -> Result<Vec<u8>, DecodeFailure> {
    let read_u16 = |i: usize| -> Result<u16, DecodeFailure> {
        let s: [u8; 2] = bytes
            .get(i..i + 2)
            .and_then(|v| v.try_into().ok())
            .ok_or(DecodeFailure::Invalid)?;
        Ok(u16::from_le_bytes(s))
    };
    let read_u32 = |i: usize| -> Result<u32, DecodeFailure> {
        let s: [u8; 4] = bytes
            .get(i..i + 4)
            .and_then(|v| v.try_into().ok())
            .ok_or(DecodeFailure::Invalid)?;
        Ok(u32::from_le_bytes(s))
    };
    let read_i32 = |i: usize| -> Result<i32, DecodeFailure> {
        let s: [u8; 4] = bytes
            .get(i..i + 4)
            .and_then(|v| v.try_into().ok())
            .ok_or(DecodeFailure::Invalid)?;
        Ok(i32::from_le_bytes(s))
    };
    if bytes.len() > MAX_DIB_BYTES {
        return Err(DecodeFailure::TooLarge);
    }
    let header = read_u32(0)? as usize;
    if !matches!(header, 40 | 52 | 56 | 108 | 124) || bytes.len() < header {
        return Err(DecodeFailure::Invalid);
    }
    let width = u32::try_from(read_i32(4)?).map_err(|_| DecodeFailure::Invalid)?;
    let signed_height = read_i32(8)?;
    let height = signed_height.unsigned_abs();
    if read_u16(12)? != 1 || read_u32(32)? != 0 {
        return Err(DecodeFailure::Invalid);
    }
    if header == 124 && (read_u32(112)? != 0 || read_u32(116)? != 0) {
        return Err(DecodeFailure::Invalid);
    }
    let mut offset = header;
    let mut alpha = false;
    let bpp = match (read_u16(14)?, read_u32(16)?) {
        (24, 0) => 3,
        (32, 0) => 4,
        (32, 3) => {
            if [read_u32(40)?, read_u32(44)?, read_u32(48)?] != [0xff0000, 0x00ff00, 0x0000ff] {
                return Err(DecodeFailure::Invalid);
            }
            if header == 40 {
                offset += 12;
            } else if header >= 56 {
                match read_u32(52)? {
                    0 => (),
                    0xff000000 => alpha = true,
                    _ => return Err(DecodeFailure::Invalid),
                }
            }
            4
        }
        _ => return Err(DecodeFailure::Invalid),
    };
    check_dimensions(width, height)?;
    let stride = (width as usize * bpp).next_multiple_of(4);
    let len = stride * height as usize;
    let declared = read_u32(20)? as usize;
    if declared != 0 && declared != len {
        return Err(DecodeFailure::Invalid);
    }
    let end = offset.checked_add(len).ok_or(DecodeFailure::Invalid)?;
    let pixels = bytes.get(offset..end).ok_or(DecodeFailure::Invalid)?;
    let top_down = signed_height < 0;
    let channels = if alpha { 4 } else { 3 };
    let mut out = Vec::with_capacity(width as usize * height as usize * channels);
    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let start = src_y * stride;
        let row_end = start + width as usize * bpp;
        for bgr in pixels[start..row_end].chunks_exact(bpp) {
            out.extend_from_slice(&[bgr[2], bgr[1], bgr[0]]);
            if alpha {
                out.push(bgr[3]);
            }
        }
    }
    encode_png(
        width,
        height,
        if alpha {
            ColorType::Rgba8
        } else {
            ColorType::Rgb8
        },
        &out,
    )
}

fn encode_png(
    width: u32,
    height: u32,
    color: ColorType,
    pixels: &[u8],
) -> Result<Vec<u8>, DecodeFailure> {
    let mut out = CappedPng::default();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(pixels, width, height, color.into())
        .map_err(|_| {
            if out.overflow {
                DecodeFailure::TooLarge
            } else {
                DecodeFailure::Invalid
            }
        })?;
    if out.overflow {
        Err(DecodeFailure::TooLarge)
    } else {
        Ok(out.bytes)
    }
}

#[derive(Default)]
struct CappedPng {
    bytes: Vec<u8>,
    overflow: bool,
}

impl Write for CappedPng {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.overflow || data.len() > MAX_CLIPBOARD_IMAGE_BYTES - self.bytes.len() {
            self.overflow = true;
            return Err(std::io::Error::other("clipboard PNG exceeds upload limit"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_bounds_validates_framing_and_eoi() {
        let minimal = [
            0xff, 0xd8, // SOI
            0xff, 0xc0, 0x00, 0x0b, 8, 0x00, 0x01, 0x00, 0x02, 1, 1, 0x11, 0, // SOF0 2x1
            0xff, 0xda, 0x00, 0x08, 1, 1, 0, 0, 0x3f, 0, // SOS
            0x00, 0xff, 0xd9, // data + EOI
            0xaa, // trailing byte excluded
        ];
        assert_eq!(jpeg_bounds(&minimal).ok(), Some((2, 1, minimal.len() - 1)));
        assert!(jpeg_bounds(&minimal[..minimal.len() - 2]).is_err());
        assert!(jpeg_bounds(b"not-a-jpeg").is_err());
    }
}
