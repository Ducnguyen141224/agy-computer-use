use crate::args::{safe_text_prefix, trim_ellipsis, utf16_len};
use agy_protocol::{decode_png, encode_png, fit_png, AgyError, AgyResult, PngImage};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Value};
use std::path::Path;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

const CF_TEXT_ID: u32 = 1;
const CF_BITMAP_ID: u32 = 2;
const CF_OEMTEXT_ID: u32 = 7;
const CF_DIB_ID: u32 = 8;
const CF_UNICODETEXT_ID: u32 = 13;
const CF_HDROP_ID: u32 = 15;
const CF_DIBV5_ID: u32 = 17;

#[derive(Debug, Clone, Default)]
pub struct ClipboardSnapshot {
    pub formats: Vec<(u32, Vec<u8>)>,
}

struct ClipboardLockGuard;

impl Drop for ClipboardLockGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with a successful `OpenClipboard` call on the same thread.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn lock_clipboard(owner: HWND) -> AgyResult<ClipboardLockGuard> {
    let start = Instant::now();
    loop {
        // SAFETY: `owner` is either `HWND::default()` (null) or the STA thread's valid command HWND.
        let opened = unsafe { OpenClipboard(owner) }.is_ok();
        if opened {
            return Ok(ClipboardLockGuard);
        }
        if start.elapsed() >= Duration::from_millis(600) {
            return Err(AgyError::with_details(
                "CLIPBOARD_BUSY",
                "Another process holds the clipboard. No clipboard change was sent.",
                json!({ "delivery": "not_sent" }),
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn try_lock_clipboard_bounded(owner: HWND, timeout_ms: u64) -> Option<ClipboardLockGuard> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(timeout_ms) {
        // SAFETY: `owner` is either null or the STA thread's valid command HWND.
        if unsafe { OpenClipboard(owner) }.is_ok() {
            return Some(ClipboardLockGuard);
        }
        thread::sleep(Duration::from_millis(15));
    }
    None
}

fn register_format(name: &str) -> u32 {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a null-terminated UTF-16 buffer valid for the duration of the call.
    unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
}

struct GlobalMemGuard(HGLOBAL);

impl GlobalMemGuard {
    fn alloc_bytes(bytes: &[u8]) -> AgyResult<Self> {
        let len = bytes.len().max(1);
        // SAFETY: Standard Win32 moveable zero-initialized global heap allocation.
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, len) }.map_err(|_| {
            AgyError::new(
                "OUT_OF_MEMORY",
                "Could not allocate Win32 clipboard memory.",
            )
        })?;
        if hmem.is_invalid() {
            return Err(AgyError::new(
                "OUT_OF_MEMORY",
                "Could not allocate Win32 clipboard memory.",
            ));
        }
        // SAFETY: `hmem` was just allocated with at least `bytes.len()` capacity.
        let ptr = unsafe { GlobalLock(hmem) };
        if ptr.is_null() {
            // SAFETY: Allocation lock failed before ownership transfer; free immediately.
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err(AgyError::new(
                "OUT_OF_MEMORY",
                "Could not lock Win32 clipboard memory.",
            ));
        }
        // SAFETY: `ptr` points to `len` writable bytes and `bytes` is valid for `bytes.len()`.
        unsafe {
            if !bytes.is_empty() {
                ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            }
            let _ = GlobalUnlock(hmem);
        }
        Ok(Self(hmem))
    }
}

impl Drop for GlobalMemGuard {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: `self.0` was not transferred to Windows via `SetClipboardData`.
            unsafe {
                let _ = GlobalFree(self.0);
            }
        }
    }
}

fn set_clipboard_global(format: u32, mem: GlobalMemGuard) -> Result<(), ()> {
    let raw = mem.0 .0;
    // Prevent Drop from freeing `raw` until we know whether `SetClipboardData` succeeded.
    std::mem::forget(mem);
    // SAFETY: Clipboard is currently open on this thread and `raw` is a `GMEM_MOVEABLE` block.
    match unsafe { SetClipboardData(format, HANDLE(raw)) } {
        Ok(h) if !h.is_invalid() && !h.0.is_null() => Ok(()),
        _ => {
            // SAFETY: `SetClipboardData` failed, so ownership remained with us.
            unsafe {
                let _ = GlobalFree(HGLOBAL(raw));
            }
            Err(())
        }
    }
}

fn read_locked_global_bytes(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
    // SAFETY: Clipboard is open on the current thread.
    if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
        return None;
    }
    // SAFETY: Clipboard is open on the current thread.
    let handle = unsafe { GetClipboardData(format) }.ok()?;
    if handle.is_invalid() || handle.0.is_null() {
        return None;
    }
    let hglobal = HGLOBAL(handle.0);
    // SAFETY: For standard global-memory formats and registered formats, the clipboard handle is an `HGLOBAL`.
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 || size > max_bytes {
        return None;
    }
    // SAFETY: `hglobal` is owned by the open clipboard for the duration of the lock.
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is valid for `size` readable bytes until `GlobalUnlock`.
    let data = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec() };
    // SAFETY: Paired with `GlobalLock` above.
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    Some(data)
}

fn read_locked_text(limit_utf16: usize) -> AgyResult<Option<String>> {
    // SAFETY: Clipboard is locked by caller.
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT_ID) }.is_err() {
        return Ok(None);
    }
    // SAFETY: Clipboard is locked by caller.
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT_ID) }.map_err(|_| {
        AgyError::new(
            "CLIPBOARD_FORMAT",
            "Unicode text was advertised but not readable.",
        )
    })?;
    if handle.is_invalid() || handle.0.is_null() {
        return Err(AgyError::new(
            "CLIPBOARD_FORMAT",
            "Unicode text was advertised but not readable.",
        ));
    }
    let hglobal = HGLOBAL(handle.0);
    // SAFETY: `CF_UNICODETEXT` is backed by a `GMEM_MOVEABLE` global memory block.
    let byte_size = unsafe { GlobalSize(hglobal) };
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return Err(AgyError::new(
            "CLIPBOARD_FORMAT",
            "Clipboard Unicode text could not be locked.",
        ));
    }
    let max_units = (byte_size / 2).min(limit_utf16);
    // SAFETY: `ptr` is 2-byte aligned global memory with at least `max_units * 2` readable bytes.
    let units = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), max_units) };
    let nul_pos = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let decoded = String::from_utf16_lossy(&units[..nul_pos]);
    // SAFETY: Paired with `GlobalLock`.
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    Ok(Some(decoded))
}

pub fn write_clipboard_text(text: &str, owner: HWND) -> AgyResult<u32> {
    let mem = if !text.is_empty() {
        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes: Vec<u8> = utf16.iter().flat_map(|u| u.to_le_bytes()).collect();
        Some(GlobalMemGuard::alloc_bytes(&bytes)?)
    } else {
        None
    };

    let _lock = lock_clipboard(owner)?;
    // SAFETY: Clipboard is open on the current STA thread with `owner`.
    if unsafe { EmptyClipboard() }.is_err() {
        return Err(AgyError::with_details(
            "CLIPBOARD_WRITE_FAILED",
            "Windows refused to clear the clipboard. Inspect it before retrying.",
            json!({ "delivery": "unknown" }),
        ));
    }
    if let Some(mem) = mem {
        if set_clipboard_global(CF_UNICODETEXT_ID, mem).is_err() {
            return Err(AgyError::with_details(
                "CLIPBOARD_WRITE_FAILED",
                "Clipboard was cleared but Windows refused the text. No write was repeated.",
                json!({ "delivery": "sent" }),
            ));
        }
        let expected_len = utf16_len(text) + 1;
        if read_locked_text(expected_len)?.as_deref() != Some(text) {
            return Err(AgyError::with_details(
                "CLIPBOARD_WRITE_FAILED",
                "Text was sent but its locked readback did not match.",
                json!({ "delivery": "sent" }),
            ));
        }
    }
    // SAFETY: Safe Win32 query with no preconditions.
    Ok(unsafe { GetClipboardSequenceNumber() })
}

pub fn read_clipboard_text(limit: usize) -> AgyResult<Value> {
    let png_fmt = register_format("PNG");
    let _lock = lock_clipboard(HWND::default())?;
    let text = read_locked_text(limit + 1)?;
    let (bounded_text, complete) = match &text {
        None => (Value::Null, true),
        Some(s) => {
            if utf16_len(s) > limit {
                (Value::String(trim_ellipsis(s, limit)), false)
            } else {
                (Value::String(s.clone()), true)
            }
        }
    };
    // SAFETY: Clipboard is open; `IsClipboardFormatAvailable` has no memory hazards.
    let has_image = unsafe {
        IsClipboardFormatAvailable(CF_BITMAP_ID).is_ok()
            || IsClipboardFormatAvailable(CF_DIB_ID).is_ok()
            || IsClipboardFormatAvailable(CF_DIBV5_ID).is_ok()
            || (png_fmt != 0 && IsClipboardFormatAvailable(png_fmt).is_ok())
    };
    // SAFETY: Same as above.
    let has_files = unsafe { IsClipboardFormatAvailable(CF_HDROP_ID).is_ok() };
    let seq = unsafe { GetClipboardSequenceNumber() };
    Ok(json!({
        "text": bounded_text,
        "complete": complete,
        "has_image": has_image,
        "has_files": has_files,
        "sequence": seq
    }))
}

fn read_locked_files() -> AgyResult<(Vec<String>, bool)> {
    // SAFETY: Clipboard is locked by caller.
    if unsafe { IsClipboardFormatAvailable(CF_HDROP_ID) }.is_err() {
        return Ok((Vec::new(), true));
    }
    // SAFETY: Clipboard is locked by caller.
    let handle = unsafe { GetClipboardData(CF_HDROP_ID) }.map_err(|_| {
        AgyError::new(
            "CLIPBOARD_FORMAT",
            "File references were advertised but unreadable.",
        )
    })?;
    if handle.is_invalid() || handle.0.is_null() {
        return Err(AgyError::new(
            "CLIPBOARD_FORMAT",
            "File references were advertised but unreadable.",
        ));
    }
    let hdrop = HDROP(handle.0);
    // SAFETY: `hdrop` is a valid `CF_HDROP` handle owned by the locked clipboard.
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
    let mut paths = Vec::new();
    let mut complete = count <= 64;
    for index in 0..count.min(64) {
        // SAFETY: Passing `None` queries the character count of entry `index`.
        let len = unsafe { DragQueryFileW(hdrop, index, None) };
        if len > 2048 {
            complete = false;
            continue;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        // SAFETY: `buf` has `(len + 1)` UTF-16 capacity as required by `DragQueryFileW`.
        let copied = unsafe { DragQueryFileW(hdrop, index, Some(&mut buf)) };
        if copied != len {
            complete = false;
            continue;
        }
        paths.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    Ok((paths, complete))
}

pub fn read_clipboard_files() -> AgyResult<Value> {
    let _lock = lock_clipboard(HWND::default())?;
    let (paths, complete) = read_locked_files()?;
    // SAFETY: Safe Win32 query.
    let seq = unsafe { GetClipboardSequenceNumber() };
    Ok(json!({
        "file_paths": paths,
        "complete": complete,
        "format": "files",
        "sequence": seq
    }))
}

pub fn write_clipboard_files(paths: &[String], owner: HWND) -> AgyResult<u32> {
    // DROPFILES header is 20 bytes: pFiles=20 (u32), pt.x=0 (i32), pt.y=0 (i32), fNC=0 (i32), fWide=1 (i32)
    let mut payload = Vec::with_capacity(20 + paths.len() * 64);
    payload.extend_from_slice(&20u32.to_le_bytes());
    payload.extend_from_slice(&0i32.to_le_bytes());
    payload.extend_from_slice(&0i32.to_le_bytes());
    payload.extend_from_slice(&0i32.to_le_bytes());
    payload.extend_from_slice(&1i32.to_le_bytes());
    for p in paths {
        for u in p.encode_utf16() {
            payload.extend_from_slice(&u.to_le_bytes());
        }
        payload.extend_from_slice(&0u16.to_le_bytes());
    }
    payload.extend_from_slice(&0u16.to_le_bytes());

    let mem = GlobalMemGuard::alloc_bytes(&payload)?;
    let _lock = lock_clipboard(owner)?;
    // SAFETY: Clipboard is open on the STA thread.
    if unsafe { EmptyClipboard() }.is_err() {
        return Err(AgyError::with_details(
            "CLIPBOARD_WRITE_FAILED",
            "Windows refused to clear the clipboard.",
            json!({ "delivery": "unknown" }),
        ));
    }
    if set_clipboard_global(CF_HDROP_ID, mem).is_err() {
        return Err(AgyError::with_details(
            "CLIPBOARD_WRITE_FAILED",
            "Clipboard was cleared but file references were refused.",
            json!({ "delivery": "sent" }),
        ));
    }
    let (actual_paths, complete) = read_locked_files()?;
    let matches = complete
        && actual_paths.len() == paths.len()
        && actual_paths
            .iter()
            .zip(paths.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b));
    if !matches {
        return Err(AgyError::with_details(
            "CLIPBOARD_WRITE_FAILED",
            "File references were sent but their locked readback did not match.",
            json!({ "delivery": "sent" }),
        ));
    }
    // SAFETY: Safe Win32 query.
    Ok(unsafe { GetClipboardSequenceNumber() })
}

fn dib_bytes_to_png_image(dib: &[u8]) -> Option<PngImage> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if header_size < 40 || dib.len() < header_size {
        return None;
    }
    let width_i = i32::from_le_bytes(dib[4..8].try_into().ok()?);
    let height_i = i32::from_le_bytes(dib[8..12].try_into().ok()?);
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    if width_i <= 0 || height_i == 0 {
        return None;
    }
    let width = width_i as usize;
    let top_down = height_i < 0;
    let height = height_i.unsigned_abs() as usize;
    if width.saturating_mul(height) > 16_000_000 {
        return None;
    }

    // BI_RGB = 0, BI_BITFIELDS = 3
    let mut pixel_offset = header_size;
    let (r_mask, g_mask, b_mask, a_mask) = if compression == 3 && header_size == 40 {
        if dib.len() < header_size + 12 {
            return None;
        }
        let rm = u32::from_le_bytes(dib[40..44].try_into().ok()?);
        let gm = u32::from_le_bytes(dib[44..48].try_into().ok()?);
        let bm = u32::from_le_bytes(dib[48..52].try_into().ok()?);
        pixel_offset += 12;
        (rm, gm, bm, 0u32)
    } else if compression == 3 && header_size >= 56 {
        let rm = u32::from_le_bytes(dib[40..44].try_into().ok()?);
        let gm = u32::from_le_bytes(dib[44..48].try_into().ok()?);
        let bm = u32::from_le_bytes(dib[48..52].try_into().ok()?);
        let am = u32::from_le_bytes(dib[52..56].try_into().ok()?);
        (rm, gm, bm, am)
    } else if compression == 0 {
        (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000)
    } else {
        return None;
    };

    fn extract_channel(pixel: u32, mask: u32) -> u8 {
        if mask == 0 {
            return 255;
        }
        let shift = mask.trailing_zeros();
        let max_val = mask >> shift;
        let raw = (pixel & mask) >> shift;
        if max_val == 255 {
            raw as u8
        } else if max_val > 0 {
            ((raw as u64 * 255) / (max_val as u64)) as u8
        } else {
            0
        }
    }

    let mut rgba = vec![255u8; width * height * 4];
    match bit_count {
        32 => {
            let stride = width * 4;
            if dib.len() < pixel_offset + stride * height {
                return None;
            }
            let mut any_alpha = false;
            for y in 0..height {
                let src_y = if top_down { y } else { height - 1 - y };
                let row = &dib[pixel_offset + src_y * stride..pixel_offset + (src_y + 1) * stride];
                for x in 0..width {
                    let px = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().ok()?);
                    let r = extract_channel(px, r_mask);
                    let g = extract_channel(px, g_mask);
                    let b = extract_channel(px, b_mask);
                    let a = if a_mask != 0 {
                        extract_channel(px, a_mask)
                    } else {
                        (px >> 24) as u8
                    };
                    if a != 0 {
                        any_alpha = true;
                    }
                    let dst = (y * width + x) * 4;
                    rgba[dst] = r;
                    rgba[dst + 1] = g;
                    rgba[dst + 2] = b;
                    rgba[dst + 3] = a;
                }
            }
            if !any_alpha {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
        }
        24 => {
            let stride = (width * 3 + 3) & !3;
            if dib.len() < pixel_offset + stride * height {
                return None;
            }
            for y in 0..height {
                let src_y = if top_down { y } else { height - 1 - y };
                let row = &dib[pixel_offset + src_y * stride..pixel_offset + (src_y + 1) * stride];
                for x in 0..width {
                    let dst = (y * width + x) * 4;
                    rgba[dst] = row[x * 3 + 2];
                    rgba[dst + 1] = row[x * 3 + 1];
                    rgba[dst + 2] = row[x * 3];
                    rgba[dst + 3] = 255;
                }
            }
        }
        _ => return None,
    }

    Some(PngImage {
        width: width as u32,
        height: height as u32,
        color_type: 6,
        bpp: 4,
        pixels: rgba,
    })
}

fn png_image_to_dib_bytes(img: &PngImage) -> Vec<u8> {
    let w = img.width as usize;
    let h = img.height as usize;
    let mut dib = Vec::with_capacity(40 + w * h * 4);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(img.width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(img.height as i32).to_le_bytes()); // biHeight (bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&((w * h * 4) as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&3780i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&3780i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    for y in (0..h).rev() {
        for x in 0..w {
            let idx = (y * w + x) * img.bpp;
            let (r, g, b, a) = if img.bpp == 4 {
                (
                    img.pixels[idx],
                    img.pixels[idx + 1],
                    img.pixels[idx + 2],
                    img.pixels[idx + 3],
                )
            } else {
                (
                    img.pixels[idx],
                    img.pixels[idx + 1],
                    img.pixels[idx + 2],
                    255,
                )
            };
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    dib
}

pub fn read_clipboard_image() -> AgyResult<Value> {
    let png_fmt = register_format("PNG");
    for attempt in 0..5 {
        let maybe_png: Option<(Vec<u8>, u32, u32)> = (|| {
            let _lock = lock_clipboard(HWND::default()).ok()?;
            if png_fmt != 0 {
                if let Some(raw_png) = read_locked_global_bytes(png_fmt, 32 * 1024 * 1024) {
                    if let Ok(fitted) = fit_png(&raw_png, 1200) {
                        return Some((fitted.image, fitted.width, fitted.height));
                    }
                }
            }
            for fmt in [CF_DIBV5_ID, CF_DIB_ID] {
                if let Some(dib) = read_locked_global_bytes(fmt, 64 * 1024 * 1024) {
                    if let Some(img) = dib_bytes_to_png_image(&dib) {
                        if let Ok(encoded) = encode_png(&img) {
                            if let Ok(fitted) = fit_png(&encoded, 1200) {
                                return Some((fitted.image, fitted.width, fitted.height));
                            }
                        }
                    }
                }
            }
            None
        })();

        if let Some((png_bytes, width, height)) = maybe_png {
            return Ok(json!({
                "image": BASE64.encode(&png_bytes),
                "width": width,
                "height": height,
                "source": "clipboard"
            }));
        }
        if attempt < 4 {
            thread::sleep(Duration::from_millis(60));
        }
    }
    Err(AgyError::new(
        "CLIPBOARD_FORMAT",
        "No readable clipboard image was available. The producer may still be updating it.",
    ))
}

pub fn write_clipboard_image_file(path: &str, owner: HWND) -> AgyResult<Value> {
    let p = Path::new(path);
    if !crate::args::is_fully_qualified_windows_path(path) || !p.is_file() {
        return Err(AgyError::invalid_argument(
            "image_path must be an existing absolute image file.",
        ));
    }
    let meta = std::fs::metadata(p)
        .map_err(|_| AgyError::invalid_argument("image_path could not be read."))?;
    if meta.len() > 20 * 1024 * 1024 {
        return Err(AgyError::invalid_argument("Image file is too large."));
    }
    let raw_bytes = std::fs::read(p)
        .map_err(|_| AgyError::invalid_argument("image_path could not be read."))?;
    let decoded = decode_png(&raw_bytes)
        .map_err(|_| AgyError::invalid_argument("image_path must be a valid PNG image file."))?;
    if (decoded.width as u64) * (decoded.height as u64) > 16_000_000 {
        return Err(AgyError::invalid_argument(
            "Image dimensions exceed the clipboard budget.",
        ));
    }

    let dib = png_image_to_dib_bytes(&decoded);
    let dib_mem = GlobalMemGuard::alloc_bytes(&dib)?;
    let png_fmt = register_format("PNG");
    let png_mem = if png_fmt != 0 {
        Some(GlobalMemGuard::alloc_bytes(&raw_bytes)?)
    } else {
        None
    };

    let _lock = lock_clipboard(owner)?;
    // SAFETY: Clipboard is open on the STA thread.
    if unsafe { EmptyClipboard() }.is_err() {
        return Err(AgyError::with_details(
            "CLIPBOARD_WRITE_FAILED",
            "Windows refused to clear the clipboard.",
            json!({ "delivery": "unknown" }),
        ));
    }
    if set_clipboard_global(CF_DIB_ID, dib_mem).is_err() {
        return Err(AgyError::with_details(
            "CLIPBOARD_WRITE_FAILED",
            "Windows refused clipboard image data.",
            json!({ "delivery": "sent" }),
        ));
    }
    if let Some(pm) = png_mem {
        let _ = set_clipboard_global(png_fmt, pm);
    }
    // SAFETY: Clipboard is open.
    let verified = unsafe { IsClipboardFormatAvailable(CF_DIB_ID).is_ok() };
    Ok(json!({
        "delivery": "sent",
        "verification": if verified { "passed" } else { "failed" },
        "width": decoded.width,
        "height": decoded.height
    }))
}

fn safe_clipboard_formats() -> Vec<u32> {
    let html_id = register_format("HTML Format");
    let rtf_id = register_format("Rich Text Format");
    let png_id = register_format("PNG");
    let csv_id = register_format("CSV");
    let mut out = Vec::with_capacity(10);
    for fmt in [
        CF_UNICODETEXT_ID,
        CF_TEXT_ID,
        CF_OEMTEXT_ID,
        CF_DIB_ID,
        CF_HDROP_ID,
        CF_DIBV5_ID,
        html_id,
        rtf_id,
        png_id,
        csv_id,
    ] {
        if fmt != 0 && !out.contains(&fmt) {
            out.push(fmt);
        }
    }
    out
}

pub fn save_clipboard_snapshot() -> AgyResult<ClipboardSnapshot> {
    let formats_to_check = safe_clipboard_formats();
    let _lock = lock_clipboard(HWND::default())?;
    let mut saved = Vec::new();
    let max_backup: usize = 24 * 1024 * 1024;
    let mut total = 0usize;

    // Also include any custom registered format >= 0xC000 backed by HGLOBAL within budget
    let mut candidates = formats_to_check;
    let mut cur = 0u32;
    loop {
        // SAFETY: Clipboard is open on the current thread.
        cur = unsafe { EnumClipboardFormats(cur) };
        if cur == 0 {
            break;
        }
        if cur >= 0xC000 && !candidates.contains(&cur) && candidates.len() < 32 {
            candidates.push(cur);
        }
    }

    for fmt in candidates {
        let remaining = max_backup.saturating_sub(total);
        if remaining == 0 {
            break;
        }
        if let Some(bytes) = read_locked_global_bytes(fmt, remaining) {
            total += bytes.len();
            saved.push((fmt, bytes));
        }
    }
    Ok(ClipboardSnapshot { formats: saved })
}

pub fn restore_clipboard_snapshot(snapshot: &ClipboardSnapshot, owner: HWND) -> AgyResult<()> {
    let _lock = lock_clipboard(owner)?;
    // SAFETY: Clipboard is open on the STA thread.
    if unsafe { EmptyClipboard() }.is_err() {
        return Err(AgyError::with_details(
            "CLIPBOARD_WRITE_FAILED",
            "Windows refused to clear the clipboard during restore.",
            json!({ "delivery": "unknown" }),
        ));
    }
    for (fmt, bytes) in &snapshot.formats {
        if let Ok(mem) = GlobalMemGuard::alloc_bytes(bytes) {
            let _ = set_clipboard_global(*fmt, mem);
        }
    }
    Ok(())
}

/// Builds a Win32 `HTML Format` (`CF_HTML`) UTF-8 payload with 10-digit byte offsets and trailing NUL,
/// matching `Native.BuildCfHtmlPayload` byte-for-byte.
pub fn build_cf_html_payload(fragment: &str) -> Vec<u8> {
    const PREFIX: &str = "<html><body><!--StartFragment-->";
    const SUFFIX: &str = "<!--EndFragment--></body></html>";
    let sample_header = format!(
        "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\n",
        0, 0, 0, 0
    );
    let start_html = sample_header.len();
    let start_frag = start_html + PREFIX.len();
    let end_frag = start_frag + fragment.len();
    let end_html = end_frag + SUFFIX.len();
    let header = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_frag:010}\r\nEndFragment:{end_frag:010}\r\n"
    );
    let mut out = Vec::with_capacity(end_html + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(PREFIX.as_bytes());
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(SUFFIX.as_bytes());
    out.push(0);
    out
}

/// Non-destructive clipboard paste matching `Native.PasteWithSavedClipboard`:
/// backs up existing clipboard formats (up to 24 MiB), writes `CF_UNICODETEXT` and optional
/// `HTML Format`, verifies locked readback, records `GetClipboardSequenceNumber()`, runs
/// `send_paste_and_settle`, and restores the previous clipboard ONLY if the sequence number
/// did not change in the meantime.
pub fn paste_with_saved_clipboard<F>(
    text: &str,
    html: Option<&str>,
    owner: HWND,
    send_paste_and_settle: F,
) -> AgyResult<(bool, u32)>
where
    F: FnOnce() -> AgyResult<()>,
{
    if text.contains('\0') || html.is_some_and(|h| h.contains('\0')) {
        return Err(AgyError::with_details(
            "INVALID_ARGUMENT",
            "Paste payload cannot contain embedded NUL.",
            json!({ "delivery": "not_sent" }),
        ));
    }

    let html_format_id = register_format("HTML Format");
    let safe_formats = safe_clipboard_formats();

    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let unicode_bytes: Vec<u8> = utf16.iter().flat_map(|u| u.to_le_bytes()).collect();
    let text_mem = GlobalMemGuard::alloc_bytes(&unicode_bytes)?;
    let html_mem = match html {
        Some(h) if !h.is_empty() && html_format_id != 0 => {
            Some(GlobalMemGuard::alloc_bytes(&build_cf_html_payload(h))?)
        }
        _ => None,
    };

    let mut saved: Vec<(u32, Vec<u8>)> = Vec::new();
    let max_backup_bytes: usize = 24 * 1024 * 1024;
    let mut total_backup_bytes = 0usize;

    {
        let _lock = lock_clipboard(owner)?;
        for fmt in safe_formats {
            let remaining = max_backup_bytes.saturating_sub(total_backup_bytes);
            if remaining == 0 {
                break;
            }
            if let Some(buf) = read_locked_global_bytes(fmt, remaining) {
                total_backup_bytes += buf.len();
                saved.push((fmt, buf));
            }
        }

        // SAFETY: Clipboard is locked on the STA thread.
        if unsafe { EmptyClipboard() }.is_err() {
            return Err(AgyError::with_details(
                "CLIPBOARD_WRITE_FAILED",
                "Windows refused to clear the clipboard for paste.",
                json!({ "delivery": "not_sent" }),
            ));
        }

        if set_clipboard_global(CF_UNICODETEXT_ID, text_mem).is_err() {
            return Err(AgyError::with_details(
                "CLIPBOARD_WRITE_FAILED",
                "Windows refused Unicode paste payload.",
                json!({ "delivery": "not_sent" }),
            ));
        }

        if let Some(hm) = html_mem {
            let _ = set_clipboard_global(html_format_id, hm);
        }

        if !text.is_empty() {
            let expected_len = utf16_len(text) + 1;
            if read_locked_text(expected_len)?.as_deref() != Some(text) {
                return Err(AgyError::with_details(
                    "CLIPBOARD_WRITE_FAILED",
                    "Locked clipboard readback did not match before paste.",
                    json!({ "delivery": "not_sent" }),
                ));
            }
        }
    }
    // Note: `CloseClipboard()` synthesizes `CF_LOCALE`/`CF_TEXT`/`CF_OEMTEXT` inside `win32kfull`,
    // bumping `GetClipboardSequenceNumber()` on close; capture the finalized post-close sequence.
    // SAFETY: Safe Win32 query with no preconditions.
    let written_seq = unsafe { GetClipboardSequenceNumber() };

    let paste_res = send_paste_and_settle();

    let mut restored = false;
    if let Some(_lock) = try_lock_clipboard_bounded(owner, 350) {
        // SAFETY: Clipboard is open on the STA thread.
        let current_seq = unsafe { GetClipboardSequenceNumber() };
        if current_seq == written_seq && unsafe { EmptyClipboard() }.is_ok() {
            for (fmt, bytes) in saved {
                if let Ok(restore_mem) = GlobalMemGuard::alloc_bytes(&bytes) {
                    let _ = set_clipboard_global(fmt, restore_mem);
                }
            }
            restored = true;
        }
    }

    paste_res?;
    let _ = safe_text_prefix; // silence unused import warning if any
    Ok((restored, written_seq))
}
