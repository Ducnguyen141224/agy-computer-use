use crate::error::{AgyError, AgyResult};
use crate::text_fold::js_math_round;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};

const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

fn crc32(buf: &[u8]) -> u32 {
    let mut c: u32 = 0xFFFF_FFFF;
    for &b in buf {
        let mut idx = (c ^ (b as u32)) & 0xFF;
        for _ in 0..8 {
            idx = if (idx & 1) != 0 {
                0xEDB8_8320 ^ (idx >> 1)
            } else {
                idx >> 1
            };
        }
        c = idx ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn make_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let body_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32(&out[body_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

#[inline]
fn paeth(a: i32, b: i32, c: i32) -> i32 {
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn font_5x7(digit: char) -> Option<[&'static [u8; 5]; 7]> {
    match digit {
        '0' => Some([
            b"01110", b"10001", b"10011", b"10101", b"11001", b"10001", b"01110",
        ]),
        '1' => Some([
            b"00100", b"01100", b"00100", b"00100", b"00100", b"00100", b"01110",
        ]),
        '2' => Some([
            b"01110", b"10001", b"00001", b"00110", b"01000", b"10000", b"11111",
        ]),
        '3' => Some([
            b"11110", b"00001", b"00001", b"01110", b"00001", b"00001", b"11110",
        ]),
        '4' => Some([
            b"00010", b"00110", b"01010", b"10010", b"11111", b"00010", b"00010",
        ]),
        '5' => Some([
            b"11111", b"10000", b"11110", b"00001", b"00001", b"10001", b"01110",
        ]),
        '6' => Some([
            b"01110", b"10000", b"10000", b"11110", b"10001", b"10001", b"01110",
        ]),
        '7' => Some([
            b"11111", b"00001", b"00010", b"00100", b"01000", b"01000", b"01000",
        ]),
        '8' => Some([
            b"01110", b"10001", b"10001", b"01110", b"10001", b"10001", b"01110",
        ]),
        '9' => Some([
            b"01110", b"10001", b"10001", b"01111", b"00001", b"00001", b"01110",
        ]),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PngImage {
    pub width: u32,
    pub height: u32,
    pub color_type: u8,
    pub bpp: usize,
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FittedPng {
    pub image: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SomBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SomMark {
    pub mark: u32,
    pub bounds: SomBounds,
}

pub fn decode_png(buffer: &[u8]) -> AgyResult<PngImage> {
    if buffer.len() < 24 || buffer[..8] != PNG_SIG {
        return Err(AgyError::invalid_argument("Invalid PNG header."));
    }
    let mut offset = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut color_type = 0u8;
    let mut saw_ihdr = false;
    let mut idat_concat = Vec::new();

    while offset + 8 <= buffer.len() {
        let length = u32::from_be_bytes([
            buffer[offset],
            buffer[offset + 1],
            buffer[offset + 2],
            buffer[offset + 3],
        ]) as usize;
        let chunk_type = &buffer[offset + 4..offset + 8];
        let start = offset + 8;
        let end = start.saturating_add(length);
        if end + 4 > buffer.len() {
            return Err(AgyError::invalid_argument("Truncated PNG chunk."));
        }
        if chunk_type == b"IHDR" {
            if length < 13 {
                return Err(AgyError::invalid_argument("Truncated PNG chunk."));
            }
            width = u32::from_be_bytes([
                buffer[start],
                buffer[start + 1],
                buffer[start + 2],
                buffer[start + 3],
            ]);
            height = u32::from_be_bytes([
                buffer[start + 4],
                buffer[start + 5],
                buffer[start + 6],
                buffer[start + 7],
            ]);
            let bit_depth = buffer[start + 8];
            color_type = buffer[start + 9];
            let interlace = buffer[start + 12];
            if bit_depth != 8 || (color_type != 2 && color_type != 6) || interlace != 0 {
                return Err(AgyError::invalid_argument(
                    "Unsupported PNG encoding for Set-of-Marks annotation.",
                ));
            }
            saw_ihdr = true;
        } else if chunk_type == b"IDAT" {
            idat_concat.extend_from_slice(&buffer[start..end]);
        } else if chunk_type == b"IEND" {
            break;
        }
        offset = end + 4;
    }

    if !saw_ihdr || width == 0 || height == 0 {
        return Err(AgyError::invalid_argument("Invalid PNG header."));
    }

    let bpp = if color_type == 6 { 4usize } else { 3usize };
    let stride = (width as usize) * bpp;
    let expected_raw = (height as usize) * (stride + 1);

    let mut decoder = ZlibDecoder::new(&idat_concat[..]);
    let mut raw = Vec::with_capacity(expected_raw);
    decoder
        .read_to_end(&mut raw)
        .map_err(|e| AgyError::invalid_argument(format!("Invalid PNG zlib stream: {e}")))?;
    if raw.len() < expected_raw {
        return Err(AgyError::invalid_argument("Truncated PNG pixel data."));
    }

    let mut pixels = vec![0u8; (height as usize) * stride];
    let mut src = 0usize;
    for y in 0..(height as usize) {
        let filter = raw[src];
        src += 1;
        let row_start = y * stride;
        for x in 0..stride {
            let byte = raw[src] as i32;
            src += 1;
            let a = if x >= bpp {
                pixels[row_start + x - bpp] as i32
            } else {
                0
            };
            let b = if y > 0 {
                pixels[row_start - stride + x] as i32
            } else {
                0
            };
            let c = if x >= bpp && y > 0 {
                pixels[row_start - stride + x - bpp] as i32
            } else {
                0
            };
            let val = match filter {
                1 => (byte + a) & 0xFF,
                2 => (byte + b) & 0xFF,
                3 => (byte + ((a + b) >> 1)) & 0xFF,
                4 => (byte + paeth(a, b, c)) & 0xFF,
                _ => byte & 0xFF,
            };
            pixels[row_start + x] = val as u8;
        }
    }

    Ok(PngImage {
        width,
        height,
        color_type,
        bpp,
        pixels,
    })
}

pub fn encode_png(image: &PngImage) -> AgyResult<Vec<u8>> {
    let stride = (image.width as usize) * image.bpp;
    let mut raw = Vec::with_capacity((image.height as usize) * (stride + 1));
    for y in 0..(image.height as usize) {
        raw.push(0); // Filter None
        let row_start = y * stride;
        raw.extend_from_slice(&image.pixels[row_start..row_start + stride]);
    }

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&image.width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&image.height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = image.color_type;

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(3));
    encoder
        .write_all(&raw)
        .map_err(|e| AgyError::new("INTERNAL_ERROR", format!("PNG zlib encode failed: {e}")))?;
    let compressed = encoder
        .finish()
        .map_err(|e| AgyError::new("INTERNAL_ERROR", format!("PNG zlib finish failed: {e}")))?;

    let mut out = Vec::with_capacity(8 + 25 + 12 + compressed.len() + 12);
    out.extend_from_slice(&PNG_SIG);
    out.extend_from_slice(&make_chunk(b"IHDR", &ihdr));
    out.extend_from_slice(&make_chunk(b"IDAT", &compressed));
    out.extend_from_slice(&make_chunk(b"IEND", &[]));
    Ok(out)
}

/// Nearest-neighbor fit within `maximum` (default 1600px), ported 1-to-1 from `src/som-png.mjs` `fitPng`.
/// Returns the original `png_buffer` unchanged when `max(width, height) <= maximum`.
pub fn fit_png(png_buffer: &[u8], maximum: u32) -> AgyResult<FittedPng> {
    let image = decode_png(png_buffer)?;
    let max_dim = image.width.max(image.height) as f64;
    let ratio = ((maximum as f64) / max_dim).min(1.0);
    if ratio == 1.0 {
        return Ok(FittedPng {
            image: png_buffer.to_vec(),
            width: image.width,
            height: image.height,
        });
    }

    let width = 1u32.max(js_math_round((image.width as f64) * ratio) as u32);
    let height = 1u32.max(js_math_round((image.height as f64) * ratio) as u32);
    let bpp = image.bpp;
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * bpp];

    for y in 0..height {
        let src_y = (image.height - 1).min(((y as f64) / ratio).floor() as u32) as usize;
        for x in 0..width {
            let src_x = (image.width - 1).min(((x as f64) / ratio).floor() as u32) as usize;
            let source = (src_y * (image.width as usize) + src_x) * bpp;
            let dest = ((y as usize) * (width as usize) + (x as usize)) * bpp;
            pixels[dest..dest + bpp].copy_from_slice(&image.pixels[source..source + bpp]);
        }
    }

    let encoded = encode_png(&PngImage {
        width,
        height,
        color_type: image.color_type,
        bpp,
        pixels,
    })?;
    Ok(FittedPng {
        image: encoded,
        width,
        height,
    })
}

#[derive(Debug, Clone, Copy)]
struct PlacedBadge {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Set-of-Marks PNG renderer ported 1-to-1 from `src/som-png.mjs` `annotatePng`:
/// - Pass 1: `#31A8FF` (`49, 168, 255`) 2px outlines
/// - Pass 2: `#085CA7` (`8, 92, 167`) badge fill + `#F7FCFF` (`247, 252, 255`) 1px rim
///   + `#FFFFFF` (`255, 255, 255`) 5x7 2x-scaled bitmap digits with horizontal collision nudging.
pub fn annotate_png(png_buffer: &[u8], marks: &[SomMark]) -> AgyResult<Vec<u8>> {
    if marks.is_empty() {
        return Ok(png_buffer.to_vec());
    }
    let mut img = decode_png(png_buffer)?;
    let width = img.width as i32;
    let height = img.height as i32;
    let bpp = img.bpp;

    let set_px = |pixels: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8| {
        if x < 0 || y < 0 || x >= width || y >= height {
            return;
        }
        let idx = ((y as usize) * (width as usize) + (x as usize)) * bpp;
        pixels[idx] = r;
        pixels[idx + 1] = g;
        pixels[idx + 2] = b;
        if bpp == 4 {
            pixels[idx + 3] = 255;
        }
    };

    let fill_rect = |pixels: &mut [u8], rx: i32, ry: i32, rw: i32, rh: i32, r: u8, g: u8, b: u8| {
        let x0 = 0.max(rx);
        let y0 = 0.max(ry);
        let x1 = width.min(rx + rw);
        let y1 = height.min(ry + rh);
        for y in y0..y1 {
            for x in x0..x1 {
                set_px(pixels, x, y, r, g, b);
            }
        }
    };

    let draw_outline =
        |pixels: &mut [u8], rx: i32, ry: i32, rw: i32, rh: i32, t: i32, r: u8, g: u8, b: u8| {
            fill_rect(pixels, rx, ry, rw, t, r, g, b);
            fill_rect(pixels, rx, ry + rh - t, rw, t, r, g, b);
            fill_rect(pixels, rx, ry, t, rh, r, g, b);
            fill_rect(pixels, rx + rw - t, ry, t, rh, r, g, b);
        };

    let mut prepared: Vec<(i32, i32, i32, String)> = Vec::with_capacity(marks.len());
    for item in marks {
        let b = item.bounds;
        if !b.width.is_finite() || !b.height.is_finite() || b.width < 4.0 || b.height < 4.0 {
            continue;
        }
        let rx = 0.max((width - 4).min(js_math_round(b.x) as i32));
        let ry = 0.max((height - 4).min(js_math_round(b.y) as i32));
        let rw = 4.max((width - rx).min(js_math_round(b.width) as i32));
        let rh = 4.max((height - ry).min(js_math_round(b.height) as i32));
        // Pass 1: #31A8FF 2px outline
        draw_outline(&mut img.pixels, rx, ry, rw, rh, 2, 49, 168, 255);
        prepared.push((rx, ry, rw, item.mark.to_string()));
    }

    // Pass 2: crisp badges on top of outlines with horizontal collision nudging
    let mut placed_badges: Vec<PlacedBadge> = Vec::with_capacity(prepared.len());
    let overlaps_badge = |placed: &[PlacedBadge], x: i32, y: i32, w: i32, h: i32| -> bool {
        placed
            .iter()
            .any(|p| x < p.x + p.w + 1 && x + w + 1 > p.x && y < p.y + p.h + 1 && y + h + 1 > p.y)
    };

    for (rx, ry, rw, label) in prepared {
        let badge_top = if ry >= 20 { ry - 19 } else { ry + 1 };
        let scale = 2i32;
        let digit_w = 5 * scale;
        let digit_h = 7 * scale;
        let gap = 2i32;
        let pad_x = 4i32;
        let pad_y = 2i32;
        let len = label.len() as i32;
        let bw = pad_x * 2 + len * digit_w + 0.max(len - 1) * gap;
        let bh = pad_y * 2 + digit_h;

        let mut clamped_x = 1.max((width - bw - 1).min(rx));
        let clamped_y = 1.max((height - bh - 1).min(badge_top));

        if overlaps_badge(&placed_badges, clamped_x, clamped_y, bw, bh) && rw > bw + 4 {
            let step = 8.max(((bw as f64) * 0.8).floor() as i32);
            let mut shift = bw + 3;
            while shift <= rw - bw {
                let candidate_x = 1.max((width - bw - 1).min(rx + shift));
                if !overlaps_badge(&placed_badges, candidate_x, clamped_y, bw, bh) {
                    clamped_x = candidate_x;
                    break;
                }
                shift += step;
            }
        }
        placed_badges.push(PlacedBadge {
            x: clamped_x,
            y: clamped_y,
            w: bw,
            h: bh,
        });

        // Badge fill (#085CA7) + crisp light rim (#F7FCFF)
        fill_rect(&mut img.pixels, clamped_x, clamped_y, bw, bh, 8, 92, 167);
        draw_outline(
            &mut img.pixels,
            clamped_x,
            clamped_y,
            bw,
            bh,
            1,
            247,
            252,
            255,
        );

        for (d, ch) in label.chars().enumerate() {
            let Some(glyph) = font_5x7(ch) else {
                continue;
            };
            let gx = clamped_x + pad_x + (d as i32) * (digit_w + gap);
            let gy = clamped_y + pad_y;
            for (row, row_bits) in glyph.iter().enumerate() {
                for (col, &bit) in row_bits.iter().enumerate() {
                    if bit == b'1' {
                        fill_rect(
                            &mut img.pixels,
                            gx + (col as i32) * scale,
                            gy + (row as i32) * scale,
                            scale,
                            scale,
                            255,
                            255,
                            255,
                        );
                    }
                }
            }
        }
    }

    encode_png(&img)
}

pub fn annotate_png_json(png_buffer: &[u8], marks_json: &Value) -> AgyResult<Vec<u8>> {
    let Some(arr) = marks_json.as_array() else {
        return Ok(png_buffer.to_vec());
    };
    let mut marks = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(mark) = item.get("mark").and_then(Value::as_u64) else {
            continue;
        };
        let Some(b) = item.get("bounds") else {
            continue;
        };
        let (Some(x), Some(y), Some(w), Some(h)) = (
            b.get("x").and_then(Value::as_f64),
            b.get("y").and_then(Value::as_f64),
            b.get("width").and_then(Value::as_f64),
            b.get("height").and_then(Value::as_f64),
        ) else {
            continue;
        };
        marks.push(SomMark {
            mark: mark as u32,
            bounds: SomBounds {
                x,
                y,
                width: w,
                height: h,
            },
        });
    }
    annotate_png(png_buffer, &marks)
}
