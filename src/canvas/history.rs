use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use crate::canvas::annotations::{AnnotationId, AnnotationItem};
use crate::canvas::item::{CanvasItem, CanvasItemId};
use crate::io::dedup::DedupRegistry;

const MAX_UNDO_STEPS_SMALL: usize = 40;
const MAX_UNDO_STEPS_MEDIUM: usize = 20;
const MAX_UNDO_STEPS_LARGE: usize = 12;

/// Адаптивная глубина истории `Ctrl+Z`: на обычной доске держит 40 шагов,
/// а на гигантских сценах (> 1 500 карточек) бережёт оперативную память (12 шагов).
pub fn max_undo_steps_for_count(item_count: usize) -> usize {
    if item_count > 1_500 {
        MAX_UNDO_STEPS_LARGE
    } else if item_count > 500 {
        MAX_UNDO_STEPS_MEDIUM
    } else {
        MAX_UNDO_STEPS_SMALL
    }
}

/// Снимок состояния сцены холста (фотографии + весь слой пометок Miro + реестр анти-дублей).
/// Благодаря `Arc<LodPyramid>` внутри `CanvasItem` клонирование снимка копирует только координаты и счётчики ссылок,
/// не дублируя мегабайты пикселей в оперативной памяти.
#[derive(Debug, Clone)]
pub struct CanvasSnapshot {
    pub items: Vec<CanvasItem>,
    pub selected: HashSet<CanvasItemId>,
    pub annotations: Vec<AnnotationItem>,
    pub selected_annotations: HashSet<AnnotationId>,
    pub dedup_registry: Arc<DedupRegistry>,
}

impl CanvasSnapshot {
    pub fn capture(
        items: &[CanvasItem],
        selected: &HashSet<CanvasItemId>,
        annotations: &[AnnotationItem],
        selected_annotations: &HashSet<AnnotationId>,
        dedup_registry: &Arc<DedupRegistry>,
    ) -> Self {
        let mut lightweight_items = Vec::with_capacity(items.len());
        for item in items {
            let mut cloned = item.clone();
            // Не удерживаем в истории Undo/Redo временные GPU-текстуры 256px / 1024px / full-res / derived
            cloned.thumb_256 = None;
            cloned.thumb_256_loading = false;
            cloned.preview_1024 = None;
            cloned.preview_1024_loading = false;
            cloned.full_res = None;
            cloned.full_res_loading = false;
            cloned.derived_cache.clear();
            lightweight_items.push(cloned);
        }
        Self {
            items: lightweight_items,
            selected: selected.clone(),
            annotations: annotations.to_vec(),
            selected_annotations: selected_annotations.clone(),
            dedup_registry: Arc::clone(dedup_registry),
        }
    }
}

/// Двунаправленный стек истории `Ctrl+Z` / `Ctrl+Y` (объединяет фото, пометки и реестр дублей).
#[derive(Debug, Default, Clone)]
pub struct HistoryStack {
    undo_stack: VecDeque<CanvasSnapshot>,
    redo_stack: VecDeque<CanvasSnapshot>,
}

impl HistoryStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_before_change(
        &mut self,
        items: &[CanvasItem],
        selected: &HashSet<CanvasItemId>,
        annotations: &[AnnotationItem],
        selected_annotations: &HashSet<AnnotationId>,
        dedup_registry: &Arc<DedupRegistry>,
    ) {
        let cap = max_undo_steps_for_count(items.len());
        while self.undo_stack.len() >= cap {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(CanvasSnapshot::capture(
            items,
            selected,
            annotations,
            selected_annotations,
            dedup_registry,
        ));
        self.redo_stack.clear();
    }

    pub fn undo(
        &mut self,
        current_items: &[CanvasItem],
        current_selected: &HashSet<CanvasItemId>,
        current_annotations: &[AnnotationItem],
        current_selected_annotations: &HashSet<AnnotationId>,
        current_dedup_registry: &Arc<DedupRegistry>,
    ) -> Option<CanvasSnapshot> {
        let prev = self.undo_stack.pop_back()?;
        let cap = max_undo_steps_for_count(current_items.len());
        while self.redo_stack.len() >= cap {
            self.redo_stack.pop_front();
        }
        self.redo_stack.push_back(CanvasSnapshot::capture(
            current_items,
            current_selected,
            current_annotations,
            current_selected_annotations,
            current_dedup_registry,
        ));
        Some(prev)
    }

    pub fn redo(
        &mut self,
        current_items: &[CanvasItem],
        current_selected: &HashSet<CanvasItemId>,
        current_annotations: &[AnnotationItem],
        current_selected_annotations: &HashSet<AnnotationId>,
        current_dedup_registry: &Arc<DedupRegistry>,
    ) -> Option<CanvasSnapshot> {
        let next = self.redo_stack.pop_back()?;
        let cap = max_undo_steps_for_count(current_items.len());
        while self.undo_stack.len() >= cap {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(CanvasSnapshot::capture(
            current_items,
            current_selected,
            current_annotations,
            current_selected_annotations,
            current_dedup_registry,
        ));
        Some(next)
    }

    pub fn collect_embedded_ids(&self, out: &mut HashSet<u64>) {
        for snap in self.undo_stack.iter().chain(self.redo_stack.iter()) {
            for item in &snap.items {
                if let Some(id) = item.source.embedded_id() {
                    out.insert(id);
                }
            }
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn clear(&mut self) {
        self.undo_stack.clear();
        self.redo_stack.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::dedup::DedupMode;
    use crate::io::formats::{build_lod_pyramid, RgbaBitmap};
    use crate::io::source::MediaSource;
    use glam::Vec2;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[test]
    fn test_rotation_undo_redo_and_dedup_registry_restore() {
        let bmp = RgbaBitmap {
            width: 32,
            height: 16,
            rgba: vec![200; 32 * 16 * 4],
        };
        let lod = Arc::new(build_lod_pyramid(&bmp));
        let mut items = vec![CanvasItem::new(
            1,
            MediaSource::DiskFile(PathBuf::from("pose.png")),
            Vec2::new(100.0, 100.0),
            Vec2::new(320.0, 160.0),
            (320, 160),
            2048,
            1,
            lod,
        )];
        let selected = HashSet::from([1]);
        let annotations = Vec::new();
        let selected_anns = HashSet::new();
        let mut reg = Arc::new(DedupRegistry::new());

        let mut history = HistoryStack::new();
        // Записываем состояние до поворота (0°) и до добавления нового файла в реестр дублей
        history.record_before_change(&items, &selected, &annotations, &selected_anns, &reg);

        items[0].rotate_by_deg(90.0);
        assert!((items[0].rotation_deg - 90.0).abs() < 1e-3);
        assert!(Arc::make_mut(&mut reg).accept_raw_bytes(DedupMode::ExactOnly, b"new_imported_bytes"));

        // Ctrl + Z -> возвращает угол 0° и очищает реестр дублей от отменённого импорта
        let undone = history
            .undo(&items, &selected, &annotations, &selected_anns, &reg)
            .unwrap();
        items = undone.items;
        reg = undone.dedup_registry;
        assert!(items[0].rotation_deg.abs() < 1e-3);
        assert!(Arc::make_mut(&mut reg).accept_raw_bytes(DedupMode::ExactOnly, b"new_imported_bytes"));

        // Ctrl + Y -> возвращает угол 90°
        let redone = history
            .redo(&items, &selected, &annotations, &selected_anns, &reg)
            .unwrap();
        items = redone.items;
        assert!((items[0].rotation_deg - 90.0).abs() < 1e-3);
    }

    #[test]
    fn test_adaptive_undo_depth_scales_down_for_huge_scenes() {
        assert_eq!(max_undo_steps_for_count(100), 40);
        assert_eq!(max_undo_steps_for_count(800), 20);
        assert_eq!(max_undo_steps_for_count(3000), 12);
    }

    #[test]
    fn test_redo_stack_respects_adaptive_cap() {
        let bmp = RgbaBitmap {
            width: 8,
            height: 8,
            rgba: vec![180; 8 * 8 * 4],
        };
        let lod = Arc::new(build_lod_pyramid(&bmp));
        let items = vec![CanvasItem::new(
            1,
            MediaSource::DiskFile(PathBuf::from("cap.png")),
            Vec2::ZERO,
            Vec2::new(64.0, 64.0),
            (64, 64),
            512,
            1,
            lod,
        )];
        let selected = HashSet::new();
        let anns = Vec::new();
        let sel_anns = HashSet::new();
        let reg = Arc::new(DedupRegistry::new());
        let mut history = HistoryStack::new();

        // Кладём 45 снимков -> undo_stack ограничен 40; откатываем все 40 -> redo_stack также <= 40
        for _ in 0..45 {
            history.record_before_change(&items, &selected, &anns, &sel_anns, &reg);
        }
        assert_eq!(history.undo_stack.len(), MAX_UNDO_STEPS_SMALL);

        let mut undone = 0usize;
        while history.undo(&items, &selected, &anns, &sel_anns, &reg).is_some() {
            undone += 1;
        }
        assert_eq!(undone, MAX_UNDO_STEPS_SMALL);
        assert!(history.redo_stack.len() <= MAX_UNDO_STEPS_SMALL);
    }
}
