use std::collections::HashSet;

use glam::Vec2;
use rstar::{RTree, RTreeObject, AABB};

use crate::canvas::item::{CanvasItem, CanvasItemId};

/// Радиус срабатывания магнитного притягивания в экранных пикселях (одинаково ощущается на любом зуме).
pub const SNAP_THRESHOLD_SCREEN_PX: f32 = 9.0;
/// Максимальный радиус поиска соседних карточек в мировых единицах (относительно размера перетаскиваемого блока).
const NEIGHBOR_SEARCH_MULTIPLIER: f32 = 4.5;

/// Тип визуальной направляющей для отрисовки поверх холста (в стиле Miro / Figma / draw.io).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SnapGuideKind {
    /// Точный стык «грань к грани» без щели (для бесшовной склейки панелей 2×2 и коллажей).
    SeamlessAbutment,
    /// Выравнивание по краям или центрам соседних изображений.
    Alignment,
}

/// Линия-направляющая выравнивания в мировых координатах холста.
#[derive(Debug, Clone)]
pub struct SnapGuideLine {
    pub start: Vec2,
    pub end: Vec2,
    pub kind: SnapGuideKind,
}

/// Размерная засечка равного интервала между соседними карточками (`|← gap →|`).
#[derive(Debug, Clone)]
pub struct EqualGapIndicator {
    pub start: Vec2,
    pub end: Vec2,
}

/// Результат расчёта магнитной коррекции позиции перетаскиваемой группы.
#[derive(Debug, Clone, Default)]
pub struct SnapSolution {
    /// Насколько магнит сдвинул позицию относительно сырого положения курсора.
    pub correction: Vec2,
    pub guides: Vec<SnapGuideLine>,
    pub gap_indicators: Vec<EqualGapIndicator>,
}

#[derive(Debug, Clone)]
struct SpatialNeighbor {
    id: CanvasItemId,
    min: Vec2,
    max: Vec2,
}

impl SpatialNeighbor {
    fn center(&self) -> Vec2 {
        (self.min + self.max) * 0.5
    }
}

impl RTreeObject for SpatialNeighbor {
    type Envelope = AABB<[f32; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners([self.min.x, self.min.y], [self.max.x, self.max.y])
    }
}

/// Пространственный индекс магнитного выравнивания на базе R-дерева (`rstar`).
#[derive(Debug, Default, Clone)]
pub struct MagneticSnapIndex {
    tree: RTree<SpatialNeighbor>,
    count: usize,
}

impl MagneticSnapIndex {
    /// Строит быстрый R-Tree индекс по всем невыделенным объектам холста в начале перетаскивания (`O(N log N)`).
    pub fn build_for_static_items(
        items: &[CanvasItem],
        moving_ids: &HashSet<CanvasItemId>,
    ) -> Self {
        let static_nodes: Vec<SpatialNeighbor> = items
            .iter()
            .filter(|it| !moving_ids.contains(&it.id))
            .map(|it| {
                let (min, max) = it.aabb();
                SpatialNeighbor {
                    id: it.id,
                    min,
                    max,
                }
            })
            .collect();

        let count = static_nodes.len();
        Self {
            tree: RTree::bulk_load(static_nodes),
            count,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Вычисляет магнитное прилипание для перетаскиваемого блока `(proposed_min, moving_size)` при текущем `camera_zoom`.
    pub fn solve_snap(
        &self,
        proposed_min: Vec2,
        moving_size: Vec2,
        camera_zoom: f32,
    ) -> SnapSolution {
        let proposed_max = proposed_min + moving_size;
        let proposed_center = (proposed_min + proposed_max) * 0.5;
        let threshold_world = SNAP_THRESHOLD_SCREEN_PX / camera_zoom.max(0.02);

        if self.is_empty() {
            return SnapSolution {
                correction: Vec2::ZERO,
                guides: Vec::new(),
                gap_indicators: Vec::new(),
            };
        }

        // Ограничиваем выборку из R-Tree окрестностью перетаскиваемого блока + видимого радиуса
        let reach = moving_size.x.max(moving_size.y).max(600.0) * NEIGHBOR_SEARCH_MULTIPLIER
            + threshold_world * 8.0;
        let query_box = AABB::from_corners(
            [proposed_min.x - reach, proposed_min.y - reach],
            [proposed_max.x + reach, proposed_max.y + reach],
        );

        let mut neighbors: Vec<&SpatialNeighbor> =
            self.tree.locate_in_envelope_intersecting(&query_box).collect();

        if neighbors.is_empty() {
            return SnapSolution {
                correction: Vec2::ZERO,
                guides: Vec::new(),
                gap_indicators: Vec::new(),
            };
        }

        // Сортируем соседей по расстоянию до центра перетаскиваемого объекта, чтобы приоритет имели ближайшие фото
        neighbors.sort_by(|a, b| {
            let da = (a.center() - proposed_center).length_squared();
            let db = (b.center() - proposed_center).length_squared();
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        });
        if neighbors.len() > 24 {
            neighbors.truncate(24);
        }

        // --- 1. Поиск лучшего прилипания по оси X (стык грань-к-грани, края, центры) ---
        let mut best_dx: Option<(f32, f32, SnapGuideLine)> = None; // (abs_dist, delta_x, guide)

        for nb in &neighbors {
            let nb_center = nb.center();
            let y_span_min = proposed_min.y.min(nb.min.y);
            let y_span_max = proposed_max.y.max(nb.max.y);

            // (а) Бесшовный стык грань-к-грани (левая к правой соседа, правая к левой соседа)
            let seamless_x = [
                (nb.max.x - proposed_min.x, nb.max.x),
                (nb.min.x - proposed_max.x, nb.min.x),
            ];
            for (dx, line_x) in seamless_x {
                // Слегка повышаем приоритет стыка без зазора (вес 0.85), если фото пересекаются по высоте
                let y_overlaps = proposed_max.y >= nb.min.y - threshold_world * 3.0
                    && proposed_min.y <= nb.max.y + threshold_world * 3.0;
                let dist = dx.abs();
                let score = if y_overlaps { dist * 0.85 } else { dist };
                if dist <= threshold_world
                    && best_dx.as_ref().map_or(true, |(best_s, _, _)| score < *best_s)
                {
                    best_dx = Some((
                        score,
                        dx,
                        SnapGuideLine {
                            start: Vec2::new(line_x, y_span_min),
                            end: Vec2::new(line_x, y_span_max),
                            kind: SnapGuideKind::SeamlessAbutment,
                        },
                    ));
                }
            }

            // (б) Выравнивание левый-левый, правый-правый, центр-центр
            let align_x = [
                (nb.min.x - proposed_min.x, nb.min.x),
                (nb.max.x - proposed_max.x, nb.max.x),
                (nb_center.x - proposed_center.x, nb_center.x),
            ];
            for (dx, line_x) in align_x {
                let dist = dx.abs();
                if dist <= threshold_world
                    && best_dx.as_ref().map_or(true, |(best_s, _, _)| dist < *best_s)
                {
                    best_dx = Some((
                        dist,
                        dx,
                        SnapGuideLine {
                            start: Vec2::new(line_x, y_span_min),
                            end: Vec2::new(line_x, y_span_max),
                            kind: SnapGuideKind::Alignment,
                        },
                    ));
                }
            }
        }

        // --- 2. Поиск лучшего прилипания по оси Y (стык грань-к-грани, края, центры) ---
        let mut best_dy: Option<(f32, f32, SnapGuideLine)> = None;

        for nb in &neighbors {
            let nb_center = nb.center();
            let x_span_min = proposed_min.x.min(nb.min.x);
            let x_span_max = proposed_max.x.max(nb.max.x);

            let seamless_y = [
                (nb.max.y - proposed_min.y, nb.max.y),
                (nb.min.y - proposed_max.y, nb.min.y),
            ];
            for (dy, line_y) in seamless_y {
                let x_overlaps = proposed_max.x >= nb.min.x - threshold_world * 3.0
                    && proposed_min.x <= nb.max.x + threshold_world * 3.0;
                let dist = dy.abs();
                let score = if x_overlaps { dist * 0.85 } else { dist };
                if dist <= threshold_world
                    && best_dy.as_ref().map_or(true, |(best_s, _, _)| score < *best_s)
                {
                    best_dy = Some((
                        score,
                        dy,
                        SnapGuideLine {
                            start: Vec2::new(x_span_min, line_y),
                            end: Vec2::new(x_span_max, line_y),
                            kind: SnapGuideKind::SeamlessAbutment,
                        },
                    ));
                }
            }

            let align_y = [
                (nb.min.y - proposed_min.y, nb.min.y),
                (nb.max.y - proposed_max.y, nb.max.y),
                (nb_center.y - proposed_center.y, nb_center.y),
            ];
            for (dy, line_y) in align_y {
                let dist = dy.abs();
                if dist <= threshold_world
                    && best_dy.as_ref().map_or(true, |(best_s, _, _)| dist < *best_s)
                {
                    best_dy = Some((
                        dist,
                        dy,
                        SnapGuideLine {
                            start: Vec2::new(x_span_min, line_y),
                            end: Vec2::new(x_span_max, line_y),
                            kind: SnapGuideKind::Alignment,
                        },
                    ));
                }
            }
        }

        let mut gap_indicators = Vec::new();
        let mut guides = Vec::new();

        // --- 3. Равные отступы между 3+ картинками по X (если ещё не прилипли сильнее к грани) ---
        let mut final_dx = best_dx.as_ref().map(|(_, dx, _)| *dx).unwrap_or(0.0);
        if best_dx.is_none() {
            if let Some((eq_dx, eq_gaps)) =
                solve_equal_spacing_x(&neighbors, proposed_min, moving_size, threshold_world)
            {
                final_dx = eq_dx;
                gap_indicators.extend(eq_gaps);
            }
        }

        // --- 4. Равные отступы между 3+ картинками по Y ---
        let mut final_dy = best_dy.as_ref().map(|(_, dy, _)| *dy).unwrap_or(0.0);
        if best_dy.is_none() {
            if let Some((eq_dy, eq_gaps)) =
                solve_equal_spacing_y(&neighbors, proposed_min, moving_size, threshold_world)
            {
                final_dy = eq_dy;
                gap_indicators.extend(eq_gaps);
            }
        }

        if let Some((_, _, mut gx)) = best_dx {
            gx.start.y = gx.start.y.min(proposed_min.y + final_dy);
            gx.end.y = gx.end.y.max(proposed_max.y + final_dy);
            guides.push(gx);
        }
        if let Some((_, _, mut gy)) = best_dy {
            gy.start.x = gy.start.x.min(proposed_min.x + final_dx);
            gy.end.x = gy.end.x.max(proposed_max.x + final_dx);
            guides.push(gy);
        }

        let correction = Vec2::new(final_dx, final_dy);
        SnapSolution {
            correction,
            guides,
            gap_indicators,
        }
    }
}

/// Проверяет, образует ли перетаскиваемая карточка равный горизонтальный интервал с парой соседей в том же ряду.
fn solve_equal_spacing_x(
    neighbors: &[&SpatialNeighbor],
    proposed_min: Vec2,
    moving_size: Vec2,
    threshold: f32,
) -> Option<(f32, Vec<EqualGapIndicator>)> {
    let proposed_max = proposed_min + moving_size;
    // Отбираем соседей, пересекающихся по вертикальной полосе с перетаскиваемым объектом
    let mut row_nbs: Vec<&SpatialNeighbor> = neighbors
        .iter()
        .copied()
        .filter(|nb| nb.max.y >= proposed_min.y && nb.min.y <= proposed_max.y)
        .collect();

    if row_nbs.len() < 2 {
        return None;
    }
    row_nbs.sort_by(|a, b| a.min.x.partial_cmp(&b.min.x).unwrap_or(std::cmp::Ordering::Equal));

    let mid_y = (proposed_min.y + proposed_max.y) * 0.5;
    let mut best: Option<(f32, f32, Vec<EqualGapIndicator>)> = None;

    for pair in row_nbs.windows(2) {
        let left = pair[0];
        let right = pair[1];
        if left.id == right.id {
            continue;
        }
        let existing_gap = right.min.x - left.max.x;
        if existing_gap < 0.0 {
            continue;
        }

        // Вариант А: карточка справа от пары (`left` --gap-- `right` --gap-- `moving`)
        let target_right_min_x = right.max.x + existing_gap;
        let dx_right = target_right_min_x - proposed_min.x;
        if dx_right.abs() <= threshold
            && best.as_ref().map_or(true, |(d, _, _)| dx_right.abs() < *d)
        {
            best = Some((
                dx_right.abs(),
                dx_right,
                vec![
                    EqualGapIndicator {
                        start: Vec2::new(left.max.x, mid_y),
                        end: Vec2::new(right.min.x, mid_y),
                    },
                    EqualGapIndicator {
                        start: Vec2::new(right.max.x, mid_y),
                        end: Vec2::new(target_right_min_x, mid_y),
                    },
                ],
            ));
        }

        // Вариант Б: карточка слева от пары (`moving` --gap-- `left` --gap-- `right`)
        let target_left_min_x = left.min.x - existing_gap - moving_size.x;
        let dx_left = target_left_min_x - proposed_min.x;
        if dx_left.abs() <= threshold
            && best.as_ref().map_or(true, |(d, _, _)| dx_left.abs() < *d)
        {
            best = Some((
                dx_left.abs(),
                dx_left,
                vec![
                    EqualGapIndicator {
                        start: Vec2::new(target_left_min_x + moving_size.x, mid_y),
                        end: Vec2::new(left.min.x, mid_y),
                    },
                    EqualGapIndicator {
                        start: Vec2::new(left.max.x, mid_y),
                        end: Vec2::new(right.min.x, mid_y),
                    },
                ],
            ));
        }

        // Вариант В: карточка ровно посередине между `left` и `right`
        let free_between = right.min.x - left.max.x - moving_size.x;
        if free_between >= 0.0 {
            let half_gap = free_between * 0.5;
            let target_mid_min_x = left.max.x + half_gap;
            let dx_mid = target_mid_min_x - proposed_min.x;
            if dx_mid.abs() <= threshold
                && best.as_ref().map_or(true, |(d, _, _)| dx_mid.abs() < *d)
            {
                best = Some((
                    dx_mid.abs(),
                    dx_mid,
                    vec![
                        EqualGapIndicator {
                            start: Vec2::new(left.max.x, mid_y),
                            end: Vec2::new(target_mid_min_x, mid_y),
                        },
                        EqualGapIndicator {
                            start: Vec2::new(target_mid_min_x + moving_size.x, mid_y),
                            end: Vec2::new(right.min.x, mid_y),
                        },
                    ],
                ));
            }
        }
    }

    best.map(|(_, dx, ind)| (dx, ind))
}

/// Проверяет равный вертикальный интервал между 3+ карточками в одной колонке.
fn solve_equal_spacing_y(
    neighbors: &[&SpatialNeighbor],
    proposed_min: Vec2,
    moving_size: Vec2,
    threshold: f32,
) -> Option<(f32, Vec<EqualGapIndicator>)> {
    let proposed_max = proposed_min + moving_size;
    let mut col_nbs: Vec<&SpatialNeighbor> = neighbors
        .iter()
        .copied()
        .filter(|nb| nb.max.x >= proposed_min.x && nb.min.x <= proposed_max.x)
        .collect();

    if col_nbs.len() < 2 {
        return None;
    }
    col_nbs.sort_by(|a, b| a.min.y.partial_cmp(&b.min.y).unwrap_or(std::cmp::Ordering::Equal));

    let mid_x = (proposed_min.x + proposed_max.x) * 0.5;
    let mut best: Option<(f32, f32, Vec<EqualGapIndicator>)> = None;

    for pair in col_nbs.windows(2) {
        let top = pair[0];
        let bottom = pair[1];
        if top.id == bottom.id {
            continue;
        }
        let existing_gap = bottom.min.y - top.max.y;
        if existing_gap < 0.0 {
            continue;
        }

        // Вариант А: снизу от пары
        let target_bottom_min_y = bottom.max.y + existing_gap;
        let dy_down = target_bottom_min_y - proposed_min.y;
        if dy_down.abs() <= threshold
            && best.as_ref().map_or(true, |(d, _, _)| dy_down.abs() < *d)
        {
            best = Some((
                dy_down.abs(),
                dy_down,
                vec![
                    EqualGapIndicator {
                        start: Vec2::new(mid_x, top.max.y),
                        end: Vec2::new(mid_x, bottom.min.y),
                    },
                    EqualGapIndicator {
                        start: Vec2::new(mid_x, bottom.max.y),
                        end: Vec2::new(mid_x, target_bottom_min_y),
                    },
                ],
            ));
        }

        // Вариант Б: сверху от пары
        let target_top_min_y = top.min.y - existing_gap - moving_size.y;
        let dy_up = target_top_min_y - proposed_min.y;
        if dy_up.abs() <= threshold
            && best.as_ref().map_or(true, |(d, _, _)| dy_up.abs() < *d)
        {
            best = Some((
                dy_up.abs(),
                dy_up,
                vec![
                    EqualGapIndicator {
                        start: Vec2::new(mid_x, target_top_min_y + moving_size.y),
                        end: Vec2::new(mid_x, top.min.y),
                    },
                    EqualGapIndicator {
                        start: Vec2::new(mid_x, top.max.y),
                        end: Vec2::new(mid_x, bottom.min.y),
                    },
                ],
            ));
        }

        // Вариант В: посередине между `top` и `bottom`
        let free_between = bottom.min.y - top.max.y - moving_size.y;
        if free_between >= 0.0 {
            let half_gap = free_between * 0.5;
            let target_mid_min_y = top.max.y + half_gap;
            let dy_mid = target_mid_min_y - proposed_min.y;
            if dy_mid.abs() <= threshold
                && best.as_ref().map_or(true, |(d, _, _)| dy_mid.abs() < *d)
            {
                best = Some((
                    dy_mid.abs(),
                    dy_mid,
                    vec![
                        EqualGapIndicator {
                            start: Vec2::new(mid_x, top.max.y),
                            end: Vec2::new(mid_x, target_mid_min_y),
                        },
                        EqualGapIndicator {
                            start: Vec2::new(mid_x, target_mid_min_y + moving_size.y),
                            end: Vec2::new(mid_x, bottom.min.y),
                        },
                    ],
                ));
            }
        }
    }

    best.map(|(_, dy, ind)| (dy, ind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::formats::{build_lod_pyramid, RgbaBitmap};
    use crate::io::source::MediaSource;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn make_item(id: u64, pos: Vec2, size: Vec2) -> CanvasItem {
        let bmp = RgbaBitmap {
            width: 16,
            height: 16,
            rgba: vec![255; 16 * 16 * 4],
        };
        let lod = Arc::new(build_lod_pyramid(&bmp));
        CanvasItem::new(
            id,
            MediaSource::DiskFile(PathBuf::from("a.png")),
            pos,
            size,
            (1000, 1000),
            1024,
            id as i64,
            lod,
        )
    }

    #[test]
    fn test_seamless_edge_to_edge_zero_gap_snap() {
        let items = vec![
            make_item(1, Vec2::new(0.0, 0.0), Vec2::new(200.0, 200.0)),
            make_item(2, Vec2::new(205.0, 3.0), Vec2::new(200.0, 200.0)),
        ];
        let moving = HashSet::from([2]);
        let index = MagneticSnapIndex::build_for_static_items(&items, &moving);

        let sol = index.solve_snap(Vec2::new(205.0, 3.0), Vec2::new(200.0, 200.0), 1.0);
        let snapped = Vec2::new(205.0, 3.0) + sol.correction;
        assert!((snapped.x - 200.0).abs() < 1e-4);
        assert!((snapped.y - 0.0).abs() < 1e-4);
        assert!(sol
            .guides
            .iter()
            .any(|g| g.kind == SnapGuideKind::SeamlessAbutment));
    }

    #[test]
    fn test_equal_spacing_snap_for_third_card() {
        // Две карточки по 100×100 с зазором 30 px: [0..100] и [130..230].
        // Подводим третью на x = 264 (почти 230 + 30 = 260) -> должна прилипнуть ровно к x = 260!
        let items = vec![
            make_item(1, Vec2::new(0.0, 0.0), Vec2::new(100.0, 100.0)),
            make_item(2, Vec2::new(130.0, 0.0), Vec2::new(100.0, 100.0)),
            make_item(3, Vec2::new(264.0, 0.0), Vec2::new(100.0, 100.0)),
        ];
        let moving = HashSet::from([3]);
        let index = MagneticSnapIndex::build_for_static_items(&items, &moving);

        let sol = index.solve_snap(Vec2::new(264.0, 0.0), Vec2::new(100.0, 100.0), 1.0);
        let snapped = Vec2::new(264.0, 0.0) + sol.correction;
        assert!((snapped.x - 260.0).abs() < 1e-4);
        assert_eq!(sol.gap_indicators.len(), 2);
    }
}
