use std::collections::HashSet;
use std::f32::consts::PI;
use std::sync::OnceLock;

/// Режим фильтрации дубликатов при загрузке папок, пачек фото и архивов.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DedupMode {
    /// Не отсеивать повторы (загружать все выбранные файлы).
    #[default]
    Off,
    /// Мгновенное отсеивание побайтово идентичных копий (`BLAKE3`).
    ExactOnly,
    /// Отсеивание как точных копий (`BLAKE3`), так и пересохранённых/изменённых в размере фото (`2D-DCT pHash`).
    ExactAndVisual,
}

impl DedupMode {
    pub fn next_cycle(self) -> Self {
        match self {
            DedupMode::Off => DedupMode::ExactOnly,
            DedupMode::ExactOnly => DedupMode::ExactAndVisual,
            DedupMode::ExactAndVisual => DedupMode::Off,
        }
    }

    pub fn is_enabled(self) -> bool {
        self != DedupMode::Off
    }

    pub fn dock_label(self) -> &'static str {
        match self {
            DedupMode::Off => "Дубли: все",
            DedupMode::ExactOnly => "Без дублей: точные",
            DedupMode::ExactAndVisual => "Без дублей: визуал.",
        }
    }
}

/// Порог расстояния Хэмминга (из 64 бит DCT-хэша) для признания двух изображений визуальными дублями.
pub const DEFAULT_VISUAL_HAMMING_THRESHOLD: u32 = 6;

/// Лёгкий кэшируемый отпечаток карточки (`BLAKE3` + `64-bit pHash`, всего 48 байт),
/// позволяющий пересобирать реестр анти-дублей после `Backspace` мгновенно в RAM без чтения диска.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DedupFingerprint {
    pub exact_hash: Option<[u8; 32]>,
    pub visual_phash: Option<u64>,
}

/// Реестр уникальных отпечатков текущей сессии / холста.
#[derive(Debug, Clone)]
pub struct DedupRegistry {
    seen_exact: HashSet<[u8; 32]>,
    seen_visual: Vec<u64>,
    visual_threshold: u32,
}

impl Default for DedupRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DedupRegistry {
    pub fn new() -> Self {
        Self {
            seen_exact: HashSet::new(),
            seen_visual: Vec::new(),
            visual_threshold: DEFAULT_VISUAL_HAMMING_THRESHOLD,
        }
    }

    pub fn clear(&mut self) {
        self.seen_exact.clear();
        self.seen_visual.clear();
    }

    /// Проверяет сырые байты файла по `BLAKE3` ДО тяжёлого декодирования изображения.
    /// Возвращает `true`, если файл уникален (и регистрирует его хэш), либо `false`, если это точный дубликат.
    pub fn accept_raw_bytes(&mut self, mode: DedupMode, bytes: &[u8]) -> bool {
        let exact_hash = compute_blake3(bytes);
        if mode != DedupMode::Off && self.seen_exact.contains(&exact_hash) {
            return false;
        }
        self.seen_exact.insert(exact_hash);
        true
    }

    /// Проверяет декодированный RGBA-буфер на визуальное сходство (`2D-DCT pHash`), если выбран `ExactAndVisual`.
    /// Возвращает `true`, если кадр визуально уникален, или `false`, если найден похожий дубликат.
    pub fn accept_decoded_rgba(
        &mut self,
        mode: DedupMode,
        rgba: &[u8],
        width: u32,
        height: u32,
    ) -> bool {
        if width == 0 || height == 0 || rgba.len() < (width as usize * height as usize * 4) {
            return true;
        }

        let phash = compute_dct_phash(rgba, width, height);

        if mode == DedupMode::ExactAndVisual {
            let is_dup = self
                .seen_visual
                .iter()
                .any(|&existing| hamming_distance(existing, phash) <= self.visual_threshold);
            if is_dup {
                return false;
            }
        }

        self.seen_visual.push(phash);
        true
    }

    /// Проверяет и регистрирует готовый `DedupFingerprint` без повторного чтения диска и пересчёта `pHash`.
    pub fn accept_fingerprint(&mut self, mode: DedupMode, fp: DedupFingerprint) -> bool {
        if let Some(exact) = fp.exact_hash {
            if mode != DedupMode::Off && self.seen_exact.contains(&exact) {
                return false;
            }
        }
        if mode == DedupMode::ExactAndVisual {
            if let Some(phash) = fp.visual_phash {
                if self
                    .seen_visual
                    .iter()
                    .any(|&existing| hamming_distance(existing, phash) <= self.visual_threshold)
                {
                    return false;
                }
            }
        }
        self.register_fingerprint(fp);
        true
    }

    /// Регистрирует готовый отпечаток в реестре без проверки на дубль (для O(N) пересборки реестра в RAM).
    pub fn register_fingerprint(&mut self, fp: DedupFingerprint) {
        if let Some(exact) = fp.exact_hash {
            self.seen_exact.insert(exact);
        }
        if let Some(phash) = fp.visual_phash {
            self.seen_visual.push(phash);
        }
    }
}

/// Сверхбыстрый криптографический хэш `BLAKE3` (на файлах от 128 КБ задействует многопоточный `rayon`).
pub fn compute_blake3(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    if bytes.len() >= 128 * 1024 {
        hasher.update_rayon(bytes);
    } else {
        hasher.update(bytes);
    }
    *hasher.finalize().as_bytes()
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Вычисляет 64-битный перцептивный хэш (`pHash`) через усреднение в сетку 32×32 и двумерное ДКП (8×8 низких частот).
pub fn compute_dct_phash(rgba: &[u8], width: u32, height: u32) -> u64 {
    let luma_32 = downsample_luma_32x32(rgba, width, height);
    let cos_table = dct_basis_8x32();

    // 1. Одномерное ДКП по строкам (32 строки -> 8 низкочастотных коэффициентов в каждой)
    let mut row_dct = [[0.0f32; 8]; 32];
    for y in 0..32 {
        for u in 0..8 {
            let mut sum = 0.0f32;
            for x in 0..32 {
                sum += luma_32[y][x] * cos_table[u][x];
            }
            row_dct[y][u] = sum;
        }
    }

    // 2. Одномерное ДКП по столбцам -> итоговая матрица низких частот 8×8
    let mut coeffs = [0.0f32; 64];
    for v in 0..8 {
        for u in 0..8 {
            let mut sum = 0.0f32;
            for y in 0..32 {
                sum += row_dct[y][u] * cos_table[v][y];
            }
            coeffs[v * 8 + u] = sum;
        }
    }

    // 3. Медиана по 63 AC-коэффициентам (без DC [0], чтобы общая яркость не ломала сравнение)
    let mut ac_sorted = [0.0f32; 63];
    ac_sorted.copy_from_slice(&coeffs[1..64]);
    ac_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = ac_sorted[31];

    let mut hash = 0u64;
    for (bit, &val) in coeffs.iter().enumerate() {
        if bit == 0 {
            if val > 0.0 {
                hash |= 1u64;
            }
        } else if val > median {
            hash |= 1u64 << bit;
        }
    }
    hash
}

fn downsample_luma_32x32(rgba: &[u8], width: u32, height: u32) -> [[f32; 32]; 32] {
    let mut acc = [[0.0f32; 32]; 32];
    let mut counts = [[0u32; 32]; 32];

    let w = width.max(1);
    let h = height.max(1);

    // Ограничиваем шаг выборки на гигантских 50-МП фото, чтобы pHash считался за доли миллисекунды
    let step_x = (w / 256).max(1);
    let step_y = (h / 256).max(1);

    let mut y = 0u32;
    while y < h {
        let gy = ((y as u64 * 32) / h as u64).min(31) as usize;
        let row_offset = (y as usize) * (w as usize) * 4;
        let mut x = 0u32;
        while x < w {
            let gx = ((x as u64 * 32) / w as u64).min(31) as usize;
            let idx = row_offset + (x as usize) * 4;
            let r = rgba[idx] as f32;
            let g = rgba[idx + 1] as f32;
            let b = rgba[idx + 2] as f32;
            let a = rgba[idx + 3] as f32 / 255.0;
            let luma = (0.299 * r + 0.587 * g + 0.114 * b) * a + 36.0 * (1.0 - a);
            acc[gy][gx] += luma;
            counts[gy][gx] += 1;
            x += step_x;
        }
        y += step_y;
    }

    for gy in 0..32 {
        for gx in 0..32 {
            if counts[gy][gx] > 0 {
                acc[gy][gx] /= counts[gy][gx] as f32;
            }
        }
    }
    acc
}

fn dct_basis_8x32() -> &'static [[f32; 32]; 8] {
    static BASIS: OnceLock<[[f32; 32]; 8]> = OnceLock::new();
    BASIS.get_or_init(|| {
        let mut table = [[0.0f32; 32]; 8];
        for (u, row) in table.iter_mut().enumerate() {
            for (x, cell) in row.iter_mut().enumerate() {
                *cell = ((2.0 * x as f32 + 1.0) * u as f32 * PI / 64.0).cos();
            }
        }
        table
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::imageops::FilterType;
    use image::RgbaImage;

    fn make_synthetic_pattern(w: u32, h: u32, invert: bool) -> Vec<u8> {
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let fx = x as f32 / w as f32;
                let fy = y as f32 / h as f32;
                let mut v = ((fx * 180.0) + (if fx > 0.4 && fy < 0.6 { 70.0 } else { 0.0 }))
                    .clamp(0.0, 255.0) as u8;
                if invert {
                    v = 255 - v;
                }
                buf.extend_from_slice(&[v, v / 2, 255 - v, 255]);
            }
        }
        buf
    }

    #[test]
    fn test_exact_dedup_rejects_identical_bytes() {
        let mut reg = DedupRegistry::new();
        let data = b"identical-jpeg-stream-payload";
        assert!(reg.accept_raw_bytes(DedupMode::ExactOnly, data));
        assert!(!reg.accept_raw_bytes(DedupMode::ExactOnly, data));
    }

    #[test]
    fn test_visual_phash_catches_resized_copy_and_keeps_different_photo() {
        let orig_w = 240;
        let orig_h = 180;
        let orig_rgba = make_synthetic_pattern(orig_w, orig_h, false);

        let img = RgbaImage::from_raw(orig_w, orig_h, orig_rgba.clone()).unwrap();
        let resized = image::imageops::resize(&img, 96, 72, FilterType::Triangle);
        let resized_rgba = resized.into_raw();

        let different_rgba = make_synthetic_pattern(orig_w, orig_h, true);

        let mut reg = DedupRegistry::new();
        assert!(reg.accept_decoded_rgba(
            DedupMode::ExactAndVisual,
            &orig_rgba,
            orig_w,
            orig_h
        ));
        // Изменённая в размере копия того же кадра должна быть отклонена как визуальный дубликат
        assert!(!reg.accept_decoded_rgba(
            DedupMode::ExactAndVisual,
            &resized_rgba,
            96,
            72
        ));
        // Кадр с другим рисунком проходит фильтр
        assert!(reg.accept_decoded_rgba(
            DedupMode::ExactAndVisual,
            &different_rgba,
            orig_w,
            orig_h
        ));
    }
}
