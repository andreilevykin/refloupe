use std::io::Cursor;
use std::sync::{Arc, OnceLock};

use iced::widget::image::Handle;
use image::imageops::FilterType;
use image::RgbaImage;

/// Сырой декодированный буфер прямого RGBA8 (`Straight Alpha`).
#[derive(Debug, Clone)]
pub struct RgbaBitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl RgbaBitmap {
    pub fn into_handle(self) -> Handle {
        Handle::from_rgba(self.width, self.height, self.rgba)
    }

    pub fn to_handle_cloned(&self) -> Handle {
        Handle::from_rgba(self.width, self.height, self.rgba.clone())
    }
}

/// Пятиступенчатая пирамида детализации в стиле PureRef:
/// 1. `< 12 px` (или ожидание фонового декодирования): ровная плашка среднего тона `avg_rgb` (0 байт GPU).
/// 2. `12..=68 px`: микро-превью `micro_64` (~16 КБ VRAM) — сверхлёгкий постоянный слой обзора тысяч фото.
/// 3. `68..=270 px`: превью `thumb_256` (~256 КБ).
/// 4. `270..=1150 px`: `CanvasItem::preview_1024` (подгружается и выгружается по бюджету).
/// 5. `> 1150 px`: `CanvasItem::full_res` (оригинал `1:1` для карточек в фокусе).
#[derive(Debug, Clone)]
pub struct LodPyramid {
    /// Сверхлёгкая GPU-текстура до 64 px по длинной стороне (~16 КБ VRAM) — для обзора «Вписать» на тысячах фото.
    pub micro_64: Handle,
    /// Средний цветовой тон изображения `[R, G, B]` (3 байта) для мгновенной заливки при сильном отдалении.
    pub avg_rgb: [u8; 3],
    /// `true`, если карточка создана мгновенно (как серый прямоугольник PureRef) и ждёт фонового декодирования.
    pub is_placeholder: bool,
    /// Базовая текстура до 256 px по длинной стороне (для ленивых карточек `is_placeholder == true` — 1×1 заглушка).
    pub thumb_256: Handle,
    /// Компактный CPU-буфер до 64 px в RAM (~16 КБ вместо 256 КБ!) для мгновенного поворота/обрезки, `pHash` и резервного превью.
    pub thumb_bmp: RgbaBitmap,
    /// Полный оригинал в памяти только для кадров из буфера обмена (чтобы склейка 1:1 не теряла пиксели).
    pub in_memory_original: Option<Arc<RgbaBitmap>>,
}

/// Быстрая сводка о структуре JPEG-потока до запуска декодера.
#[derive(Debug, Clone, Copy)]
pub struct JpegStreamInfo {
    pub width: u32,
    pub height: u32,
    pub is_progressive_or_dri: bool,
    pub has_sos: bool,
    pub has_eoi: bool,
}

/// Проверяет целостность JPEG-потока: размеры из `SOF`, наличие `SOS` (данных скана),
/// `DRI`/прогрессивной развёртки и закрывающего маркера `FF D9`.
pub fn inspect_jpeg_stream(bytes: &[u8]) -> Option<JpegStreamInfo> {
    if bytes.len() < 16 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }

    let tail_start = bytes.len().saturating_sub(24);
    let has_eoi = bytes[tail_start..]
        .windows(2)
        .any(|w| w[0] == 0xFF && w[1] == 0xD9);

    let mut p = 2usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut components = 3u8;
    let mut is_progressive = false;
    let mut has_dri = false;
    let mut has_sos = false;

    while p + 2 <= bytes.len() {
        if bytes[p] != 0xFF {
            break;
        }
        while p < bytes.len() && bytes[p] == 0xFF {
            p += 1;
        }
        if p >= bytes.len() {
            break;
        }
        let marker = bytes[p];
        p += 1;

        if marker == 0xD9 {
            break;
        }
        if marker == 0xDA {
            if p + 2 <= bytes.len() {
                let seg_len = u16::from_be_bytes([bytes[p], bytes[p + 1]]) as usize;
                if seg_len >= 6 && p + seg_len + 2 <= bytes.len() {
                    has_sos = true;
                }
            }
            break;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if p + 2 > bytes.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([bytes[p], bytes[p + 1]]) as usize;
        if seg_len < 2 || p + seg_len > bytes.len() {
            return None;
        }

        if marker == 0xDD {
            has_dri = true;
        } else if matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        ) && seg_len >= 8
        {
            height = u16::from_be_bytes([bytes[p + 3], bytes[p + 4]]) as u32;
            width = u16::from_be_bytes([bytes[p + 5], bytes[p + 6]]) as u32;
            components = bytes[p + 7];
            if matches!(marker, 0xC2 | 0xC6 | 0xCA | 0xCE) {
                is_progressive = true;
            }
        }

        p += seg_len;
    }

    if width == 0 || height == 0 {
        return None;
    }

    Some(JpegStreamInfo {
        width,
        height,
        is_progressive_or_dri: is_progressive || has_dri || components == 4,
        has_sos,
        has_eoi,
    })
}

/// Быстро вычисляет средний цветовой тон `[R, G, B]` изображения прореженной выборкой (~до 256 пикселей).
pub fn compute_average_rgb(bitmap: &RgbaBitmap) -> [u8; 3] {
    let total_px = (bitmap.width as usize).saturating_mul(bitmap.height as usize);
    if total_px == 0 || bitmap.rgba.len() < 4 {
        return [0x32, 0x34, 0x3E];
    }
    let avail_px = (bitmap.rgba.len() / 4).min(total_px);
    let step = (avail_px / 256).max(1);

    let mut r_sum: u64 = 0;
    let mut g_sum: u64 = 0;
    let mut b_sum: u64 = 0;
    let mut count: u64 = 0;

    let mut px = 0usize;
    while px < avail_px {
        let off = px * 4;
        let a = bitmap.rgba[off + 3] as u64;
        let inv_a = 255 - a;
        // Смешиваем полупрозрачные пиксели с нейтральным тёмным фоном холста
        let r = (bitmap.rgba[off] as u64 * a + 0x26 * inv_a) / 255;
        let g = (bitmap.rgba[off + 1] as u64 * a + 0x28 * inv_a) / 255;
        let b = (bitmap.rgba[off + 2] as u64 * a + 0x30 * inv_a) / 255;
        r_sum += r;
        g_sum += g;
        b_sum += b;
        count += 1;
        px += step;
    }

    if count == 0 {
        [0x32, 0x34, 0x3E]
    } else {
        [
            (r_sum / count).min(255) as u8,
            (g_sum / count).min(255) as u8,
            (b_sum / count).min(255) as u8,
        ]
    }
}

/// Создаёт сверхлёгкую заглушку `LodPyramid` (1×1 серый пиксель, ~0 байт RAM/VRAM)
/// для мгновенного отображения тысяч карточек на доске до фонового декодирования превью (как в PureRef).
pub fn build_placeholder_lod() -> LodPyramid {
    let rgba = vec![0x2D, 0x2F, 0x38, 0xFF];
    let h1 = Handle::from_rgba(1, 1, rgba.clone());
    LodPyramid {
        micro_64: h1.clone(),
        avg_rgb: [0x2D, 0x2F, 0x38],
        is_placeholder: true,
        thumb_256: h1,
        thumb_bmp: RgbaBitmap {
            width: 1,
            height: 1,
            rgba,
        },
        in_memory_original: None,
    }
}

/// Строит пятиступенчатую пирамиду `LodPyramid`:
/// - `avg_rgb` (3 байта) для дальнего обзора;
/// - `micro_64` + CPU-буфер `thumb_bmp` (`<= 64 px`, ~16 КБ RAM вместо 256 КБ — в 16× экономичнее!);
/// - `thumb_256` (`<= 256 px`) для среднего плана.
pub fn build_lod_pyramid(bitmap: &RgbaBitmap) -> LodPyramid {
    let w = bitmap.width.max(1);
    let h = bitmap.height.max(1);
    let max_side = w.max(h);
    let avg_rgb = compute_average_rgb(bitmap);

    if max_side <= 64 {
        let h_small = bitmap.to_handle_cloned();
        return LodPyramid {
            micro_64: h_small.clone(),
            avg_rgb,
            is_placeholder: false,
            thumb_256: h_small,
            thumb_bmp: bitmap.clone(),
            in_memory_original: None,
        };
    }

    let Some(src_img) = RgbaImage::from_raw(w, h, bitmap.rgba.clone()) else {
        let fallback = bitmap.to_handle_cloned();
        return LodPyramid {
            micro_64: fallback.clone(),
            avg_rgb,
            is_placeholder: false,
            thumb_256: fallback,
            thumb_bmp: bitmap.clone(),
            in_memory_original: None,
        };
    };

    let (mw, mh) = fit_within_box(w, h, 64);
    let micro_raw = image::imageops::resize(&src_img, mw, mh, FilterType::Triangle).into_raw();
    let micro_64 = Handle::from_rgba(mw, mh, micro_raw.clone());
    let thumb_bmp = RgbaBitmap {
        width: mw,
        height: mh,
        rgba: micro_raw,
    };

    let thumb_256 = if max_side <= 256 {
        bitmap.to_handle_cloned()
    } else {
        let (tw, th) = fit_within_box(w, h, 256);
        let thumb_raw = image::imageops::resize(&src_img, tw, th, FilterType::Triangle).into_raw();
        Handle::from_rgba(tw, th, thumb_raw)
    };

    LodPyramid {
        micro_64,
        avg_rgb,
        is_placeholder: false,
        thumb_256,
        thumb_bmp,
        in_memory_original: None,
    }
}

/// Строит аккуратную карточку-заглушку с сохранением пропорций для временно недоступного внешнего файла `.rfb`.
pub fn build_missing_placeholder_bitmap(orig_w: u32, orig_h: u32) -> RgbaBitmap {
    let safe_w = orig_w.max(64);
    let safe_h = orig_h.max(64);
    let (w, h) = fit_within_box(safe_w, safe_h, 256);
    let mut rgba = vec![0u8; (w * h * 4) as usize];

    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let border = x < 3 || y < 3 || x + 3 >= w || y + 3 >= h;
            let stripe = ((x as i32 + y as i32) % 24) < 12;
            if border {
                rgba[idx..idx + 4].copy_from_slice(&[0xF5, 0x9E, 0x0B, 0xFF]);
            } else if stripe {
                rgba[idx..idx + 4].copy_from_slice(&[0x24, 0x26, 0x30, 0xFF]);
            } else {
                rgba[idx..idx + 4].copy_from_slice(&[0x1C, 0x1E, 0x26, 0xFF]);
            }
        }
    }

    RgbaBitmap {
        width: w,
        height: h,
        rgba,
    }
}

/// Ускоренное декодирование для импорта сотен и тысяч фото на Холст:
/// на Windows сразу аппаратно масштабирует до `<= 256 px`, экономя CPU и RAM при первичной загрузке.
pub fn decode_for_canvas_lod(
    ext_lower: &str,
    bytes: &[u8],
) -> anyhow::Result<((u32, u32), RgbaBitmap)> {
    decode_for_canvas_lod_max(ext_lower, bytes, 256)
}

/// Декодирует изображение для уровня детализации `<= max_side` (например, `256 px` при импорте
/// или `1024 px` по требованию только для видимых карточек).
pub fn decode_for_canvas_lod_max(
    ext_lower: &str,
    bytes: &[u8],
    max_side: u32,
) -> anyhow::Result<((u32, u32), RgbaBitmap)> {
    let cap = max_side.max(64);
    let looks_like_jpeg = matches!(ext_lower, "jpg" | "jpeg")
        || (bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF);

    if looks_like_jpeg {
        let info = inspect_jpeg_stream(bytes)
            .ok_or_else(|| anyhow::anyhow!("Некорректный заголовок JPEG"))?;
        if !info.has_sos || !info.has_eoi {
            anyhow::bail!("Обрезанный или неполный поток JPEG без скана SOS / маркера EOI");
        }

        #[cfg(target_os = "windows")]
        {
            if let Ok((orig_dims, scaled_bmp)) = decode_via_windows_imaging_scaled(bytes, Some(cap))
            {
                return Ok((orig_dims, scaled_bmp));
            }
        }
    }

    #[cfg(target_os = "windows")]
    if is_windows_codec_priority(ext_lower) {
        if let Ok((orig_dims, scaled_bmp)) = decode_via_windows_imaging_scaled(bytes, Some(cap)) {
            return Ok((orig_dims, scaled_bmp));
        }
    }

    let full_bmp = decode_static_image(ext_lower, bytes)?;
    let orig_dims = (full_bmp.width, full_bmp.height);
    if orig_dims.0.max(orig_dims.1) > cap {
        let RgbaBitmap { width, height, rgba } = full_bmp;
        return match RgbaImage::from_raw(width, height, rgba) {
            Some(src_img) => {
                let (tw, th) = fit_within_box(orig_dims.0, orig_dims.1, cap);
                let scaled =
                    image::imageops::resize(&src_img, tw, th, FilterType::Triangle).into_raw();
                Ok((
                    orig_dims,
                    RgbaBitmap {
                        width: tw,
                        height: th,
                        rgba: scaled,
                    },
                ))
            }
            None => anyhow::bail!("Некорректный размер RGBA-буфера изображения"),
        };
    }
    Ok((orig_dims, full_bmp))
}

fn fit_within_box(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    let max_side = w.max(h).max(1) as f32;
    let scale = (max_dim as f32 / max_side).min(1.0);
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    (nw, nh)
}

pub fn is_raw_extension(ext_lower: &str) -> bool {
    matches!(
        ext_lower,
        "cr2" | "cr3" | "nef" | "arw" | "dng" | "raf" | "orf" | "rw2"
    )
}

fn is_windows_codec_priority(ext_lower: &str) -> bool {
    is_raw_extension(ext_lower) || matches!(ext_lower, "heic" | "heif" | "avif" | "jxr" | "dds")
}

/// Универсальный декодер статичных изображений в полном разрешении:
/// поддерживает растр (`JPEG/PNG/WebP/BMP/TIFF/ICO/TGA/QOI`), вектор (`SVG/SVGZ`), `PSD`,
/// `HEIC/AVIF` и популярные `RAW`-форматы камер.
pub fn decode_static_image(ext_lower: &str, bytes: &[u8]) -> anyhow::Result<RgbaBitmap> {
    match ext_lower {
        "svg" | "svgz" => return decode_svg(bytes),
        "psd" => return decode_psd(bytes),
        _ => {}
    }

    let looks_like_jpeg = matches!(ext_lower, "jpg" | "jpeg")
        || (bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF);

    if looks_like_jpeg {
        let info = inspect_jpeg_stream(bytes)
            .ok_or_else(|| anyhow::anyhow!("Некорректный заголовок JPEG"))?;
        if !info.has_sos || !info.has_eoi {
            anyhow::bail!("Обрезанный или неполный поток JPEG без скана SOS / маркера EOI");
        }

        // На Windows декодируем Progressive / DRI / CMYK и крупные JPEG через системный WinRT BitmapDecoder,
        // полностью обходя дефект цветовых полос `RSTm` в `zune-jpeg 0.4` и учитывая EXIF-поворот.
        #[cfg(target_os = "windows")]
        {
            if info.is_progressive_or_dri || bytes.len() > 32 * 1024 {
                if let Ok((_, win_bmp)) = decode_via_windows_imaging_scaled(bytes, None) {
                    return Ok(win_bmp);
                }
            }
        }
    }

    if is_windows_codec_priority(ext_lower) {
        if let Ok((_, win_bmp)) = decode_via_windows_imaging_scaled(bytes, None) {
            return Ok(win_bmp);
        }
        if is_raw_extension(ext_lower) {
            return decode_raw_fallback(bytes);
        }
    }

    match image::load_from_memory(bytes) {
        Ok(dyn_img) => {
            let rgba = dyn_img.to_rgba8();
            let (width, height) = rgba.dimensions();
            Ok(RgbaBitmap {
                width,
                height,
                rgba: rgba.into_raw(),
            })
        }
        Err(primary_err) => {
            // Разрешаем системный WIC-фоллбэк только для валидных JPEG с EOI и специализированных контейнеров ОС,
            // чтобы повреждённые срезы не рисовались серыми прямоугольниками `0x808080`.
            if is_windows_codec_priority(ext_lower) || looks_like_jpeg {
                if let Ok((_, win_bmp)) = decode_via_windows_imaging_scaled(bytes, None) {
                    return Ok(win_bmp);
                }
            }
            if is_raw_extension(ext_lower) {
                if let Ok(raw_bmp) = decode_raw_fallback(bytes) {
                    return Ok(raw_bmp);
                }
            }
            Err(primary_err.into())
        }
    }
}

/// Рендеринг векторных `SVG` и `SVGZ` через `resvg` с переводом premultiplied alpha в прямой RGBA8.
fn decode_svg(bytes: &[u8]) -> anyhow::Result<RgbaBitmap> {
    let opt = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(bytes, &opt)
        .map_err(|e| anyhow::anyhow!("Ошибка разбора SVG: {}", e))?;

    let src_w = tree.size().width().max(1.0);
    let src_h = tree.size().height().max(1.0);
    let max_side = src_w.max(src_h);

    let target_max = max_side.clamp(1024.0, 2048.0);
    let scale = target_max / max_side;

    let out_w = ((src_w * scale).round() as u32).max(1);
    let out_h = ((src_h * scale).round() as u32).max(1);

    let mut pixmap = resvg::tiny_skia::Pixmap::new(out_w, out_h)
        .ok_or_else(|| anyhow::anyhow!("Некорректные размеры буфера SVG"))?;

    let transform =
        resvg::tiny_skia::Transform::from_scale(out_w as f32 / src_w, out_h as f32 / src_h);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let mut rgba = pixmap.take();
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u16;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u16 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u16 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u16 * 255 + a / 2) / a).min(255) as u8;
        }
    }

    Ok(RgbaBitmap {
        width: out_w,
        height: out_h,
        rgba,
    })
}

/// Чтение композитного слоя Adobe Photoshop `.psd`.
fn decode_psd(bytes: &[u8]) -> anyhow::Result<RgbaBitmap> {
    let doc =
        psd::Psd::from_bytes(bytes).map_err(|e| anyhow::anyhow!("Ошибка чтения PSD: {:?}", e))?;
    Ok(RgbaBitmap {
        width: doc.width(),
        height: doc.height(),
        rgba: doc.rgba(),
    })
}

#[cfg(target_os = "windows")]
fn ensure_thread_com_initialized() {
    use std::cell::Cell;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    thread_local! {
        static COM_INIT: Cell<bool> = const { Cell::new(false) };
    }
    COM_INIT.with(|ready| {
        if !ready.get() {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            ready.set(true);
        }
    });
}

/// Аппаратно-системное декодирование Windows (`WinRT BitmapDecoder`) прямо из буфера памяти
/// с поддержкой многопоточного пула `rayon` и опциональным аппаратным масштабированием до `max_target_side`.
#[cfg(target_os = "windows")]
fn decode_via_windows_imaging_scaled(
    bytes: &[u8],
    max_target_side: Option<u32>,
) -> anyhow::Result<((u32, u32), RgbaBitmap)> {
    use windows::core::Interface;
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat,
        BitmapTransform, ColorManagementMode, ExifOrientationMode,
    };
    use windows::Storage::Streams::{
        DataWriter, IOutputStream, IRandomAccessStream, InMemoryRandomAccessStream,
    };

    ensure_thread_com_initialized();

    let mem_stream = InMemoryRandomAccessStream::new()?;
    let out_stream: IOutputStream = mem_stream.cast()?;
    let writer = DataWriter::CreateDataWriter(&out_stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.get()?;
    writer.FlushAsync()?.get()?;
    let _ = writer.DetachStream();

    let rand_stream: IRandomAccessStream = mem_stream.cast()?;
    rand_stream.Seek(0)?;

    let decoder = BitmapDecoder::CreateAsync(&rand_stream)?.get()?;
    let orig_w = decoder.OrientedPixelWidth()?;
    let orig_h = decoder.OrientedPixelHeight()?;
    let raw_w = decoder.PixelWidth()?;
    let raw_h = decoder.PixelHeight()?;
    if orig_w == 0 || orig_h == 0 || raw_w == 0 || raw_h == 0 {
        anyhow::bail!("Нулевые размеры кадра Windows Imaging");
    }

    let transform = BitmapTransform::new()?;
    let (out_w, out_h) = match max_target_side {
        Some(cap) if raw_w.max(raw_h) > cap => {
            let (tw, th) = fit_within_box(raw_w, raw_h, cap);
            transform.SetScaledWidth(tw)?;
            transform.SetScaledHeight(th)?;
            transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
            let swapped = orig_w == raw_h && orig_h == raw_w && orig_w != orig_h;
            if swapped {
                (th, tw)
            } else {
                (tw, th)
            }
        }
        _ => (orig_w, orig_h),
    };

    let provider = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .get()?;

    let detached = provider.DetachPixelData()?;
    let rgba: Vec<u8> = detached[..].to_vec();
    let expected = (out_w as usize) * (out_h as usize) * 4;
    if rgba.len() != expected {
        anyhow::bail!(
            "Размер буфера Windows Imaging ({}) не равен ожидаемому ({})",
            rgba.len(),
            expected
        );
    }

    Ok((
        (orig_w, orig_h),
        RgbaBitmap {
            width: out_w,
            height: out_h,
            rgba,
        },
    ))
}

#[cfg(not(target_os = "windows"))]
fn decode_via_windows_imaging_scaled(
    _bytes: &[u8],
    _max_target_side: Option<u32>,
) -> anyhow::Result<((u32, u32), RgbaBitmap)> {
    anyhow::bail!("Windows Imaging доступен только на ОС Windows")
}

/// Чистый Rust-декодер RAW-сенсоров (`rawloader`) с балансом белого и sRGB-гаммой —
/// срабатывает автоматически, если в Windows не установлен системный RAW-кодек для конкретной камеры.
fn decode_raw_fallback(bytes: &[u8]) -> anyhow::Result<RgbaBitmap> {
    let raw = rawloader::decode(&mut Cursor::new(bytes))
        .map_err(|e| anyhow::anyhow!("Ошибка декодирования RAW: {}", e))?;

    if raw.width < 2 || raw.height < 2 {
        anyhow::bail!("Слишком малый размер RAW-сенсора");
    }

    let mut wb = [
        sanitize_wb(raw.wb_coeffs[0]),
        sanitize_wb(raw.wb_coeffs[1]),
        sanitize_wb(raw.wb_coeffs[2]),
    ];
    let min_wb = wb[0].min(wb[1]).min(wb[2]).max(1e-4);
    wb[0] /= min_wb;
    wb[1] /= min_wb;
    wb[2] /= min_wb;

    let black = [
        raw.blacklevels[0] as f32,
        raw.blacklevels[1] as f32,
        raw.blacklevels[2] as f32,
    ];
    let span = [
        (raw.whitelevels[0] as f32 - black[0]).max(1.0),
        (raw.whitelevels[1] as f32 - black[1]).max(1.0),
        (raw.whitelevels[2] as f32 - black[2]).max(1.0),
    ];

    let lut = srgb_12bit_lut();

    let norm_sample = |idx: usize, ch: usize| -> f32 {
        let val = match raw.data {
            rawloader::RawImageData::Integer(ref buf) => buf.get(idx).copied().unwrap_or(0) as f32,
            rawloader::RawImageData::Float(ref buf) => buf.get(idx).copied().unwrap_or(0.0),
        };
        let c = ch.min(2);
        (((val - black[c]) / span[c]) * wb[c]).clamp(0.0, 1.0)
    };

    let to_srgb = |linear: f32| -> u8 {
        let idx = (linear.clamp(0.0, 1.0) * 4095.0).round() as usize;
        lut[idx.min(4095)]
    };

    if raw.cpp >= 3 {
        let out_w = raw.width as u32;
        let out_h = raw.height as u32;
        let mut rgba = Vec::with_capacity(raw.width * raw.height * 4);
        for i in 0..(raw.width * raw.height) {
            let base = i * raw.cpp;
            rgba.push(to_srgb(norm_sample(base, 0)));
            rgba.push(to_srgb(norm_sample(base + 1, 1)));
            rgba.push(to_srgb(norm_sample(base + 2, 2)));
            rgba.push(255);
        }
        return Ok(RgbaBitmap {
            width: out_w,
            height: out_h,
            rgba,
        });
    }

    // Half-size демозаика для Bayer и X-Trans CFA
    let out_w = raw.width / 2;
    let out_h = raw.height / 2;
    let mut rgba = Vec::with_capacity(out_w * out_h * 4);

    for oy in 0..out_h {
        for ox in 0..out_w {
            let mut sum = [0.0f32; 3];
            let mut cnt = [0u32; 3];

            for dy in 0..2 {
                for dx in 0..2 {
                    let ry = oy * 2 + dy;
                    let rx = ox * 2 + dx;
                    let c = map_cfa_channel(raw.cfa.color_at(ry, rx));
                    sum[c] += norm_sample(ry * raw.width + rx, c);
                    cnt[c] += 1;
                }
            }

            // Для датчиков Fujifilm X-Trans добираем недостающий R или B из окрестности 3×3
            if cnt[0] == 0 || cnt[2] == 0 {
                let cy = (oy * 2).min(raw.height.saturating_sub(3));
                let cx = (ox * 2).min(raw.width.saturating_sub(3));
                for dy in 0..3 {
                    for dx in 0..3 {
                        let ry = cy + dy;
                        let rx = cx + dx;
                        let c = map_cfa_channel(raw.cfa.color_at(ry, rx));
                        sum[c] += norm_sample(ry * raw.width + rx, c);
                        cnt[c] += 1;
                    }
                }
            }

            let g = if cnt[1] > 0 { sum[1] / cnt[1] as f32 } else { 0.0 };
            let r = if cnt[0] > 0 { sum[0] / cnt[0] as f32 } else { g };
            let b = if cnt[2] > 0 { sum[2] / cnt[2] as f32 } else { g };

            rgba.push(to_srgb(r));
            rgba.push(to_srgb(g));
            rgba.push(to_srgb(b));
            rgba.push(255);
        }
    }

    Ok(RgbaBitmap {
        width: out_w as u32,
        height: out_h as u32,
        rgba,
    })
}

fn sanitize_wb(v: f32) -> f32 {
    if v.is_finite() && v > 0.01 {
        v
    } else {
        1.0
    }
}

fn map_cfa_channel(cfa_color: usize) -> usize {
    match cfa_color {
        0 => 0,
        2 => 2,
        _ => 1,
    }
}

fn srgb_12bit_lut() -> &'static [u8; 4096] {
    static LUT: OnceLock<[u8; 4096]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0u8; 4096];
        for (i, slot) in table.iter_mut().enumerate() {
            let x = i as f32 / 4095.0;
            let encoded = if x <= 0.003_130_8 {
                12.92 * x
            } else {
                1.055 * x.powf(1.0 / 2.4) - 0.055
            };
            *slot = (encoded.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
        table
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::{ColorType, ImageEncoder};

    #[test]
    fn test_svg_rendering_to_rgba() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32">
            <rect width="64" height="32" fill="#4C8BF5"/>
        </svg>"##;
        let bmp = decode_svg(svg).unwrap();
        assert!(bmp.width >= 1024);
        assert_eq!(bmp.width, bmp.height * 2);
        assert_eq!(bmp.rgba.len(), (bmp.width * bmp.height * 4) as usize);
    }

    #[test]
    fn test_truncated_jpeg_without_eoi_is_rejected_cleanly() {
        let rgb = vec![160u8; 32 * 24 * 3];
        let mut jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpg, 88)
            .write_image(&rgb, 32, 24, ColorType::Rgb8.into())
            .unwrap();

        let info = inspect_jpeg_stream(&jpg).unwrap();
        assert_eq!((info.width, info.height), (32, 24));
        assert!(info.has_eoi);

        let truncated = &jpg[..jpg.len() - 5];
        assert!(!inspect_jpeg_stream(truncated).unwrap().has_eoi);
        assert!(decode_for_canvas_lod("jpg", truncated).is_err());
        assert!(decode_static_image("jpg", truncated).is_err());
    }

    #[test]
    fn test_missing_placeholder_preserves_aspect() {
        let bmp = build_missing_placeholder_bitmap(4000, 2000);
        assert_eq!(bmp.width, 256);
        assert_eq!(bmp.height, 128);
        assert_eq!(bmp.rgba.len(), 256 * 128 * 4);
    }

    #[test]
    fn test_jpeg_stub_without_sos_is_rejected() {
        // SOI + SOF0 (32x24, 3 comp) + EOI без сегмента SOS — заглушка должна быть отсечена до WIC
        let stub: Vec<u8> = vec![
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x18, 0x00, 0x20, 0x03, 0x01, 0x11,
            0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xFF, 0xD9,
        ];
        let info = inspect_jpeg_stream(&stub).unwrap();
        assert!(info.has_eoi);
        assert!(!info.has_sos);
        assert!(decode_for_canvas_lod("jpg", &stub).is_err());
        assert!(decode_static_image("jpg", &stub).is_err());
    }

    #[test]
    fn test_lod_pyramid_stays_compact_at_256px() {
        let large = RgbaBitmap {
            width: 1200,
            height: 800,
            rgba: [180u8, 180, 180, 255].repeat(1200 * 800),
        };
        let lod = build_lod_pyramid(&large);
        assert!(!lod.is_placeholder);
        assert!(lod.thumb_bmp.width <= 64);
        assert!(lod.thumb_bmp.height <= 64);
        assert_eq!(lod.avg_rgb, [180, 180, 180]);

        let ph = build_placeholder_lod();
        assert!(ph.is_placeholder);
        assert_eq!(ph.thumb_bmp.width, 1);
        assert!(lod.in_memory_original.is_none());
    }
}
