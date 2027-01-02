use std::collections::{HashMap, HashSet};

use glam::Vec2;

use crate::canvas::item::{CanvasItem, CanvasItemId};
use crate::io::source::MediaSource;

/// Стандартный отступ между картинками внутри одной сетки/кучки на холсте.
pub const DEFAULT_LAYOUT_GAP: f32 = 24.0;
/// Межгрупповой отступ между отдельными кучками разных папок и архивов.
pub const GROUP_LAYOUT_GAP: f32 = 180.0;
/// Максимальная начальная длинная сторона при импорте гигантских фото на холст (чтобы 8000px RAW не закрывал весь экран).
/// При экспорте математика плотности пикселей всё равно берёт 100% оригинальных пикселей без потери качества.
pub const INITIAL_MAX_DISPLAY_SIDE: f32 = 560.0;

/// Быстрые команды перестроения и нормализации размеров (PureRef-компоновка).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrangePreset {
    CompactGrid,
    GroupedBySource,
    HorizontalRow,
    VerticalColumn,
    MatchHeight,
    MatchWidth,
}

/// Возвращает стабильный ключ группы источника для раскладки «Кучками»:
/// - файлы с диска группируются по своей папке (каждая подпапка = отдельная кучка);
/// - каждый архив (`ZIP`/`7z`/`RAR`/`TAR`) — своя отдельная кучка;
/// - встроенные ресурсы сцены и буфер обмена образуют отдельные группы.
pub fn source_group_key(source: &MediaSource) -> String {
    match source {
        MediaSource::DiskFile(path) => {
            let parent = path
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/").to_ascii_lowercase())
                .unwrap_or_default();
            format!("dir:{}", parent)
        }
        MediaSource::ArchiveEntry { archive, .. } => {
            let norm = archive.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
            format!("arc:{}", norm)
        }
        MediaSource::Embedded { .. } => "embedded".to_string(),
        MediaSource::Clipboard { .. } => "clipboard".to_string(),
    }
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

/// Строит локальную сетку от начала координат `(0, 0)` и возвращает `(позиции, общий_размер_блока)`.
fn compute_local_grid_positions(sizes: &[Vec2], gap: f32) -> (Vec<Vec2>, Vec2) {
    if sizes.is_empty() {
        return (Vec::new(), Vec2::ZERO);
    }
    if sizes.len() == 1 {
        return (vec![Vec2::ZERO], sizes[0]);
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
    (local_positions, Vec2::new(total_max_w, total_h))
}

/// Строит сбалансированную сетку позиций вокруг `anchor_center` для пачки или архива новых изображений.
pub fn compute_drop_grid_positions(anchor_center: Vec2, sizes: &[Vec2], gap: f32) -> Vec<Vec2> {
    let (local_positions, total_size) = compute_local_grid_positions(sizes, gap);
    let block_offset = anchor_center - total_size * 0.5;
    local_positions
        .into_iter()
        .map(|pos| pos + block_offset)
        .collect()
}

/// Строит двухуровневую локальную раскладку «Кучками» от `(0, 0)` и возвращает `(позиции, общий_размер)`:
/// - если источник один (одна папка или один архив) — работает точно как компактная сетка без лишних отступов;
/// - если источников >= 2 — каждая папка/архив собирается в свою компактную кучку (`item_gap`),
///   а сами кучки раскладываются сбалансированной сеткой с межгрупповым зазором `group_gap`.
pub fn compute_grouped_drop_grid_local(
    sizes: &[Vec2],
    group_keys: &[String],
    item_gap: f32,
    group_gap: f32,
) -> (Vec<Vec2>, Vec2) {
    if sizes.is_empty() {
        return (Vec::new(), Vec2::ZERO);
    }
    if sizes.len() != group_keys.len() {
        return compute_local_grid_positions(sizes, item_gap);
    }

    let mut group_order: Vec<Vec<usize>> = Vec::new();
    let mut key_to_slot: HashMap<&str, usize> = HashMap::new();
    for (idx, key) in group_keys.iter().enumerate() {
        let slot = if let Some(&existing) = key_to_slot.get(key.as_str()) {
            existing
        } else {
            let new_slot = group_order.len();
            key_to_slot.insert(key.as_str(), new_slot);
            group_order.push(Vec::new());
            new_slot
        };
        group_order[slot].push(idx);
    }

    if group_order.len() <= 1 {
        return compute_local_grid_positions(sizes, item_gap);
    }

    let mut cluster_locals: Vec<Vec<Vec2>> = Vec::with_capacity(group_order.len());
    let mut cluster_bounds: Vec<Vec2> = Vec::with_capacity(group_order.len());

    for indices in &group_order {
        let sub_sizes: Vec<Vec2> = indices.iter().map(|&i| sizes[i]).collect();
        let (sub_pos, sub_size) = compute_local_grid_positions(&sub_sizes, item_gap);
        cluster_locals.push(sub_pos);
        cluster_bounds.push(sub_size);
    }

    let (cluster_origins, overall_size) = compute_local_grid_positions(&cluster_bounds, group_gap);
    let mut final_positions = vec![Vec2::ZERO; sizes.len()];

    for ((indices, local_positions), cluster_origin) in group_order
        .into_iter()
        .zip(cluster_locals)
        .zip(cluster_origins)
    {
        for (orig_idx, local_pos) in indices.into_iter().zip(local_positions) {
            final_positions[orig_idx] = cluster_origin + local_pos;
        }
    }

    (final_positions, overall_size)
}

/// Строит центрированную вокруг `anchor_center` раскладку «Кучками» по ключам групп.
pub fn compute_grouped_drop_grid_positions(
    anchor_center: Vec2,
    sizes: &[Vec2],
    group_keys: &[String],
    item_gap: f32,
    group_gap: f32,
) -> Vec<Vec2> {
    let (local_positions, overall_size) =
        compute_grouped_drop_grid_local(sizes, group_keys, item_gap, group_gap);
    let offset = anchor_center - overall_size * 0.5;
    local_positions.into_iter().map(|p| p + offset).collect()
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

        ArrangePreset::GroupedBySource => {
            let sizes: Vec<Vec2> = ordered.iter().map(|&idx| items[idx].size).collect();
            let keys: Vec<String> = ordered
                .iter()
                .map(|&idx| source_group_key(&items[idx].source))
                .collect();
            let positions = compute_grouped_drop_grid_positions(
                group_center,
                &sizes,
                &keys,
                gap,
                GROUP_LAYOUT_GAP,
            );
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
    use crate::io::formats::build_placeholder_lod;
    use std::path::PathBuf;
    use std::sync::Arc;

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

    #[test]
    fn test_grouped_drop_grid_separates_folders_and_archives_without_overlap() {
        let sizes = vec![
            Vec2::new(200.0, 150.0),
            Vec2::new(200.0, 150.0),
            Vec2::new(200.0, 150.0),
            Vec2::new(200.0, 150.0),
            Vec2::new(180.0, 180.0),
            Vec2::new(180.0, 180.0),
        ];
        let keys = vec![
            "dir:c:/refs/heads".to_string(),
            "dir:c:/refs/heads".to_string(),
            "dir:c:/refs/hands".to_string(),
            "dir:c:/refs/hands".to_string(),
            "arc:c:/refs/poses.zip".to_string(),
            "arc:c:/refs/poses.zip".to_string(),
        ];

        let positions = compute_grouped_drop_grid_positions(
            Vec2::ZERO,
            &sizes,
            &keys,
            DEFAULT_LAYOUT_GAP,
            GROUP_LAYOUT_GAP,
        );
        assert_eq!(positions.len(), 6);

        // 1. Никакие две карточки не пересекаются
        for i in 0..positions.len() {
            for j in (i + 1)..positions.len() {
                let a_min = positions[i];
                let a_max = a_min + sizes[i];
                let b_min = positions[j];
                let b_max = b_min + sizes[j];
                let overlaps =
                    a_max.x > b_min.x && a_min.x < b_max.x && a_max.y > b_min.y && a_min.y < b_max.y;
                assert!(!overlaps, "Grouped items {} and {} overlapped", i, j);
            }
        }

        // 2. Внутри кучки `heads` (0 и 1) зазор ровно `DEFAULT_LAYOUT_GAP` (24 px)
        let intra_gap = positions[1].x - (positions[0].x + sizes[0].x);
        assert!((intra_gap - DEFAULT_LAYOUT_GAP).abs() < 1e-3);

        // 3. Между кучкой `heads` (макс X = 1) и кучкой `hands` (мин X = 2) зазор >= GROUP_LAYOUT_GAP (180 px)
        let inter_gap_x = positions[2].x - (positions[1].x + sizes[1].x);
        assert!(inter_gap_x >= GROUP_LAYOUT_GAP - 1e-3);

        // 4. Один источник даёт идентичный результат с обычной компактной сеткой
        let same_keys = vec!["dir:c:/refs/only".to_string(); 4];
        let single_grouped = compute_grouped_drop_grid_positions(
            Vec2::new(50.0, 50.0),
            &sizes[..4],
            &same_keys,
            DEFAULT_LAYOUT_GAP,
            GROUP_LAYOUT_GAP,
        );
        let plain_grid =
            compute_drop_grid_positions(Vec2::new(50.0, 50.0), &sizes[..4], DEFAULT_LAYOUT_GAP);
        for (a, b) in single_grouped.iter().zip(plain_grid.iter()) {
            assert!((*a - *b).length() < 1e-3);
        }
    }

    #[test]
    fn test_arrange_preset_grouped_by_source_reclusters_scattered_items() {
        let lod = Arc::new(build_placeholder_lod());
        let mut items = vec![
            CanvasItem::new(
                1,
                MediaSource::DiskFile(PathBuf::from("C:/Art/FolderA/01.jpg")),
                Vec2::new(0.0, 0.0),
                Vec2::new(150.0, 150.0),
                (150, 150),
                1000,
                1,
                Arc::clone(&lod),
            ),
            CanvasItem::new(
                2,
                MediaSource::ArchiveEntry {
                    archive: PathBuf::from("C:/Art/pack.zip"),
                    entry: "sub/a.png".to_string(),
                },
                Vec2::new(180.0, 0.0),
                Vec2::new(150.0, 150.0),
                (150, 150),
                1000,
                2,
                Arc::clone(&lod),
            ),
            CanvasItem::new(
                3,
                MediaSource::DiskFile(PathBuf::from("C:/Art/FolderA/02.jpg")),
                Vec2::new(360.0, 0.0),
                Vec2::new(150.0, 150.0),
                (150, 150),
                1000,
                3,
                Arc::clone(&lod),
            ),
            CanvasItem::new(
                4,
                MediaSource::ArchiveEntry {
                    archive: PathBuf::from("C:/Art/pack.zip"),
                    entry: "other/b.png".to_string(),
                },
                Vec2::new(540.0, 0.0),
                Vec2::new(150.0, 150.0),
                (150, 150),
                1000,
                4,
                Arc::clone(&lod),
            ),
        ];

        let changed = apply_arrangement(
            &mut items,
            &HashSet::new(),
            ArrangePreset::GroupedBySource,
            DEFAULT_LAYOUT_GAP,
        );
        assert!(changed);

        // Фото 1 и 3 (из FolderA) собрались рядом в первую кучку, 2 и 4 (из pack.zip) — во вторую с зазором 180 px
        let gap_folder_a = (items[2].position.x - (items[0].position.x + items[0].size.x)).abs();
        assert!((gap_folder_a - DEFAULT_LAYOUT_GAP).abs() < 1e-3);

        let gap_between_clusters = items[1].position.x - (items[2].position.x + items[2].size.x);
        assert!(gap_between_clusters >= GROUP_LAYOUT_GAP - 1e-3);
    }
}
