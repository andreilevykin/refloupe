use std::collections::HashSet;

use glam::Vec2;

use crate::canvas::item::{CanvasItem, CanvasItemId};

/// Стандартный отступ между картинками при авто-раскладке на холсте.
pub const DEFAULT_LAYOUT_GAP: f32 = 24.0;
/// Максимальная начальная длинная сторона при импорте гигантских фото на холст (чтобы 8000px RAW не закрывал весь экран).
/// При экспорте математика плотности пикселей всё равно берёт 100% оригинальных пикселей без потери качества.
pub const INITIAL_MAX_DISPLAY_SIDE: f32 = 560.0;

/// Быстрые команды перестроения и нормализации размеров (PureRef-компоновка).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrangePreset {
    CompactGrid,
    HorizontalRow,
    VerticalColumn,
    MatchHeight,
    MatchWidth,
}

/// Рассчитывает удобный начальный размер карточки на холсте с сохранением точных пропорций оригинала.
pub fn initial_canvas_display_size(orig_w: u32, orig_h: u32) -> Vec2 {
    let w = orig_w.max(1) as f32;
    let h = orig_h.max(1) as f32;
    let max_side = w.max(h);
    if max_side <= INITIAL_MAX_DISPLAY_SIDE {
        Vec2::new(w, h)
    } else {
        let scale = INITIAL_MAX_DISPLAY_SIDE / max_side;
        Vec2::new((w * scale).round().max(16.0), (h * scale).round().max(16.0))
    }
}

/// Строит сбалансированную сетку позиций вокруг `anchor_center` для пачки или архива новых изображений.
pub fn compute_drop_grid_positions(anchor_center: Vec2, sizes: &[Vec2], gap: f32) -> Vec<Vec2> {
    if sizes.is_empty() {
        return Vec::new();
    }
    if sizes.len() == 1 {
        return vec![anchor_center - sizes[0] * 0.5];
    }

    let cols = (sizes.len() as f32).sqrt().ceil().max(1.0) as usize;
    let mut local_positions = Vec::with_capacity(sizes.len());

    let mut cursor_y = 0.0f32;
    let mut total_max_w = 0.0f32;

    for row_chunk in sizes.chunks(cols) {
        let mut cursor_x = 0.0f32;
        let mut row_height = 0.0f32;

        for sz in row_chunk {
            local_positions.push(Vec2::new(cursor_x, cursor_y));
            cursor_x += sz.x + gap;
            row_height = row_height.max(sz.y);
        }

        let row_w = (cursor_x - gap).max(0.0);
        total_max_w = total_max_w.max(row_w);
        cursor_y += row_height + gap;
    }

    let total_h = (cursor_y - gap).max(0.0);
    let block_offset = anchor_center - Vec2::new(total_max_w, total_h) * 0.5;

    local_positions
        .into_iter()
        .map(|pos| pos + block_offset)
        .collect()
}

/// Применяет выбранный пресет выравнивания/нормализации к выделенным объектам (или ко всему холсту, если выделено < 2).
pub fn apply_arrangement(
    items: &mut [CanvasItem],
    selected: &HashSet<CanvasItemId>,
    preset: ArrangePreset,
    gap: f32,
) -> bool {
    let target_indices: Vec<usize> = if selected.len() >= 2 {
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| selected.contains(&item.id))
            .map(|(i, _)| i)
            .collect()
    } else {
        (0..items.len()).collect()
    };

    if target_indices.len() < 2 {
        return false;
    }

    // Сохраняем визуальный порядок (сверху вниз, слева направо) для предсказуемой раскладки
    let mut ordered = target_indices;
    ordered.sort_by(|&ia, &ib| {
        let a = &items[ia];
        let b = &items[ib];
        let row_bucket_a = (a.position.y / 64.0).round() as i64;
        let row_bucket_b = (b.position.y / 64.0).round() as i64;
        row_bucket_a
            .cmp(&row_bucket_b)
            .then_with(|| a.position.x.partial_cmp(&b.position.x).unwrap_or(std::cmp::Ordering::Equal))
    });

    // Общий центр группы остаётся на месте, чтобы картинки не «улетали» из поля зрения
    let (group_min, group_max) = subset_bounds(items, &ordered);
    let group_center = (group_min + group_max) * 0.5;

    match preset {
        ArrangePreset::CompactGrid => {
            let sizes: Vec<Vec2> = ordered.iter().map(|&idx| items[idx].size).collect();
            let positions = compute_drop_grid_positions(group_center, &sizes, gap);
            for (&idx, pos) in ordered.iter().zip(positions) {
                items[idx].position = pos;
            }
        }

        ArrangePreset::HorizontalRow => {
            let total_w: f32 = ordered.iter().map(|&idx| items[idx].size.x).sum::<f32>()
                + gap * (ordered.len().saturating_sub(1) as f32);
            let mut x = group_center.x - total_w * 0.5;
            for &idx in &ordered {
                let sz = items[idx].size;
                items[idx].position = Vec2::new(x, group_center.y - sz.y * 0.5);
                x += sz.x + gap;
            }
        }

        ArrangePreset::VerticalColumn => {
            let total_h: f32 = ordered.iter().map(|&idx| items[idx].size.y).sum::<f32>()
                + gap * (ordered.len().saturating_sub(1) as f32);
            let mut y = group_center.y - total_h * 0.5;
            for &idx in &ordered {
                let sz = items[idx].size;
                items[idx].position = Vec2::new(group_center.x - sz.x * 0.5, y);
                y += sz.y + gap;
            }
        }

        ArrangePreset::MatchHeight => {
            let avg_h = ordered.iter().map(|&idx| items[idx].size.y).sum::<f32>()
                / (ordered.len() as f32);
            let target_h = avg_h.max(32.0);
            for &idx in &ordered {
                let aspect = items[idx].aspect_ratio();
                let pos = items[idx].position;
                items[idx].set_size_proportional(pos, Vec2::new((target_h * aspect).max(16.0), target_h));
            }
            // Сразу аккуратно выстраиваем выровненные по высоте фото в ряд без наложений
            let total_w: f32 = ordered.iter().map(|&idx| items[idx].size.x).sum::<f32>()
                + gap * (ordered.len().saturating_sub(1) as f32);
            let mut x = group_center.x - total_w * 0.5;
            for &idx in &ordered {
                let sz = items[idx].size;
                items[idx].position = Vec2::new(x, group_center.y - sz.y * 0.5);
                x += sz.x + gap;
            }
        }

        ArrangePreset::MatchWidth => {
            let avg_w = ordered.iter().map(|&idx| items[idx].size.x).sum::<f32>()
                / (ordered.len() as f32);
            let target_w = avg_w.max(32.0);
            for &idx in &ordered {
                let aspect = items[idx].aspect_ratio().max(1e-3);
                let pos = items[idx].position;
                items[idx].set_size_proportional(pos, Vec2::new(target_w, (target_w / aspect).max(16.0)));
            }
            let total_h: f32 = ordered.iter().map(|&idx| items[idx].size.y).sum::<f32>()
                + gap * (ordered.len().saturating_sub(1) as f32);
            let mut y = group_center.y - total_h * 0.5;
            for &idx in &ordered {
                let sz = items[idx].size;
                items[idx].position = Vec2::new(group_center.x - sz.x * 0.5, y);
                y += sz.y + gap;
            }
        }
    }

    true
}

fn subset_bounds(items: &[CanvasItem], indices: &[usize]) -> (Vec2, Vec2) {
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    for &idx in indices {
        let (imin, imax) = items[idx].aabb();
        min = min.min(imin);
        max = max.max(imax);
    }
    (min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_grid_positions_do_not_overlap() {
        let sizes = vec![
            Vec2::new(200.0, 150.0),
            Vec2::new(300.0, 200.0),
            Vec2::new(180.0, 180.0),
            Vec2::new(240.0, 160.0),
        ];
        let positions = compute_drop_grid_positions(Vec2::ZERO, &sizes, 20.0);
        assert_eq!(positions.len(), 4);

        for i in 0..positions.len() {
            for j in (i + 1)..positions.len() {
                let a_min = positions[i];
                let a_max = a_min + sizes[i];
                let b_min = positions[j];
                let b_max = b_min + sizes[j];

                let overlaps =
                    a_max.x > b_min.x && a_min.x < b_max.x && a_max.y > b_min.y && a_min.y < b_max.y;
                assert!(!overlaps, "Items {} and {} overlapped", i, j);
            }
        }
    }
}
