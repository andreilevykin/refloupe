use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, Instant};

use iced::widget::image::Handle;
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, Frame};

/// Минимально допустимая задержка кадра (в старых GIF нулевая задержка означает 100 мс).
const MIN_FRAME_DELAY: Duration = Duration::from_millis(16);
const FALLBACK_ZERO_DELAY: Duration = Duration::from_millis(100);

/// Один декодированный кадр анимации в GPU-совместимом `Handle`.
#[derive(Debug, Clone)]
pub struct AnimFrame {
    pub handle: Handle,
    pub delay: Duration,
}

/// Набор кадров анимированного GIF или WebP.
#[derive(Debug, Clone)]
pub struct AnimatedSequence {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<AnimFrame>,
}

/// Состояние воспроизведения текущей открытой анимации на стороне UI.
#[derive(Debug, Clone)]
pub struct AnimationPlayer {
    pub sequence: AnimatedSequence,
    pub current_frame: usize,
    pub playing: bool,
    last_switch: Instant,
}

impl AnimationPlayer {
    pub fn new(sequence: AnimatedSequence) -> Self {
        Self {
            sequence,
            current_frame: 0,
            playing: true,
            last_switch: Instant::now(),
        }
    }

    pub fn frame_count(&self) -> usize {
        self.sequence.frames.len()
    }

    pub fn current_handle(&self) -> &Handle {
        &self.sequence.frames[self.current_frame].handle
    }

    pub fn toggle_play(&mut self) {
        self.playing = !self.playing;
        self.last_switch = Instant::now();
    }

    pub fn seek(&mut self, index: usize) {
        if !self.sequence.frames.is_empty() {
            self.current_frame = index.min(self.sequence.frames.len() - 1);
            self.last_switch = Instant::now();
        }
    }

    pub fn step_forward(&mut self) {
        self.playing = false;
        if !self.sequence.frames.is_empty() {
            self.current_frame = (self.current_frame + 1) % self.sequence.frames.len();
        }
    }

    pub fn step_backward(&mut self) {
        self.playing = false;
        if !self.sequence.frames.is_empty() {
            if self.current_frame == 0 {
                self.current_frame = self.sequence.frames.len() - 1;
            } else {
                self.current_frame -= 1;
            }
        }
    }

    /// Вызывается по таймеру `Subscription`; возвращает `true`, если кадр сменился.
    pub fn tick(&mut self, now: Instant) -> bool {
        if !self.playing || self.sequence.frames.len() <= 1 {
            return false;
        }
        let target_delay = self.sequence.frames[self.current_frame].delay;
        if now.saturating_duration_since(self.last_switch) >= target_delay {
            self.current_frame = (self.current_frame + 1) % self.sequence.frames.len();
            self.last_switch = now;
            true
        } else {
            false
        }
    }
}

/// Пытается декодировать байты файла как многокадровый GIF или анимированный WebP.
/// Если файл статичный (1 кадр) или другого формата, возвращает `Ok(None)`.
pub fn try_decode_animation<F>(
    path: &Path,
    bytes: &[u8],
    is_cancelled: F,
) -> anyhow::Result<Option<AnimatedSequence>>
where
    F: Fn() -> bool,
{
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "gif" => {
            let decoder = GifDecoder::new(Cursor::new(bytes))?;
            collect_animation_frames(decoder.into_frames(), is_cancelled)
        }
        "webp" => {
            let decoder = WebPDecoder::new(Cursor::new(bytes))?;
            if !decoder.has_animation() {
                return Ok(None);
            }
            collect_animation_frames(decoder.into_frames(), is_cancelled)
        }
        _ => Ok(None),
    }
}

fn collect_animation_frames<I, F>(
    frames_iter: I,
    is_cancelled: F,
) -> anyhow::Result<Option<AnimatedSequence>>
where
    I: Iterator<Item = image::ImageResult<Frame>>,
    F: Fn() -> bool,
{
    let mut frames = Vec::new();
    let mut dims = (0u32, 0u32);

    for frame_res in frames_iter {
        if is_cancelled() {
            anyhow::bail!("cancelled");
        }
        let frame = frame_res?;
        let raw_delay = Duration::from(frame.delay());
        let delay = if raw_delay < MIN_FRAME_DELAY {
            FALLBACK_ZERO_DELAY
        } else {
            raw_delay
        };
        let rgba = frame.into_buffer();
        if dims == (0, 0) {
            dims = rgba.dimensions();
        }
        let (w, h) = rgba.dimensions();
        let handle = Handle::from_rgba(w, h, rgba.into_raw());
        frames.push(AnimFrame { handle, delay });
    }

    if frames.len() <= 1 {
        return Ok(None);
    }

    Ok(Some(AnimatedSequence {
        width: dims.0,
        height: dims.1,
        frames,
    }))
}
