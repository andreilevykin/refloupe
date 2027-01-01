use glam::Vec2;
use iced::widget::image::Handle;

use crate::io::formats::RgbaBitmap;

/// Минимальная допустимая доля ширины/высоты при неразрушающей обрезке (2% от оригинала).
pub const MIN_CROP_SPAN_UV: f32 = 0.02;

/// Ключ состояния неразрушающей трансформации карточки (для реактивного кэширования GPU-текстур).
/// Угол квантуется до 0.1 градуса, а границы обрезки — до 1/10000 доли.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransformCacheKey {
    pub angle_tenths_deg: i32,
    pub flip_x: bool,
    pub flip_y: bool,
    pub crop_q: [u16; 4],
}

impl TransformCacheKey {
    pub fn from_params(rotation_deg: f32, flip_x: bool, flip_y: bool, crop_uv: [f32; 4]) -> Self {
        let norm_deg = normalize_degrees(rotation_deg);
        let angle_tenths_deg = (norm_deg * 10.0).round() as i32;
        let q = |v: f32| (v.clamp(0.0, 1.0) * 10_000.0).round() as u16;
        Self {
            angle_tenths_deg,
            flip_x,
            flip_y,
            crop_q: [q(crop_uv[0]), q(crop_uv[1]), q(crop_uv[2]), q(crop_uv[3])],
        }
    }

    pub fn is_identity(&self) -> bool {
        self.angle_tenths_deg == 0
            && !self.flip_x
            && !self.flip_y
            && self.crop_q == [0, 0, 10_000, 10_000]
    }
}

/// Кэш производных GPU-текстур повёрнутой / отражённой / обрезанной карточки.
#[derive(Debug, Clone, Default)]
pub struct DerivedTransformCache {
    pub thumb_entry: Option<(TransformCacheKey, Handle)>,
    pub preview_entry: Option<(TransformCacheKey, Handle)>,
}

impl DerivedTransformCache {
    pub fn clear(&mut self) {
        self.thumb_entry = None;
        self.preview_entry = None;
    }
}

/// Приводит угол к диапазону `[0.0, 360.0)`.
pub fn normalize_degrees(deg: f32) -> f32 {
    let mut r = deg % 360.0;
    if r < 0.0 {
        r += 360.0;
    }
    if (r - 360.0).abs() < 1e-3 || r.abs() < 1e-3 {
        0.0
    } else {
        r
    }
}

/// Примагничивает угол к ближайшему шагу `step_deg` (например, `45.0°` при удержании `Shift`).
pub fn snap_angle_degrees(deg: f32, step_deg: f32) -> f32 {
    if step_deg <= 0.0 {
        return normalize_degrees(deg);
    }
    let snapped = (deg / step_deg).round() * step_deg;
    normalize_degrees(snapped)
}

/// Гарантирует корректность прямоугольника `crop_uv` (`0.0 <= u0 < u1 <= 1.0`).
pub fn sanitize_crop_uv(crop_uv: [f32; 4]) -> [f32; 4] {
    let u0 = crop_uv[0].clamp(0.0, 1.0 - MIN_CROP_SPAN_UV);
    let v0 = crop_uv[1].clamp(0.0, 1.0 - MIN_CROP_SPAN_UV);
    let u1 = crop_uv[2].clamp(u0 + MIN_CROP_SPAN_UV, 1.0);
    let v1 = crop_uv[3].clamp(v0 + MIN_CROP_SPAN_UV, 1.0);
    [u0, v0, u1, v1]
}

/// Вычисляет габаритный прямоугольник `(width, height)` после обрезки и поворота на `rotation_deg`
/// на основе базового неповёрнутого размера карточки `uncropped_base_size`.
pub fn transformed_bounding_size(
    uncropped_base_size: Vec2,
    crop_uv: [f32; 4],
    rotation_deg: f32,
) -> Vec2 {
    let c = sanitize_crop_uv(crop_uv);
    let cropped_w = (uncropped_base_size.x * (c[2] - c[0])).max(8.0);
    let cropped_h = (uncropped_base_size.y * (c[3] - c[1])).max(8.0);

    let rad = normalize_degrees(rotation_deg).to_radians();
    let cos_a = rad.cos().abs();
    let sin_a = rad.sin().abs();

    let out_w = cropped_w * cos_a + cropped_h * sin_a;
    let out_h = cropped_w * sin_a + cropped_h * cos_a;
    Vec2::new(out_w.max(8.0), out_h.max(8.0))
}

/// Применяет неразрушающую обрезку (`crop_uv`), отражение (`flip_x`, `flip_y`) и поворот (`rotation_deg`)
/// к RGBA8-буферу. Используется и для LOD-предпросмотра на холсте, и для честной склейки `1:1` на Этапе 4.
pub fn apply_nondestructive_transform(
    src: &RgbaBitmap,
    crop_uv: [f32; 4],
    flip_x: bool,
    flip_y: bool,
    rotation_deg: f32,
) -> RgbaBitmap {
    let cropped = crop_and_flip_bitmap(src, crop_uv, flip_x, flip_y);
    let deg = normalize_degrees(rotation_deg);

    if deg < 0.05 {
        return cropped;
    }
    if (deg - 90.0).abs() < 0.05 {
        return rotate_90_cw(&cropped);
    }
    if (deg - 180.0).abs() < 0.05 {
        return rotate_180(&cropped);
    }
    if (deg - 270.0).abs() < 0.05 {
        return rotate_270_cw(&cropped);
    }

    rotate_arbitrary_bilinear(&cropped, deg)
}

fn crop_and_flip_bitmap(
    src: &RgbaBitmap,
    crop_uv: [f32; 4],
    flip_x: bool,
    flip_y: bool,
) -> RgbaBitmap {
    let c = sanitize_crop_uv(crop_uv);
    let sw = src.width.max(1);
    let sh = src.height.max(1);

    let x0 = ((c[0] * sw as f32).floor() as u32).min(sw - 1);
    let y0 = ((c[1] * sh as f32).floor() as u32).min(sh - 1);
    let x1 = ((c[2] * sw as f32).ceil() as u32).clamp(x0 + 1, sw);
    let y1 = ((c[3] * sh as f32).ceil() as u32).clamp(y0 + 1, sh);

    let out_w = (x1 - x0).max(1);
    let out_h = (y1 - y0).max(1);

    if x0 == 0 && y0 == 0 && out_w == sw && out_h == sh && !flip_x && !flip_y {
        return src.clone();
    }

    let mut out = vec![0u8; (out_w as usize) * (out_h as usize) * 4];

    for dy in 0..out_h {
        let sy = if flip_y { y1 - 1 - dy } else { y0 + dy };
        let src_row = (sy as usize) * (sw as usize) * 4;
        let dst_row = (dy as usize) * (out_w as usize) * 4;

        for dx in 0..out_w {
            let sx = if flip_x { x1 - 1 - dx } else { x0 + dx };
            let s_idx = src_row + (sx as usize) * 4;
            let d_idx = dst_row + (dx as usize) * 4;
            out[d_idx..d_idx + 4].copy_from_slice(&src.rgba[s_idx..s_idx + 4]);
        }
    }

    RgbaBitmap {
        width: out_w,
        height: out_h,
        rgba: out,
    }
}

fn rotate_90_cw(src: &RgbaBitmap) -> RgbaBitmap {
    let sw = src.width as usize;
    let sh = src.height as usize;
    let out_w = sh;
    let out_h = sw;
    let mut out = vec![0u8; out_w * out_h * 4];

    for sy in 0..sh {
        for sx in 0..sw {
            let dx = sh - 1 - sy;
            let dy = sx;
            let s_idx = (sy * sw + sx) * 4;
            let d_idx = (dy * out_w + dx) * 4;
            out[d_idx..d_idx + 4].copy_from_slice(&src.rgba[s_idx..s_idx + 4]);
        }
    }

    RgbaBitmap {
        width: out_w as u32,
        height: out_h as u32,
        rgba: out,
    }
}

fn rotate_180(src: &RgbaBitmap) -> RgbaBitmap {
    let sw = src.width as usize;
    let sh = src.height as usize;
    let mut out = vec![0u8; sw * sh * 4];

    for sy in 0..sh {
        for sx in 0..sw {
            let dx = sw - 1 - sx;
            let dy = sh - 1 - sy;
            let s_idx = (sy * sw + sx) * 4;
            let d_idx = (dy * sw + dx) * 4;
            out[d_idx..d_idx + 4].copy_from_slice(&src.rgba[s_idx..s_idx + 4]);
        }
    }

    RgbaBitmap {
        width: src.width,
        height: src.height,
        rgba: out,
    }
}

fn rotate_270_cw(src: &RgbaBitmap) -> RgbaBitmap {
    let sw = src.width as usize;
    let sh = src.height as usize;
    let out_w = sh;
    let out_h = sw;
    let mut out = vec![0u8; out_w * out_h * 4];

    for sy in 0..sh {
        for sx in 0..sw {
            let dx = sy;
            let dy = sw - 1 - sx;
            let s_idx = (sy * sw + sx) * 4;
            let d_idx = (dy * out_w + dx) * 4;
            out[d_idx..d_idx + 4].copy_from_slice(&src.rgba[s_idx..s_idx + 4]);
        }
    }

    RgbaBitmap {
        width: out_w as u32,
        height: out_h as u32,
        rgba: out,
    }
}

fn rotate_arbitrary_bilinear(src: &RgbaBitmap, deg_cw: f32) -> RgbaBitmap {
    let sw = src.width.max(1) as f32;
    let sh = src.height.max(1) as f32;
    let rad = deg_cw.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();

    let out_w = (sw * cos_a.abs() + sh * sin_a.abs()).ceil().max(1.0) as u32;
    let out_h = (sw * sin_a.abs() + sh * cos_a.abs()).ceil().max(1.0) as u32;

    let src_cx = (sw - 1.0) * 0.5;
    let src_cy = (sh - 1.0) * 0.5;
    let dst_cx = (out_w as f32 - 1.0) * 0.5;
    let dst_cy = (out_h as f32 - 1.0) * 0.5;

    let sw_usize = src.width as usize;
    let sh_i32 = src.height as i32;
    let sw_i32 = src.width as i32;

    let mut out = vec![0u8; (out_w as usize) * (out_h as usize) * 4];

    for dy in 0..out_h {
        let vy = dy as f32 - dst_cy;
        let dst_row = (dy as usize) * (out_w as usize) * 4;

        for dx in 0..out_w {
            let vx = dx as f32 - dst_cx;
            // Обратное вращение из выходного пикселя в координаты исходника
            let sx = vx * cos_a + vy * sin_a + src_cx;
            let sy = -vx * sin_a + vy * cos_a + src_cy;

            if sx < -0.5 || sy < -0.5 || sx > sw - 0.5 || sy > sh - 0.5 {
                continue;
            }

            let sx_clamped = sx.clamp(0.0, sw - 1.001);
            let sy_clamped = sy.clamp(0.0, sh - 1.001);

            let x0 = sx_clamped.floor() as i32;
            let y0 = sy_clamped.floor() as i32;
            let x1 = (x0 + 1).min(sw_i32 - 1);
            let y1 = (y0 + 1).min(sh_i32 - 1);

            let fx = sx_clamped - x0 as f32;
            let fy = sy_clamped - y0 as f32;

            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;

            let i00 = ((y0 as usize) * sw_usize + (x0 as usize)) * 4;
            let i10 = ((y0 as usize) * sw_usize + (x1 as usize)) * 4;
            let i01 = ((y1 as usize) * sw_usize + (x0 as usize)) * 4;
            let i11 = ((y1 as usize) * sw_usize + (x1 as usize)) * 4;

            // Смягчаем границу антиалиасингом на краях повернутого прямоугольника
            let edge_alpha = edge_coverage(sx, sy, sw, sh);

            let d_idx = dst_row + (dx as usize) * 4;
            for c in 0..3 {
                let val = src.rgba[i00 + c] as f32 * w00
                    + src.rgba[i10 + c] as f32 * w10
                    + src.rgba[i01 + c] as f32 * w01
                    + src.rgba[i11 + c] as f32 * w11;
                out[d_idx + c] = val.round().clamp(0.0, 255.0) as u8;
            }
            let a_val = (src.rgba[i00 + 3] as f32 * w00
                + src.rgba[i10 + 3] as f32 * w10
                + src.rgba[i01 + 3] as f32 * w01
                + src.rgba[i11 + 3] as f32 * w11)
                * edge_alpha;
            out[d_idx + 3] = a_val.round().clamp(0.0, 255.0) as u8;
        }
    }

    RgbaBitmap {
        width: out_w,
        height: out_h,
        rgba: out,
    }
}

fn edge_coverage(sx: f32, sy: f32, sw: f32, sh: f32) -> f32 {
    let left = (sx + 0.5).clamp(0.0, 1.0);
    let right = (sw - 0.5 - sx).clamp(0.0, 1.0);
    let top = (sy + 0.5).clamp(0.0, 1.0);
    let bottom = (sh - 0.5 - sy).clamp(0.0, 1.0);
    left.min(right).min(top).min(bottom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crop_flip_and_90_rotation_exact_dimensions() {
        let bmp = RgbaBitmap {
            width: 100,
            height: 80,
            rgba: vec![200; 100 * 80 * 4],
        };
        // Обрезаем половину ширины (50x80) и поворачиваем на 90° -> получаем 80x50
        let out = apply_nondestructive_transform(&bmp, [0.25, 0.0, 0.75, 1.0], true, false, 90.0);
        assert_eq!((out.width, out.height), (80, 50));
    }

    #[test]
    fn test_angle_snapping_45_deg() {
        assert_eq!(snap_angle_degrees(43.2, 45.0), 45.0);
        assert_eq!(snap_angle_degrees(-2.0, 45.0), 0.0);
        assert_eq!(snap_angle_degrees(-44.0, 45.0), 315.0);
    }
}
