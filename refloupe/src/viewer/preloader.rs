use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use iced::widget::image::Handle;

use crate::io::formats::decode_static_image;
use crate::io::source::MediaSource;
use crate::viewer::animation::{try_decode_animation, AnimatedSequence};

/// Радиус фоновой предзагрузки соседних кадров (`-2 ..= +2`).
pub const PRELOAD_RADIUS: usize = 2;
/// Максимальное окно удержания декодированных текстур в памяти вокруг текущего индекса.
const RETAIN_RADIUS: usize = 3;

/// Декодированное содержимое файла (статичное изображение или многокадровая анимация).
#[derive(Debug, Clone)]
pub enum DecodedContent {
    Static {
        width: u32,
        height: u32,
        handle: Handle,
    },
    Animated(AnimatedSequence),
}

impl DecodedContent {
    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            DecodedContent::Static { width, height, .. } => (*width, *height),
            DecodedContent::Animated(seq) => (seq.width, seq.height),
        }
    }
}

/// Полная карточка загруженного медиафайла для отображения в UI (с диска, из архива или из буфера).
#[derive(Debug, Clone)]
pub struct LoadedMedia {
    pub source: MediaSource,
    pub file_size_bytes: u64,
    pub content: DecodedContent,
}

/// Скользящий кэш предзагруженных кадров с защитой от устаревших задач (`generation_id`).
pub struct Preloader {
    cache: HashMap<MediaSource, LoadedMedia>,
    generation: Arc<AtomicU64>,
    retain_radius: usize,
}

impl Default for Preloader {
    fn default() -> Self {
        Self::new()
    }
}

impl Preloader {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            generation: Arc::new(AtomicU64::new(0)),
            retain_radius: RETAIN_RADIUS,
        }
    }

    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn generation_token(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    pub fn get(&self, source: &MediaSource) -> Option<&LoadedMedia> {
        self.cache.get(source)
    }

    pub fn insert(&mut self, media: LoadedMedia) {
        self.cache.insert(media.source.clone(), media);
    }

    pub fn set_retain_radius(&mut self, radius: usize) {
        self.retain_radius = radius.clamp(2, 16);
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    pub fn collect_embedded_ids(&self, out: &mut std::collections::HashSet<u64>) {
        for src in self.cache.keys() {
            if let Some(id) = src.embedded_id() {
                out.insert(id);
            }
        }
    }

    pub fn evict_outside_window(&mut self, sources: &[MediaSource], current_idx: usize) {
        if sources.is_empty() {
            self.cache.clear();
            return;
        }
        let start = current_idx.saturating_sub(self.retain_radius);
        let end = (current_idx + self.retain_radius).min(sources.len() - 1);
        let keep: std::collections::HashSet<&MediaSource> =
            sources[start..=end].iter().collect();

        self.cache.retain(|k, _| keep.contains(k));
    }

    pub fn missing_neighbors(&self, sources: &[MediaSource], current_idx: usize) -> Vec<MediaSource> {
        if sources.is_empty() {
            return Vec::new();
        }
        let mut targets = Vec::with_capacity(PRELOAD_RADIUS * 2);
        for offset in 1..=PRELOAD_RADIUS {
            if let Some(next_src) = sources.get(current_idx + offset) {
                if !self.cache.contains_key(next_src) {
                    targets.push(next_src.clone());
                }
            }
            if current_idx >= offset {
                if let Some(prev_src) = sources.get(current_idx - offset) {
                    if !self.cache.contains_key(prev_src) {
                        targets.push(prev_src.clone());
                    }
                }
            }
        }
        targets
    }
}

/// Декодирует любой `MediaSource` (файл на диске или запись внутри архива) в рабочем потоке.
pub fn decode_source_blocking(
    source: &MediaSource,
    expected_gen: u64,
    active_gen: &AtomicU64,
) -> anyhow::Result<Option<LoadedMedia>> {
    let is_cancelled = || active_gen.load(Ordering::Acquire) != expected_gen;

    if is_cancelled() {
        return Ok(None);
    }

    let bytes = source.read_bytes()?;
    let file_size_bytes = bytes.len() as u64;

    if is_cancelled() {
        return Ok(None);
    }

    let virtual_path = source.to_virtual_path();
    if let Some(anim_seq) = try_decode_animation(&virtual_path, &bytes, is_cancelled)? {
        return Ok(Some(LoadedMedia {
            source: source.clone(),
            file_size_bytes,
            content: DecodedContent::Animated(anim_seq),
        }));
    }

    let ext = source.extension_lower();
    let bmp = decode_static_image(&ext, &bytes)?;
    if is_cancelled() {
        return Ok(None);
    }

    let width = bmp.width;
    let height = bmp.height;
    let handle = bmp.into_handle();

    Ok(Some(LoadedMedia {
        source: source.clone(),
        file_size_bytes,
        content: DecodedContent::Static {
            width,
            height,
            handle,
        },
    }))
}
