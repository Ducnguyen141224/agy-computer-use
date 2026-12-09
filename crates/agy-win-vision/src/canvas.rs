use crate::types::{ColorArgb, PointF, PointI, PointerCue, PresentationTheme, RectI};
use agy_protocol::{AgyError, AgyResult};
use std::f32::consts::PI;
use std::ffi::c_void;
use std::io::Cursor;
use std::mem::size_of;
use std::ptr::null_mut;
use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    SelectObject, SetBkColor, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER,
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER,
    DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_BOLD, FW_NORMAL, HBITMAP,
    HDC, HFONT, HGDIOBJ, OUT_TT_PRECIS, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};
use windows_core::w;

pub const POINTER_SIDE: u32 = 112;
pub const POINTER_INSET: i32 = 44;
pub const AURA_SIDE: u32 = 96;
pub const AURA_ORIGIN: i32 = 36;
pub const HIGHLIGHT_PAD: i32 = 12;
pub const CUE_DURATION_MS: f64 = 420.0;

/// Unpremultiplied (straight) 32-bit BGRA8 bitmap used for WGC/PrintWindow/BitBlt captures and OCR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl RawBitmap {
    pub fn new_solid(width: u32, height: u32, color: ColorArgb) -> AgyResult<Self> {
        if width == 0 || height == 0 {
            return Err(AgyError::invalid_argument(
                "Bitmap dimensions must be positive.",
            ));
        }
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| AgyError::new("CAPTURE_TOO_LARGE", "Bitmap dimensions overflowed."))?;
        let mut bgra = vec![0u8; pixels];
        for px in bgra.as_chunks_mut::<4>().0 {
            px[0] = color.b;
            px[1] = color.g;
            px[2] = color.r;
            px[3] = color.a;
        }
        Ok(Self {
            width,
            height,
            bgra,
        })
    }

    pub fn has_visible_pixels(&self) -> bool {
        self.bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0)
    }

    pub fn force_opaque_alpha(&mut self) {
        for px in self.bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    pub fn crop(&self, x: u32, y: u32, w: u32, h: u32) -> AgyResult<Self> {
        if w == 0 || h == 0 || x.saturating_add(w) > self.width || y.saturating_add(h) > self.height
        {
            return Err(AgyError::invalid_argument(
                "Crop region lies outside source bitmap.",
            ));
        }
        if x == 0 && y == 0 && w == self.width && h == self.height {
            return Ok(self.clone());
        }
        let src_stride = (self.width as usize) * 4;
        let dst_stride = (w as usize) * 4;
        let mut out = vec![0u8; (h as usize) * dst_stride];
        for row in 0..(h as usize) {
            let s0 = ((y as usize) + row) * src_stride + (x as usize) * 4;
            let d0 = row * dst_stride;
            out[d0..d0 + dst_stride].copy_from_slice(&self.bgra[s0..s0 + dst_stride]);
        }
        Ok(Self {
            width: w,
            height: h,
            bgra: out,
        })
    }

    /// High-quality bilinear resize (good for downscaling screenshots and 2.0x OCR upscaling).
    pub fn resize_bilinear(&self, dst_w: u32, dst_h: u32) -> AgyResult<Self> {
        if dst_w == 0 || dst_h == 0 {
            return Err(AgyError::invalid_argument(
                "Target resize dimensions must be positive.",
            ));
        }
        if dst_w == self.width && dst_h == self.height {
            return Ok(self.clone());
        }
        let sw = self.width as usize;
        let sh = self.height as usize;
        let dw = dst_w as usize;
        let dh = dst_h as usize;
        let mut out = vec![0u8; dw * dh * 4];
        let scale_x = (sw as f32) / (dw as f32);
        let scale_y = (sh as f32) / (dh as f32);

        for dy in 0..dh {
            let sy = (((dy as f32) + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f32);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let wy = sy - (y0 as f32);
            let iwy = 1.0 - wy;

            for dx in 0..dw {
                let sx = (((dx as f32) + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f32);
                let x0 = sx.floor() as usize;
                let x1 = (x0 + 1).min(sw - 1);
                let wx = sx - (x0 as f32);
                let iwx = 1.0 - wx;

                let p00 = (y0 * sw + x0) * 4;
                let p10 = (y0 * sw + x1) * 4;
                let p01 = (y1 * sw + x0) * 4;
                let p11 = (y1 * sw + x1) * 4;

                let w00 = iwx * iwy;
                let w10 = wx * iwy;
                let w01 = iwx * wy;
                let w11 = wx * wy;

                let dst_idx = (dy * dw + dx) * 4;
                for c in 0..4 {
                    let val = (self.bgra[p00 + c] as f32) * w00
                        + (self.bgra[p10 + c] as f32) * w10
                        + (self.bgra[p01 + c] as f32) * w01
                        + (self.bgra[p11 + c] as f32) * w11;
                    out[dst_idx + c] = val.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        Ok(Self {
            width: dst_w,
            height: dst_h,
            bgra: out,
        })
    }

    pub fn to_png_bytes(&self) -> AgyResult<Vec<u8>> {
        let mut rgba = Vec::with_capacity(self.bgra.len());
        for px in self.bgra.as_chunks::<4>().0 {
            rgba.push(px[2]);
            rgba.push(px[1]);
            rgba.push(px[0]);
            rgba.push(px[3]);
        }
        let mut buf = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut buf, self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header().map_err(|e| {
                AgyError::new("INTERNAL_ERROR", format!("PNG header encode failed: {e}"))
            })?;
            writer.write_image_data(&rgba).map_err(|e| {
                AgyError::new("INTERNAL_ERROR", format!("PNG pixel encode failed: {e}"))
            })?;
        }
        Ok(buf)
    }

    pub fn from_png_bytes(png_bytes: &[u8]) -> AgyResult<Self> {
        let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder
            .read_info()
            .map_err(|e| AgyError::invalid_argument(format!("Invalid PNG stream: {e}")))?;
        let buf_size = reader.output_buffer_size();
        let mut raw = vec![0u8; buf_size];
        let info = reader
            .next_frame(&mut raw)
            .map_err(|e| AgyError::invalid_argument(format!("Failed decoding PNG frame: {e}")))?;
        let width = info.width;
        let height = info.height;
        if width == 0 || height == 0 {
            return Err(AgyError::invalid_argument("PNG has empty dimensions."));
        }
        if (width as u64) * (height as u64) > 25_000_000 {
            return Err(AgyError::new(
                "CAPTURE_TOO_LARGE",
                "PNG exceeds pixel safety budget.",
            ));
        }
        let bytes = &raw[..info.buffer_size()];
        let mut bgra = Vec::with_capacity((width as usize) * (height as usize) * 4);
        match info.color_type {
            png::ColorType::Rgba => {
                for px in bytes.as_chunks::<4>().0 {
                    bgra.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
            }
            png::ColorType::Rgb => {
                for px in bytes.as_chunks::<3>().0 {
                    bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
                }
            }
            png::ColorType::GrayscaleAlpha => {
                for px in bytes.as_chunks::<2>().0 {
                    bgra.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            png::ColorType::Grayscale => {
                for &g in bytes {
                    bgra.extend_from_slice(&[g, g, g, 255]);
                }
            }
            png::ColorType::Indexed => {
                return Err(AgyError::invalid_argument(
                    "Unexpanded indexed PNG is unsupported.",
                ));
            }
        }
        Ok(Self {
            width,
            height,
            bgra,
        })
    }
}

/// Premultiplied BGRA32 surface (`Format32bppPArgb`) backing `UpdateLayeredWindow` `ULW_ALPHA`.
/// Every pixel upholds the premultiplied alpha invariant `B <= A && G <= A && R <= A`.
#[derive(Debug, Clone)]
pub struct PremultipliedBgraCanvas {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    clip: Option<RectI>,
}

impl PremultipliedBgraCanvas {
    pub fn new(width: u32, height: u32) -> Self {
        let len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        Self {
            width,
            height,
            data: vec![0u8; len],
            clip: None,
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.data.fill(0);
    }

    pub fn set_clip(&mut self, clip: Option<RectI>) {
        self.clip = clip.map(|r| {
            r.intersect(&RectI::from_xywh(
                0,
                0,
                self.width as i32,
                self.height as i32,
            ))
        });
    }

    #[inline]
    fn effective_bounds(&self, area: RectI) -> RectI {
        let canvas_rect = RectI::from_xywh(0, 0, self.width as i32, self.height as i32);
        let b = area.intersect(&canvas_rect);
        if let Some(c) = self.clip {
            b.intersect(&c)
        } else {
            b
        }
    }

    #[inline]
    pub fn pixel_at(&self, x: u32, y: u32) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [0, 0, 0, 0];
        }
        let i = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }

    /// Porter-Duff `SRC_OVER` blend of a premultiplied `[b, g, r, a]` source pixel at `(x, y)`.
    #[inline]
    pub fn blend_premultiplied(&mut self, x: i32, y: i32, src: [u8; 4]) {
        let sa = src[3];
        if sa == 0 || x < 0 || y < 0 || x >= (self.width as i32) || y >= (self.height as i32) {
            return;
        }
        if let Some(clip) = self.clip {
            if !clip.contains_point(x, y) {
                return;
            }
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        if sa == 255 || self.data[idx + 3] == 0 {
            self.data[idx..idx + 4].copy_from_slice(&src);
            return;
        }
        let inv = (255 - sa) as u32;
        self.data[idx] =
            (src[0] as u32 + ((self.data[idx] as u32 * inv + 127) / 255)).min(255) as u8;
        self.data[idx + 1] =
            (src[1] as u32 + ((self.data[idx + 1] as u32 * inv + 127) / 255)).min(255) as u8;
        self.data[idx + 2] =
            (src[2] as u32 + ((self.data[idx + 2] as u32 * inv + 127) / 255)).min(255) as u8;
        self.data[idx + 3] =
            (sa as u32 + ((self.data[idx + 3] as u32 * inv + 127) / 255)).min(255) as u8;
    }

    #[inline]
    pub fn blend_color(&mut self, x: i32, y: i32, color: ColorArgb, coverage: f32) {
        if color.a == 0 || coverage <= 0.001 {
            return;
        }
        let a = ((color.a as f32) * coverage.clamp(0.0, 1.0)).round() as u8;
        if a == 0 {
            return;
        }
        self.blend_premultiplied(x, y, color.with_alpha(a).to_premultiplied_bgra());
    }

    pub fn blit(&mut self, src: &PremultipliedBgraCanvas, dst_x: i32, dst_y: i32) {
        let bounds = self.effective_bounds(RectI::from_xywh(
            dst_x,
            dst_y,
            src.width as i32,
            src.height as i32,
        ));
        if bounds.is_empty() {
            return;
        }
        for y in bounds.top..bounds.bottom {
            let sy = (y - dst_y) as usize;
            let src_row = sy * (src.width as usize);
            for x in bounds.left..bounds.right {
                let sx = (x - dst_x) as usize;
                let si = (src_row + sx) * 4;
                let px = [
                    src.data[si],
                    src.data[si + 1],
                    src.data[si + 2],
                    src.data[si + 3],
                ];
                if px[3] != 0 {
                    self.blend_premultiplied(x, y, px);
                }
            }
        }
    }

    /// Blits a scaled straight-BGRA `RawBitmap` (such as a custom cursor PNG) with premultiplication.
    pub fn blit_raw_scaled(
        &mut self,
        src: &RawBitmap,
        dst_x: i32,
        dst_y: i32,
        dst_w: i32,
        dst_h: i32,
    ) {
        if dst_w <= 0 || dst_h <= 0 {
            return;
        }
        let bounds = self.effective_bounds(RectI::from_xywh(dst_x, dst_y, dst_w, dst_h));
        if bounds.is_empty() {
            return;
        }
        for y in bounds.top..bounds.bottom {
            let sy = (((y - dst_y) as u64 * (src.height as u64)) / (dst_h as u64))
                .min((src.height - 1) as u64) as usize;
            for x in bounds.left..bounds.right {
                let sx = (((x - dst_x) as u64 * (src.width as u64)) / (dst_w as u64))
                    .min((src.width - 1) as u64) as usize;
                let si = (sy * (src.width as usize) + sx) * 4;
                let c = ColorArgb::argb(
                    src.bgra[si + 3],
                    src.bgra[si + 2],
                    src.bgra[si + 1],
                    src.bgra[si],
                );
                if c.a != 0 {
                    self.blend_premultiplied(x, y, c.to_premultiplied_bgra());
                }
            }
        }
    }

    pub fn fill_rounded_rect_gradient(
        &mut self,
        rect: RectI,
        radius: f32,
        top_color: ColorArgb,
        bottom_color: ColorArgb,
    ) {
        let bounds = self.effective_bounds(rect.inflate(2, 2));
        if bounds.is_empty() || rect.is_empty() {
            return;
        }
        let cx = (rect.left + rect.right) as f32 * 0.5;
        let cy = (rect.top + rect.bottom) as f32 * 0.5;
        let hx = rect.width() as f32 * 0.5;
        let hy = rect.height() as f32 * 0.5;
        let r = radius.clamp(0.0, hx.min(hy));
        let h_span = (rect.height() as f32).max(1.0);

        for y in bounds.top..bounds.bottom {
            let py = (y as f32) + 0.5;
            let vt = ((py - rect.top as f32) / h_span).clamp(0.0, 1.0);
            let col = lerp_color(top_color, bottom_color, vt);
            for x in bounds.left..bounds.right {
                let px = (x as f32) + 0.5;
                let d = sdf_rounded_box(px - cx, py - cy, hx, hy, r);
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend_color(x, y, col, cov);
                }
            }
        }
    }

    pub fn stroke_rounded_rect(
        &mut self,
        rect: RectI,
        radius: f32,
        thickness: f32,
        color: ColorArgb,
    ) {
        let pad = (thickness * 0.5 + 2.0).ceil() as i32;
        let bounds = self.effective_bounds(rect.inflate(pad, pad));
        if bounds.is_empty() || rect.is_empty() || thickness <= 0.0 {
            return;
        }
        let cx = (rect.left + rect.right) as f32 * 0.5;
        let cy = (rect.top + rect.bottom) as f32 * 0.5;
        let hx = rect.width() as f32 * 0.5;
        let hy = rect.height() as f32 * 0.5;
        let r = radius.clamp(0.0, hx.min(hy));
        let half_t = thickness * 0.5;

        for y in bounds.top..bounds.bottom {
            let py = (y as f32) + 0.5;
            for x in bounds.left..bounds.right {
                let px = (x as f32) + 0.5;
                let d = sdf_rounded_box(px - cx, py - cy, hx, hy, r).abs() - half_t;
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend_color(x, y, color, cov);
                }
            }
        }
    }

    pub fn stroke_circle(
        &mut self,
        cx: f32,
        cy: f32,
        radius: f32,
        thickness: f32,
        color: ColorArgb,
    ) {
        if radius <= 0.0 || thickness <= 0.0 || color.a == 0 {
            return;
        }
        let half_t = thickness * 0.5;
        let outer = (radius + half_t + 2.0).ceil() as i32;
        let bounds = self.effective_bounds(RectI::from_ltrb(
            (cx as i32) - outer,
            (cy as i32) - outer,
            (cx as i32) + outer + 1,
            (cy as i32) + outer + 1,
        ));
        if bounds.is_empty() {
            return;
        }
        let inner_limit = (radius - half_t - 1.5).max(0.0);
        let inner_sq = inner_limit * inner_limit;
        let outer_limit = radius + half_t + 1.5;
        let outer_sq = outer_limit * outer_limit;

        for y in bounds.top..bounds.bottom {
            let dy = (y as f32 + 0.5) - cy;
            let dy2 = dy * dy;
            for x in bounds.left..bounds.right {
                let dx = (x as f32 + 0.5) - cx;
                let r2 = dx * dx + dy2;
                if r2 < inner_sq || r2 > outer_sq {
                    continue;
                }
                let dist = (r2.sqrt() - radius).abs() - half_t;
                if dist < 0.75 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    self.blend_color(x, y, color, cov);
                }
            }
        }
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, color: ColorArgb) {
        if radius <= 0.0 || color.a == 0 {
            return;
        }
        let outer = (radius + 2.0).ceil() as i32;
        let bounds = self.effective_bounds(RectI::from_ltrb(
            (cx as i32) - outer,
            (cy as i32) - outer,
            (cx as i32) + outer + 1,
            (cy as i32) + outer + 1,
        ));
        for y in bounds.top..bounds.bottom {
            let dy = (y as f32 + 0.5) - cy;
            for x in bounds.left..bounds.right {
                let dx = (x as f32 + 0.5) - cx;
                let d = (dx * dx + dy * dy).sqrt() - radius;
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend_color(x, y, color, cov);
                }
            }
        }
    }

    pub fn stroke_polyline(&mut self, pts: &[PointF], thickness: f32, color: ColorArgb) {
        if pts.len() < 2 || thickness <= 0.0 || color.a == 0 {
            return;
        }
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for p in pts {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        let pad = (thickness * 0.5 + 2.0).ceil() as i32;
        let bounds = self.effective_bounds(RectI::from_ltrb(
            min_x.floor() as i32 - pad,
            min_y.floor() as i32 - pad,
            max_x.ceil() as i32 + pad + 1,
            max_y.ceil() as i32 + pad + 1,
        ));
        if bounds.is_empty() {
            return;
        }
        let half_t = thickness * 0.5;
        for y in bounds.top..bounds.bottom {
            let py = (y as f32) + 0.5;
            for x in bounds.left..bounds.right {
                let px = (x as f32) + 0.5;
                let mut min_dist = f32::MAX;
                for seg in pts.windows(2) {
                    min_dist = min_dist.min(dist_to_segment(px, py, seg[0], seg[1]));
                }
                let d = min_dist - half_t;
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend_color(x, y, color, cov);
                }
            }
        }
    }

    /// 4x4 supersampled anti-aliased polygon fill + rounded-join outline stroke.
    pub fn fill_and_stroke_polygon(
        &mut self,
        pts: &[PointF],
        fill: ColorArgb,
        outline: ColorArgb,
        outline_width: f32,
    ) {
        if pts.len() < 3 {
            return;
        }
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for p in pts {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        let pad = (outline_width + 2.0).ceil() as i32;
        let bounds = self.effective_bounds(RectI::from_ltrb(
            min_x.floor() as i32 - pad,
            min_y.floor() as i32 - pad,
            max_x.ceil() as i32 + pad + 1,
            max_y.ceil() as i32 + pad + 1,
        ));
        if bounds.is_empty() {
            return;
        }

        // Pass 1: 4x4 supersampled interior fill
        const OFFSETS: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
        for y in bounds.top..bounds.bottom {
            for x in bounds.left..bounds.right {
                let mut hits = 0u32;
                for &oy in &OFFSETS {
                    let sy = (y as f32) + oy;
                    for &ox in &OFFSETS {
                        let sx = (x as f32) + ox;
                        if point_in_polygon(sx, sy, pts) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    self.blend_color(x, y, fill, (hits as f32) / 16.0);
                }
            }
        }

        // Pass 2: closed outline loop with rounded joins
        if outline.a > 0 && outline_width > 0.0 {
            let mut closed = Vec::with_capacity(pts.len() + 1);
            closed.extend_from_slice(pts);
            closed.push(pts[0]);
            self.stroke_polyline(&closed, outline_width, outline);
        }
    }

    /// Checks that every pixel satisfies `B <= A && G <= A && R <= A`.
    pub fn verify_premultiplied_invariant(&self) -> bool {
        self.data
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3])
    }
}

#[inline]
fn lerp_color(a: ColorArgb, b: ColorArgb, t: f32) -> ColorArgb {
    let t = t.clamp(0.0, 1.0);
    let it = 1.0 - t;
    ColorArgb::argb(
        (a.a as f32 * it + b.a as f32 * t).round() as u8,
        (a.r as f32 * it + b.r as f32 * t).round() as u8,
        (a.g as f32 * it + b.g as f32 * t).round() as u8,
        (a.b as f32 * it + b.b as f32 * t).round() as u8,
    )
}

#[inline]
fn sdf_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

#[inline]
fn dist_to_segment(px: f32, py: f32, a: PointF, b: PointF) -> f32 {
    let vx = b.x - a.x;
    let vy = b.y - a.y;
    let wx = px - a.x;
    let wy = py - a.y;
    let len_sq = vx * vx + vy * vy;
    let t = if len_sq <= 1e-6 {
        0.0
    } else {
        ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
    };
    let dx = px - (a.x + t * vx);
    let dy = py - (a.y + t * vy);
    (dx * dx + dy * dy).sqrt()
}

#[inline]
fn point_in_polygon(px: f32, py: f32, poly: &[PointF]) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let pi = poly[i];
        let pj = poly[j];
        if ((pi.y > py) != (pj.y > py)) && (px < (pj.x - pi.x) * (py - pi.y) / (pj.y - pi.y) + pi.x)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

// --- High-level Codex visual overlay painters ---

/// Paints the Codex glowing `#31A8FF` display border and top-center radiant wash onto `canvas`
/// in a single analytical SDF pass over only the affected border bands (leaving the interior untouched).
pub fn paint_codex_screen_frame(
    canvas: &mut PremultipliedBgraCanvas,
    virtual_origin: PointI,
    monitors: &[(RectI, f32)],
) {
    canvas.clear();
    for &(mon_screen, raw_scale) in monitors {
        let scale = raw_scale.clamp(1.0, 3.0);
        let mon = RectI::from_xywh(
            mon_screen.left - virtual_origin.x,
            mon_screen.top - virtual_origin.y,
            mon_screen.width(),
            mon_screen.height(),
        );
        let mon_clip = mon.intersect(&RectI::from_xywh(
            0,
            0,
            canvas.width as i32,
            canvas.height as i32,
        ));
        if mon_clip.width() <= 40 || mon_clip.height() <= 40 {
            continue;
        }

        // 1. Top-center radiant elliptical wash behind the top capsule pill
        let wash_half_w = ((mon.width() as f32) * 0.45).min(340.0 * scale);
        let wash_h = 72.0 * scale;
        let wash_cx = (mon.left as f32) + (mon.width() as f32) * 0.5;
        let wash_cy = (mon.top as f32) + 1.0;
        let wash_box = RectI::from_ltrb(
            (wash_cx - wash_half_w - 1.0).floor() as i32,
            mon.top,
            (wash_cx + wash_half_w + 1.0).ceil() as i32,
            (mon.top as f32 + wash_h + 2.0).ceil() as i32,
        )
        .intersect(&mon_clip);
        for y in wash_box.top..wash_box.bottom {
            let dy = ((y as f32 + 0.5) - wash_cy) / wash_h.max(1.0);
            for x in wash_box.left..wash_box.right {
                let dx = ((x as f32 + 0.5) - wash_cx) / wash_half_w.max(1.0);
                let r = (dx * dx + dy * dy).sqrt();
                if r < 1.0 {
                    let t = 1.0 - r;
                    let alpha = (72.0 * t * t).round() as u8;
                    if alpha > 0 {
                        let c = lerp_color(
                            ColorArgb::rgb(48, 174, 255),
                            ColorArgb::rgb(74, 190, 255),
                            t,
                        )
                        .with_alpha(alpha);
                        canvas.blend_premultiplied(x, y, c.to_premultiplied_bgra());
                    }
                }
            }
        }

        // 2. Smooth atmospheric inner glow + crisp outer rim in 4 non-overlapping edge bands
        let max_inset = 36.max((56.0 * scale).round() as i32);
        let edge_inset = (1.5 * scale).max(1.0);
        let span = ((max_inset as f32) - edge_inset).max(1.0);
        let rim_cutoff = 6.0 * scale;
        let band = (max_inset + 4).min(mon.width() / 2).min(mon.height() / 2);

        let top_band =
            RectI::from_ltrb(mon.left, mon.top, mon.right, mon.top + band).intersect(&mon_clip);
        let bot_band = RectI::from_ltrb(mon.left, mon.bottom - band, mon.right, mon.bottom)
            .intersect(&mon_clip);
        let left_band =
            RectI::from_ltrb(mon.left, mon.top + band, mon.left + band, mon.bottom - band)
                .intersect(&mon_clip);
        let right_band = RectI::from_ltrb(
            mon.right - band,
            mon.top + band,
            mon.right,
            mon.bottom - band,
        )
        .intersect(&mon_clip);

        let cx = (mon.left + mon.right) as f32 * 0.5;
        let cy = (mon.top + mon.bottom) as f32 * 0.5;
        let hx = mon.width() as f32 * 0.5;
        let hy = mon.height() as f32 * 0.5;
        let corner_r = 5.0 * scale;

        for region in [top_band, bot_band, left_band, right_band] {
            for y in region.top..region.bottom {
                let py = (y as f32) + 0.5;
                for x in region.left..region.right {
                    let px = (x as f32) + 0.5;
                    // Inward distance from monitor outer rounded edge
                    let inward = -sdf_rounded_box(px - cx, py - cy, hx, hy, corner_r);
                    if inward < 0.0 || inward > (max_inset as f32) + 2.0 {
                        continue;
                    }
                    // Inner atmospheric glow
                    if inward >= edge_inset {
                        let dist = inward - edge_inset;
                        let t = (dist / span).clamp(0.0, 1.0);
                        let alpha = (132.0 * (1.0 - t).powf(2.35)).round() as u8;
                        if alpha > 0 {
                            let glow_base = if dist <= rim_cutoff {
                                ColorArgb::rgb(82, 196, 255)
                            } else {
                                PresentationTheme::CODEX_GLOW
                            };
                            canvas.blend_premultiplied(
                                x,
                                y,
                                glow_base.with_alpha(alpha).to_premultiplied_bgra(),
                            );
                        }
                    }
                    // Crisp 2.0 * scale outer CodexRim stroke around `inward == edge_inset`
                    let rim_dist = (inward - edge_inset).abs() - scale;
                    if rim_dist < 0.75 {
                        let cov = (0.5 - rim_dist).clamp(0.0, 1.0);
                        canvas.blend_color(x, y, PresentationTheme::CODEX_RIM.with_alpha(245), cov);
                    }
                }
            }
        }
    }
}

/// Measures and draws the top status banner pill (`"Antigravity is using your computer  ·  ESC to cancel"`
/// or custom caption) onto `canvas`, returning the pill's bounding `RectI` in canvas coordinates.
pub fn paint_status_banner(
    canvas: &mut PremultipliedBgraCanvas,
    caption: Option<&str>,
    scale: f32,
) -> RectI {
    canvas.clear();
    let scale = scale.clamp(1.0, 3.0);
    let text = caption
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(PresentationTheme::DEFAULT_BANNER_CAPTION);

    let font_px = (13.0 * scale).round().max(12.0) as i32;
    let measured_w = measure_gdi_text_width(text, font_px, false)
        .unwrap_or_else(|| ((text.chars().count() as f32) * 7.2 * scale).ceil() as i32);

    let horiz_pad = 36.0 * scale;
    let min_w = 300.0 * scale;
    let max_w = min_w.max((canvas.width as f32) - 48.0 * scale);
    let pill_w = ((measured_w as f32) + horiz_pad).clamp(min_w, max_w).ceil() as i32;
    let pill_h = (34.0 * scale).round() as i32;
    let top_offset = (18.0 * scale).round() as i32;
    let pill_x = ((canvas.width as i32) - pill_w) / 2;
    let label_rect = RectI::from_xywh(pill_x, top_offset, pill_w, pill_h);
    let pill_corner = 12.0 * scale;

    // Outer soft atmospheric shadow/glow around pill
    let max_spread = 14.max((20.0 * scale).round() as i32);
    let glow_bounds = label_rect
        .inflate(max_spread + 2, max_spread + 2)
        .intersect(&RectI::from_xywh(
            0,
            0,
            canvas.width as i32,
            canvas.height as i32,
        ));
    let cx = (label_rect.left + label_rect.right) as f32 * 0.5;
    let cy = (label_rect.top + label_rect.bottom) as f32 * 0.5;
    let hx = label_rect.width() as f32 * 0.5;
    let hy = label_rect.height() as f32 * 0.5;
    for y in glow_bounds.top..glow_bounds.bottom {
        let py = (y as f32) + 0.5;
        for x in glow_bounds.left..glow_bounds.right {
            let px = (x as f32) + 0.5;
            let d = sdf_rounded_box(px - cx, py - cy, hx, hy, pill_corner);
            if d > 0.0 && d <= (max_spread as f32) {
                let t = ((d - 1.0).max(0.0) / ((max_spread - 1).max(1) as f32)).clamp(0.0, 1.0);
                let alpha = (68.0 * (1.0 - t).powf(2.1)).round() as u8;
                if alpha > 0 {
                    canvas.blend_premultiplied(
                        x,
                        y,
                        PresentationTheme::CODEX_GLOW
                            .with_alpha(alpha)
                            .to_premultiplied_bgra(),
                    );
                }
            }
        }
    }

    // Pill gradient fill + crisp rim
    canvas.fill_rounded_rect_gradient(
        label_rect,
        pill_corner,
        PresentationTheme::PILL_TOP,
        PresentationTheme::PILL_BOTTOM,
    );
    canvas.stroke_rounded_rect(
        label_rect,
        pill_corner,
        1.2 * scale,
        PresentationTheme::PILL_RIM,
    );

    // Centered crisp white text via antialiased GDI glyph coverage mask
    let text_rect = label_rect.inflate(-(12.0 * scale).round() as i32, 0);
    draw_text_mask_centered(
        canvas,
        text_rect,
        text,
        font_px,
        false,
        ColorArgb::rgb(255, 255, 255),
    );
    label_rect
}

/// Renders a target highlight box (`width + 24` x `height + 24`) with `#31A8FF` border,
/// soft `#168BFF` outer glow, and 100% transparent interior (`A == 0` at center).
pub fn paint_highlight_box(
    target_width: u32,
    target_height: u32,
    opacity: f32,
) -> PremultipliedBgraCanvas {
    let pad = HIGHLIGHT_PAD as u32;
    let w = (target_width + pad * 2).clamp(pad * 2 + 4, 2400);
    let h = (target_height + pad * 2).clamp(pad * 2 + 4, 1600);
    let mut canvas = PremultipliedBgraCanvas::new(w, h);
    paint_highlight_frame_into(&mut canvas, opacity);
    canvas
}

pub fn paint_highlight_frame_into(canvas: &mut PremultipliedBgraCanvas, opacity: f32) {
    canvas.clear();
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.001 {
        return;
    }
    let sw = canvas.width as i32;
    let sh = canvas.height as i32;
    let box_w = (sw - HIGHLIGHT_PAD * 2 - 1).max(2);
    let box_h = (sh - HIGHLIGHT_PAD * 2 - 1).max(2);
    let box_rect = RectI::from_xywh(HIGHLIGHT_PAD, HIGHLIGHT_PAD, box_w, box_h);
    let base_corner = ((box_w.min(box_h) as f32) * 0.3).clamp(2.0, 6.0);

    let cx = (box_rect.left + box_rect.right) as f32 * 0.5;
    let cy = (box_rect.top + box_rect.bottom) as f32 * 0.5;
    let hx = box_w as f32 * 0.5;
    let hy = box_h as f32 * 0.5;

    for y in 0..sh {
        let py = (y as f32) + 0.5;
        for x in 0..sw {
            let px = (x as f32) + 0.5;
            let d = sdf_rounded_box(px - cx, py - cy, hx, hy, base_corner);
            // Strictly keep interior completely transparent (`A == 0`)
            if d < -1.6 || d > 8.0 {
                continue;
            }
            if d > 0.4 {
                let glow_a = (68.0 * opacity * (-d / 2.5).exp())
                    .round()
                    .clamp(0.0, 255.0) as u8;
                if glow_a > 0 {
                    canvas.blend_premultiplied(
                        x,
                        y,
                        PresentationTheme::AURA
                            .with_alpha(glow_a)
                            .to_premultiplied_bgra(),
                    );
                }
            }
            let edge_dist = d.abs() - 1.1;
            if edge_dist < 0.75 {
                let cov = (0.5 - edge_dist).clamp(0.0, 1.0);
                let edge_a = (235.0 * opacity).round().clamp(0.0, 255.0) as u8;
                canvas.blend_color(x, y, PresentationTheme::EDGE.with_alpha(edge_a), cov);
            }
        }
    }
}

/// Precomputes the 96x96 radial `#31A8FF` pointer aura matching `PointerPresenter.BuildAuraBitmap`.
pub fn build_pointer_aura(scale: f32) -> PremultipliedBgraCanvas {
    let s = scale.clamp(1.0, 2.0);
    let mut aura = PremultipliedBgraCanvas::new(AURA_SIDE, AURA_SIDE);
    let cx = (AURA_ORIGIN as f32) + 4.5 * s;
    let cy = (AURA_ORIGIN as f32) + 7.5 * s;
    let radius = 19.0 * s;

    let c_outer = ColorArgb::argb(0, 48, 174, 255);
    let c_mid = ColorArgb::argb(42, 58, 184, 255);
    let c_center = ColorArgb::argb(125, 92, 205, 255);

    for y in 0..(AURA_SIDE as i32) {
        let dy = (y as f32 + 0.5) - cy;
        for x in 0..(AURA_SIDE as i32) {
            let dx = (x as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist >= radius {
                continue;
            }
            // GDI+ PathGradientBrush position 0.0 = boundary, 1.0 = center
            let pos = (1.0 - dist / radius).clamp(0.0, 1.0);
            let col = if pos <= 0.55 {
                lerp_color(c_outer, c_mid, pos / 0.55)
            } else {
                lerp_color(c_mid, c_center, (pos - 0.55) / 0.45)
            };
            if col.a > 0 {
                aura.blend_premultiplied(x, y, col.to_premultiplied_bgra());
            }
        }
    }
    aura
}

/// Paints a 112x112 pointer + aura + arrival ripple/scroll/type cue frame at sub-pixel offset `(fx, fy)`.
#[expect(
    clippy::too_many_arguments,
    reason = "Direct pointer surface render pass parameters"
)]
pub fn paint_pointer_frame(
    canvas: &mut PremultipliedBgraCanvas,
    aura: &PremultipliedBgraCanvas,
    subpixel_offset: (f32, f32),
    scale: f32,
    draw_arrow: bool,
    active_cue: PointerCue,
    cue_elapsed_ms: Option<f64>,
    local_clip: Option<RectI>,
) {
    canvas.clear();
    canvas.set_clip(local_clip);
    let s = scale.clamp(1.0, 2.0);

    canvas.blit(
        aura,
        POINTER_INSET - AURA_ORIGIN,
        POINTER_INSET - AURA_ORIGIN,
    );

    let tip_x = (POINTER_INSET as f32) + subpixel_offset.0;
    let tip_y = (POINTER_INSET as f32) + subpixel_offset.1;

    if let Some(elapsed) = cue_elapsed_ms {
        if (0.0..CUE_DURATION_MS).contains(&elapsed) && active_cue != PointerCue::None {
            draw_pointer_cue(canvas, active_cue, elapsed, tip_x, tip_y, s);
        }
    }

    if draw_arrow {
        let poly = [
            PointF::new(tip_x, tip_y),
            PointF::new(tip_x, tip_y + 15.2 * s),
            PointF::new(tip_x + 3.6 * s, tip_y + 11.8 * s),
            PointF::new(tip_x + 6.4 * s, tip_y + 17.5 * s),
            PointF::new(tip_x + 8.7 * s, tip_y + 16.4 * s),
            PointF::new(tip_x + 5.9 * s, tip_y + 10.7 * s),
            PointF::new(tip_x + 11.0 * s, tip_y + 10.7 * s),
        ];
        canvas.fill_and_stroke_polygon(
            &poly,
            PresentationTheme::INK,
            PresentationTheme::ICE,
            1.35 * s,
        );
    }

    canvas.set_clip(None);
}

fn draw_pointer_cue(
    canvas: &mut PremultipliedBgraCanvas,
    cue: PointerCue,
    elapsed_ms: f64,
    cx: f32,
    cy: f32,
    s: f32,
) {
    let t = (elapsed_ms / CUE_DURATION_MS).clamp(0.0, 1.0) as f32;
    match cue {
        PointerCue::None => {}
        PointerCue::Click => {
            let ease = 1.0 - (1.0 - t).powf(2.2);
            let radius = (6.5 + 22.5 * ease) * s.min(1.35);
            let alpha = (195.0 * (1.0 - t)).round().clamp(1.0, 255.0) as u8;
            canvas.stroke_circle(
                cx,
                cy,
                radius,
                2.0 * s,
                PresentationTheme::EDGE.with_alpha(alpha),
            );
            if t < 0.65 {
                let r_inner = radius * 0.68;
                let inner_a = (130.0 * (1.0 - t / 0.65)).round().clamp(1.0, 255.0) as u8;
                canvas.stroke_circle(
                    cx,
                    cy,
                    r_inner,
                    1.15 * s,
                    PresentationTheme::ICE.with_alpha(inner_a),
                );
            }
        }
        PointerCue::TypeKey => {
            for ring in 0..2 {
                let rt = ((t - (ring as f32) * 0.18) / 0.82).clamp(0.0, 1.0);
                if rt <= 0.0 || rt >= 1.0 {
                    continue;
                }
                let radius = (5.5 + 13.5 * rt) * s.min(1.3);
                let alpha = (180.0 * (PI * rt).sin()).round().clamp(1.0, 255.0) as u8;
                canvas.stroke_circle(
                    cx,
                    cy,
                    radius,
                    2.0 * s,
                    PresentationTheme::EDGE.with_alpha(alpha),
                );
            }
        }
        PointerCue::ScrollUp
        | PointerCue::ScrollDown
        | PointerCue::ScrollLeft
        | PointerCue::ScrollRight => {
            let (dx, dy) = match cue {
                PointerCue::ScrollUp => (0.0f32, -1.0f32),
                PointerCue::ScrollDown => (0.0f32, 1.0f32),
                PointerCue::ScrollLeft => (-1.0f32, 0.0f32),
                PointerCue::ScrollRight => (1.0f32, 0.0f32),
                _ => (0.0, 0.0),
            };
            let px = -dy;
            let py = dx;
            let base_x = cx + 15.0 * s;
            let base_y = cy + 8.0 * s;
            let wing = 4.2 * s;

            for idx in 0..2 {
                let local_t = ((t - (idx as f32) * 0.14) / 0.86).clamp(0.0, 1.0);
                if local_t <= 0.0 || local_t >= 1.0 {
                    continue;
                }
                let alpha = (225.0 * (PI * local_t).sin()).round().clamp(1.0, 255.0) as u8;
                let travel = (-4.5 + 11.0 * local_t + (idx as f32) * 4.8) * s;
                let tip_x = base_x + dx * travel;
                let tip_y = base_y + dy * travel;
                let chev = [
                    PointF::new(tip_x - dx * wing + px * wing, tip_y - dy * wing + py * wing),
                    PointF::new(tip_x, tip_y),
                    PointF::new(tip_x - dx * wing - px * wing, tip_y - dy * wing - py * wing),
                ];
                let halo_a = ((alpha as f32) * 0.72).round().clamp(1.0, 255.0) as u8;
                canvas.stroke_polyline(&chev, 3.1 * s, PresentationTheme::ICE.with_alpha(halo_a));
                canvas.stroke_polyline(&chev, 1.85 * s, PresentationTheme::EDGE.with_alpha(alpha));
            }
        }
    }
}

// --- Win32 GDI font measurement, premultiplied text mask & synthetic OCR PNG renderer ---

fn create_segoe_font(pixel_height: i32, bold: bool, cleartype: bool) -> HFONT {
    // SAFETY: `CreateFontW` takes value parameters and a static null-terminated UTF-16 face name.
    unsafe {
        CreateFontW(
            -pixel_height.abs().max(8),
            0,
            0,
            0,
            if bold {
                FW_BOLD.0 as i32
            } else {
                FW_NORMAL.0 as i32
            },
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            if cleartype {
                CLEARTYPE_QUALITY.0 as u32
            } else {
                ANTIALIASED_QUALITY.0 as u32
            },
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Segoe UI"),
        )
    }
}

pub fn measure_gdi_text_width(text: &str, pixel_height: i32, bold: bool) -> Option<i32> {
    if text.is_empty() {
        return Some(0);
    }
    // SAFETY: Creates an offscreen memory DC and temporary `HFONT`, measures via `DrawTextW(DT_CALCRECT)`,
    // and deletes both GDI objects before returning.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return None;
        }
        let font = create_segoe_font(pixel_height, bold, false);
        let prev_font = if !font.0.is_null() {
            Some(SelectObject(dc, HGDIOBJ(font.0)))
        } else {
            None
        };
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 4096,
            bottom: pixel_height * 3,
        };
        let h = DrawTextW(
            dc,
            &mut utf16,
            &mut rc,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        if let Some(prev) = prev_font {
            let _ = SelectObject(dc, prev);
        }
        if !font.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
        let _ = DeleteDC(dc);
        if h > 0 && rc.right > rc.left {
            Some(rc.right - rc.left)
        } else {
            None
        }
    }
}

pub fn draw_text_mask_centered(
    canvas: &mut PremultipliedBgraCanvas,
    target_rect: RectI,
    text: &str,
    pixel_height: i32,
    bold: bool,
    color: ColorArgb,
) {
    draw_text_mask_aligned(canvas, target_rect, text, pixel_height, bold, color, true);
}

pub fn draw_text_mask_aligned(
    canvas: &mut PremultipliedBgraCanvas,
    target_rect: RectI,
    text: &str,
    pixel_height: i32,
    bold: bool,
    color: ColorArgb,
    centered: bool,
) {
    let w = target_rect.width();
    let h = target_rect.height();
    if w <= 2 || h <= 2 || text.is_empty() || color.a == 0 {
        return;
    }
    // SAFETY: Allocates an isolated memory DC + top-down 32bpp DIBSection of size `w * h`, renders white
    // antialiased text over a black background, extracts coverage `max(R, G, B)` into `canvas`, and cleans up GDI handles.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (w * h * 4) as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let Ok(dib) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
        else {
            let _ = DeleteDC(dc);
            return;
        };
        if dib.0.is_null() || bits.is_null() {
            if !dib.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(dc);
            return;
        }
        let prev_bmp = SelectObject(dc, HGDIOBJ(dib.0));
        let slice =
            std::slice::from_raw_parts_mut(bits as *mut u8, (w as usize) * (h as usize) * 4);
        slice.fill(0);

        let font = create_segoe_font(pixel_height, bold, false);
        let prev_font = if !font.0.is_null() {
            Some(SelectObject(dc, HGDIOBJ(font.0)))
        } else {
            None
        };
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetBkColor(dc, COLORREF(0x0000_0000));
        let _ = SetTextColor(dc, COLORREF(0x00FF_FFFF));

        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let fmt = if centered {
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX
        } else {
            DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX
        };
        let _ = DrawTextW(dc, &mut utf16, &mut rc, fmt);

        for row in 0..(h as usize) {
            for col in 0..(w as usize) {
                let i = (row * (w as usize) + col) * 4;
                let cov = slice[i].max(slice[i + 1]).max(slice[i + 2]);
                if cov > 0 {
                    let a = ((color.a as u32 * cov as u32 + 127) / 255) as u8;
                    if a > 0 {
                        canvas.blend_premultiplied(
                            target_rect.left + (col as i32),
                            target_rect.top + (row as i32),
                            color.with_alpha(a).to_premultiplied_bgra(),
                        );
                    }
                }
            }
        }

        if let Some(pf) = prev_font {
            let _ = SelectObject(dc, pf);
        }
        if !font.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
        let _ = SelectObject(dc, prev_bmp);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(dc);
    }
}

/// Renders a synthetic opaque white PNG with crisp black ClearType `Segoe UI` text labels
/// `(text, x, y, font_px, bold)` completely in RAM for zero-file OCR testing and benchmarking.
pub fn render_synthetic_text_bitmap(
    width: u32,
    height: u32,
    labels: &[(&str, i32, i32, i32, bool)],
) -> AgyResult<RawBitmap> {
    if width == 0 || height == 0 {
        return Err(AgyError::invalid_argument(
            "Bitmap dimensions must be positive.",
        ));
    }
    let w = width as i32;
    let h = height as i32;
    // SAFETY: Allocates an isolated memory DC + top-down 32bpp DIBSection, paints white background and
    // ClearType black text labels via `DrawTextW`, copies pixels into a safe `Vec<u8>`, and releases GDI objects.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "CreateCompatibleDC failed.",
            ));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (width * height * 4),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let dib = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
            .map_err(|e| {
                let _ = DeleteDC(dc);
                AgyError::new(
                    "CAPTURE_UNAVAILABLE",
                    format!("CreateDIBSection failed: {e}"),
                )
            })?;
        if dib.0.is_null() || bits.is_null() {
            if !dib.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(dc);
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "CreateDIBSection returned null buffer.",
            ));
        }
        let prev_bmp = SelectObject(dc, HGDIOBJ(dib.0));
        let len = (width as usize) * (height as usize) * 4;
        let slice = std::slice::from_raw_parts_mut(bits as *mut u8, len);
        slice.fill(255); // White background, opaque alpha

        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, COLORREF(0x0000_0000));

        for &(text, x, y, font_px, bold) in labels {
            let font = create_segoe_font(font_px, bold, true);
            let prev_font = if !font.0.is_null() {
                Some(SelectObject(dc, HGDIOBJ(font.0)))
            } else {
                None
            };
            let mut utf16: Vec<u16> = text.encode_utf16().collect();
            let mut rc = RECT {
                left: x,
                top: y,
                right: w,
                bottom: h,
            };
            let _ = DrawTextW(dc, &mut utf16, &mut rc, DT_SINGLELINE | DT_NOPREFIX);
            if let Some(pf) = prev_font {
                let _ = SelectObject(dc, pf);
            }
            if !font.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(font.0));
            }
        }

        // GDI leaves alpha=0 on touched glyph pixels; restore alpha=255 for opaque bitmap.
        for px in slice.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let bgra = slice.to_vec();

        let _ = SelectObject(dc, prev_bmp);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(dc);

        Ok(RawBitmap {
            width,
            height,
            bgra,
        })
    }
}

pub fn render_synthetic_text_png(
    width: u32,
    height: u32,
    labels: &[(&str, i32, i32, i32, bool)],
) -> AgyResult<Vec<u8>> {
    render_synthetic_text_bitmap(width, height, labels)?.to_png_bytes()
}

// --- Win32 Reusable Premultiplied-Alpha DIB `LayeredSurface` ---

pub struct LayeredSurface {
    dc: HDC,
    dib: HBITMAP,
    prev: HGDIOBJ,
    bits: *mut u8,
    pub width: u32,
    pub height: u32,
}

impl LayeredSurface {
    pub fn new(width: u32, height: u32) -> AgyResult<Self> {
        if width == 0 || height == 0 {
            return Err(AgyError::invalid_argument(
                "LayeredSurface dimensions must be positive.",
            ));
        }
        // SAFETY: Creates a thread-local memory DC and top-down 32bpp DIBSection whose pixel memory
        // remains valid until `DeleteObject(dib)` in `Drop`.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.0.is_null() {
                return Err(AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    "Could not allocate presentation DC.",
                ));
            }
            let size_image = width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| {
                    let _ = DeleteDC(dc);
                    AgyError::new("PRESENTATION_UNAVAILABLE", "Surface dimensions overflowed.")
                })?;
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: size_image,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut raw_bits: *mut c_void = null_mut();
            let dib = CreateDIBSection(
                dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut raw_bits,
                HANDLE::default(),
                0,
            )
            .map_err(|_| {
                let _ = DeleteDC(dc);
                AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    "Could not allocate presentation surface.",
                )
            })?;
            if dib.0.is_null() || raw_bits.is_null() {
                if !dib.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(dib.0));
                }
                let _ = DeleteDC(dc);
                return Err(AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    "Could not allocate presentation surface.",
                ));
            }
            let prev = SelectObject(dc, HGDIOBJ(dib.0));
            Ok(Self {
                dc,
                dib,
                prev,
                bits: raw_bits as *mut u8,
                width,
                height,
            })
        }
    }

    pub fn upload(&mut self, canvas: &PremultipliedBgraCanvas) -> AgyResult<()> {
        let len = (self.width as usize) * (self.height as usize) * 4;
        if canvas.width != self.width || canvas.height != self.height || canvas.data.len() != len {
            return Err(AgyError::invalid_argument(
                "Canvas dimensions do not match LayeredSurface.",
            ));
        }
        // SAFETY: `self.bits` points to `len` writable bytes owned exclusively by `self` until `Drop`.
        unsafe {
            std::ptr::copy_nonoverlapping(canvas.data.as_ptr(), self.bits, len);
        }
        Ok(())
    }

    pub fn present(&self, hwnd: HWND, left: i32, top: i32, alpha: u8) -> AgyResult<()> {
        let pt_dst = POINT { x: left, y: top };
        let size = SIZE {
            cx: self.width as i32,
            cy: self.height as i32,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: `hwnd` is a layered window (`WS_EX_LAYERED`), `self.dc` holds the selected 32bpp premultiplied DIB,
        // and all pointer arguments reference stack-local `POINT`/`SIZE`/`BLENDFUNCTION` structs.
        unsafe {
            UpdateLayeredWindow(
                hwnd,
                None,
                Some(&pt_dst),
                Some(&size),
                self.dc,
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .map_err(|e| {
                AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    format!("Windows could not update the presentation surface: {e}"),
                )
            })
        }
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        // SAFETY: Restores previous GDI bitmap selection and deletes the owned DIBSection and memory DC once.
        unsafe {
            if !self.dc.0.is_null() {
                if !self.prev.0.is_null() {
                    let _ = SelectObject(self.dc, self.prev);
                }
                if !self.dib.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(self.dib.0));
                }
                let _ = DeleteDC(self.dc);
            }
        }
    }
}
