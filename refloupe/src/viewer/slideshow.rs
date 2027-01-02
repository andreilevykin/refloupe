use std::time::{Duration, Instant};

use rand::seq::SliceRandom;

/// Контроллер слайд-шоу (последовательный обход или случайный порядок без повторов за цикл).
#[derive(Debug, Clone)]
pub struct SlideshowController {
    pub active: bool,
    pub shuffle: bool,
    pub interval_secs: u64,
    last_advance: Instant,
    shuffle_deck: Vec<usize>,
}

impl Default for SlideshowController {
    fn default() -> Self {
        Self {
            active: false,
            shuffle: false,
            interval_secs: 5,
            last_advance: Instant::now(),
            shuffle_deck: Vec::new(),
        }
    }
}

impl SlideshowController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn toggle(&mut self) {
        self.active = !self.active;
        self.last_advance = Instant::now();
        if !self.active {
            self.shuffle_deck.clear();
        }
    }

    pub fn stop(&mut self) {
        self.active = false;
        self.shuffle_deck.clear();
    }

    pub fn set_interval_secs(&mut self, secs: u64) {
        self.interval_secs = secs.clamp(1, 120);
        self.last_advance = Instant::now();
    }

    pub fn toggle_shuffle(&mut self) {
        self.shuffle = !self.shuffle;
        self.shuffle_deck.clear();
    }

    /// Проверяет таймер и возвращает индекс следующего файла, если пора переключить кадр.
    pub fn poll_next_index(
        &mut self,
        now: Instant,
        current_index: usize,
        total_files: usize,
    ) -> Option<usize> {
        if !self.active || total_files <= 1 {
            return None;
        }

        let interval = Duration::from_secs(self.interval_secs);
        if now.saturating_duration_since(self.last_advance) < interval {
            return None;
        }

        self.last_advance = now;

        if !self.shuffle {
            Some((current_index + 1) % total_files)
        } else {
            if self.shuffle_deck.is_empty() {
                let mut indices: Vec<usize> = (0..total_files)
                    .filter(|&idx| idx != current_index)
                    .collect();
                indices.shuffle(&mut rand::thread_rng());
                self.shuffle_deck = indices;
            }
            self.shuffle_deck.pop()
        }
    }
}
