use egui::{Color32, Pos2, Rect, Stroke, StrokeKind, Vec2};

use crate::model::{format_bytes, DiskTree, NodeId, INVALID_NODE};

const MAX_TREEMAP_RECTS: usize = 5000;
const MAX_DEPTH: usize = 4;
const MIN_SIDE_PX: f32 = 2.5;
const MIN_AREA_PX: f32 = 12.0;

#[derive(Debug, Clone, Copy)]
pub struct TreemapRect {
    pub rect: Rect,
    pub node_id: NodeId,
    pub color: Color32,
    pub is_group: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreemapEvent {
    None,
    Hovered(NodeId),
    Clicked(NodeId),
    DoubleClicked(NodeId),
}

pub struct TreemapCache {
    tree_version: u64,
    root_id: NodeId,
    viewport_size: Vec2,
    rects: Vec<TreemapRect>,
}

impl Default for TreemapCache {
    fn default() -> Self {
        Self {
            tree_version: 0,
            root_id: INVALID_NODE,
            viewport_size: Vec2::ZERO,
            rects: Vec::new(),
        }
    }
}

impl TreemapCache {
    pub fn invalidate(&mut self) {
        self.tree_version = 0;
        self.rects.clear();
    }

    pub fn ensure_layout(&mut self, tree: &DiskTree, root_id: NodeId, viewport_size: Vec2) {
        let size_same = (self.viewport_size.x - viewport_size.x).abs() < 0.5
            && (self.viewport_size.y - viewport_size.y).abs() < 0.5;
        if self.tree_version == tree.version && self.root_id == root_id && size_same {
            return;
        }
        self.tree_version = tree.version;
        self.root_id = root_id;
        self.viewport_size = viewport_size;
        self.rects.clear();

        if viewport_size.x < 4.0 || viewport_size.y < 4.0 || (root_id as usize) >= tree.nodes.len()
        {
            return;
        }

        let bounds = Rect::from_min_size(Pos2::ZERO, viewport_size);
        layout_node(tree, root_id, bounds, 0, &mut self.rects);
    }

    #[cfg(test)]
    pub fn rects(&self) -> &[TreemapRect] {
        &self.rects
    }

    pub fn render(
        &mut self,
        ui: &mut egui::Ui,
        tree: &DiskTree,
        root_id: NodeId,
        selected_id: Option<NodeId>,
    ) -> TreemapEvent {
        let available = ui.available_size();
        let size = Vec2::new(available.x.max(10.0), available.y.max(10.0));
        let (outer_rect, response) = ui.allocate_exact_size(size, egui::Sense::click());

        self.ensure_layout(tree, root_id, size);

        let painter = ui.painter_at(outer_rect);
        painter.rect_filled(outer_rect, 0.0, Color32::from_rgb(20, 22, 28));

        let origin = outer_rect.min.to_vec2();
        let border_stroke = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(12, 14, 18, 220));
        let font_id = egui::FontId::proportional(11.0);

        let mut hovered_idx: Option<usize> = None;
        let pointer_pos = response.hover_pos();

        for (i, item) in self.rects.iter().enumerate() {
            let r = item.rect.translate(origin);
            if r.width() < 0.5 || r.height() < 0.5 {
                continue;
            }
            painter.rect_filled(r, 0.0, item.color);
            if r.width() >= 4.0 && r.height() >= 4.0 {
                painter.rect_stroke(r, 0.0, border_stroke, StrokeKind::Inside);
            }

            // 悬停命中：取最深层（后绘制）的矩形
            if let Some(pos) = pointer_pos {
                if r.contains(pos) {
                    hovered_idx = Some(i);
                }
            }

            // 仅在足够大的叶子/聚合块上绘制文字标签
            if r.width() > 64.0 && r.height() > 20.0 {
                let label = if item.is_group {
                    "其他较小项目...".to_string()
                } else {
                    let node = &tree.nodes[item.node_id as usize];
                    let name = tree.node_name(item.node_id);
                    if r.width() > 140.0 && r.height() > 32.0 {
                        format!("{}\n{}", name, format_bytes(node.size))
                    } else {
                        name.to_string()
                    }
                };
                let clip = r.shrink2(Vec2::new(4.0, 2.0));
                if clip.width() > 10.0 && clip.height() > 10.0 {
                    let text_painter = painter.with_clip_rect(clip);
                    text_painter.text(
                        clip.min,
                        egui::Align2::LEFT_TOP,
                        label,
                        font_id.clone(),
                        Color32::from_rgba_unmultiplied(245, 247, 250, 235),
                    );
                }
            }
        }

        // 高亮当前选中节点
        if let Some(sel_id) = selected_id {
            for item in &self.rects {
                if !item.is_group && item.node_id == sel_id {
                    let r = item.rect.translate(origin);
                    painter.rect_stroke(
                        r,
                        0.0,
                        Stroke::new(2.0_f32, Color32::from_rgb(255, 224, 102)),
                        StrokeKind::Inside,
                    );
                }
            }
        }

        let mut event = TreemapEvent::None;
        if let Some(idx) = hovered_idx {
            let item = &self.rects[idx];
            let r = item.rect.translate(origin);
            painter.rect_stroke(
                r,
                0.0,
                Stroke::new(2.0_f32, Color32::WHITE),
                StrokeKind::Inside,
            );

            if !item.is_group && (item.node_id as usize) < tree.nodes.len() {
                let node = &tree.nodes[item.node_id as usize];
                let root_size = tree.nodes[root_id as usize].size.max(1) as f64;
                let pct = node.size as f64 * 100.0 / root_size;
                let path = tree.full_path(item.node_id);

                egui::show_tooltip_at_pointer(
                    ui.ctx(),
                    ui.layer_id(),
                    egui::Id::new("treemap_tooltip"),
                    |ui| {
                        ui.set_max_width(460.0);
                        ui.strong(path);
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.label(format!("大小: {}", format_bytes(node.size)));
                            ui.label(format!("占用: {}", format_bytes(node.allocated)));
                            ui.label(format!("占比: {:.2}%", pct));
                        });
                        if node.is_dir() {
                            ui.label(format!(
                                "类型: 文件夹  |  {} 个文件, {} 个子目录",
                                node.file_count, node.dir_count
                            ));
                        } else {
                            ui.label(format!("类型: {}", node.ext_cat.label()));
                        }
                    },
                );

                event = TreemapEvent::Hovered(item.node_id);
                if response.double_clicked() {
                    event = TreemapEvent::DoubleClicked(item.node_id);
                } else if response.clicked() {
                    event = TreemapEvent::Clicked(item.node_id);
                }
            }
        }

        event
    }
}

fn layout_node(
    tree: &DiskTree,
    parent_id: NodeId,
    bounds: Rect,
    depth: usize,
    out: &mut Vec<TreemapRect>,
) {
    if out.len() >= MAX_TREEMAP_RECTS {
        return;
    }
    if bounds.width() < MIN_SIDE_PX || bounds.height() < MIN_SIDE_PX {
        return;
    }

    let mut items: Vec<(NodeId, f64)> = Vec::new();
    let mut total: f64 = 0.0;
    for &cid in tree.children(parent_id) {
        let node = &tree.nodes[cid as usize];
        if node.is_deleted() || node.size == 0 {
            continue;
        }
        let v = node.size as f64;
        items.push((cid, v));
        total += v;
    }
    if items.is_empty() || total <= 0.0 {
        return;
    }

    // 已经按 size 降序排列，直接执行 Squarified 布局
    squarify(tree, parent_id, &items, total, bounds, depth, out);
}

fn squarify(
    tree: &DiskTree,
    parent_id: NodeId,
    items: &[(NodeId, f64)],
    mut remaining_total: f64,
    mut rect: Rect,
    depth: usize,
    out: &mut Vec<TreemapRect>,
) {
    let mut idx = 0usize;
    while idx < items.len() && out.len() < MAX_TREEMAP_RECTS {
        let w = rect.width() as f64;
        let h = rect.height() as f64;
        if w < MIN_SIDE_PX as f64 || h < MIN_SIDE_PX as f64 || remaining_total <= 0.0 {
            break;
        }
        let total_area = w * h;
        let short_side = w.min(h);
        let horizontal_row = w >= h; // 沿短边排布一行

        // 决定当前行放哪些元素，使最大纵横比最小
        let mut row_end = idx + 1;
        let mut row_sum = items[idx].1;
        let mut best_ratio = worst_aspect(items, idx, row_end, row_sum, total_area, remaining_total, short_side);

        while row_end < items.len() {
            let next_val = items[row_end].1;
            let new_sum = row_sum + next_val;
            let new_ratio = worst_aspect(
                items,
                idx,
                row_end + 1,
                new_sum,
                total_area,
                remaining_total,
                short_side,
            );
            if new_ratio <= best_ratio {
                row_end += 1;
                row_sum = new_sum;
                best_ratio = new_ratio;
            } else {
                break;
            }
        }

        let row_fraction = (row_sum / remaining_total).clamp(0.0, 1.0);
        let (row_rect, next_rect) = if horizontal_row {
            let split_w = (rect.width() as f64 * row_fraction) as f32;
            (
                Rect::from_min_max(rect.min, Pos2::new(rect.min.x + split_w, rect.max.y)),
                Rect::from_min_max(Pos2::new(rect.min.x + split_w, rect.min.y), rect.max),
            )
        } else {
            let split_h = (rect.height() as f64 * row_fraction) as f32;
            (
                Rect::from_min_max(rect.min, Pos2::new(rect.max.x, rect.min.y + split_h)),
                Rect::from_min_max(Pos2::new(rect.min.x, rect.min.y + split_h), rect.max),
            )
        };

        // 如果剩余整块面积太小，直接合并为一个聚合灰色块停止细分
        if row_rect.width() < MIN_SIDE_PX
            || row_rect.height() < MIN_SIDE_PX
            || row_rect.width() * row_rect.height() < MIN_AREA_PX
        {
            out.push(TreemapRect {
                rect: row_rect,
                node_id: parent_id,
                color: Color32::from_rgb(70, 76, 88),
                is_group: true,
            });
            remaining_total -= row_sum;
            idx = row_end;
            rect = next_rect;
            continue;
        }

        // 在 row_rect 内按比例切分每个元素
        let mut cursor = 0.0f32;
        let row_span = if horizontal_row {
            row_rect.height()
        } else {
            row_rect.width()
        };

        let mut grouped_start: Option<f32> = None;
        for &(cid, val) in &items[idx..row_end] {
            if out.len() >= MAX_TREEMAP_RECTS {
                break;
            }
            let frac = if row_sum > 0.0 {
                (val / row_sum) as f32
            } else {
                0.0
            };
            let span = row_span * frac;
            let cell = if horizontal_row {
                Rect::from_min_max(
                    Pos2::new(row_rect.min.x, row_rect.min.y + cursor),
                    Pos2::new(row_rect.max.x, (row_rect.min.y + cursor + span).min(row_rect.max.y)),
                )
            } else {
                Rect::from_min_max(
                    Pos2::new(row_rect.min.x + cursor, row_rect.min.y),
                    Pos2::new((row_rect.min.x + cursor + span).min(row_rect.max.x), row_rect.max.y),
                )
            };

            let cell_area = cell.width() * cell.height();
            if cell.width() < MIN_SIDE_PX || cell.height() < MIN_SIDE_PX || cell_area < MIN_AREA_PX
            {
                if grouped_start.is_none() {
                    grouped_start = Some(cursor);
                }
                cursor += span;
                continue;
            }

            let node = &tree.nodes[cid as usize];
            let base_color = shade_by_depth(node.ext_cat.color(), depth);

            let can_recurse = node.is_dir()
                && depth < MAX_DEPTH
                && tree.children(cid).len() > 0
                && cell_area > 1200.0
                && cell.width() > 24.0
                && cell.height() > 24.0
                && out.len() + 2 < MAX_TREEMAP_RECTS;

            if can_recurse {
                // 先画外层目录底色框，再留 1px 边距递归切分子节点
                out.push(TreemapRect {
                    rect: cell,
                    node_id: cid,
                    color: shade_by_depth(Color32::from_rgb(54, 78, 110), depth),
                    is_group: false,
                });
                let inner = cell.shrink(1.0);
                if inner.width() > MIN_SIDE_PX && inner.height() > MIN_SIDE_PX {
                    layout_node(tree, cid, inner, depth + 1, out);
                }
            } else {
                out.push(TreemapRect {
                    rect: cell,
                    node_id: cid,
                    color: base_color,
                    is_group: false,
                });
            }
            cursor += span;
        }

        // 尾部过小项合并成单个灰色聚合块
        if let Some(g_start) = grouped_start {
            if out.len() < MAX_TREEMAP_RECTS {
                let g_rect = if horizontal_row {
                    Rect::from_min_max(
                        Pos2::new(row_rect.min.x, row_rect.min.y + g_start),
                        row_rect.max,
                    )
                } else {
                    Rect::from_min_max(
                        Pos2::new(row_rect.min.x + g_start, row_rect.min.y),
                        row_rect.max,
                    )
                };
                if g_rect.width() >= 1.0 && g_rect.height() >= 1.0 {
                    out.push(TreemapRect {
                        rect: g_rect,
                        node_id: parent_id,
                        color: Color32::from_rgb(70, 76, 88),
                        is_group: true,
                    });
                }
            }
        }

        remaining_total -= row_sum;
        idx = row_end;
        rect = next_rect;
    }
}

fn worst_aspect(
    items: &[(NodeId, f64)],
    start: usize,
    end: usize,
    row_sum: f64,
    total_area: f64,
    remaining_total: f64,
    short_side: f64,
) -> f64 {
    if row_sum <= 0.0 || remaining_total <= 0.0 || short_side <= 0.0 || total_area <= 0.0 {
        return f64::INFINITY;
    }
    let scale = total_area / remaining_total;
    let s_area = row_sum * scale;
    let s2 = short_side * short_side;
    let mut worst = 0.0f64;
    for &(_, v) in &items[start..end] {
        let a = v * scale;
        if a <= 0.0 {
            continue;
        }
        let r1 = (s2 * a) / (s_area * s_area);
        let r2 = (s_area * s_area) / (s2 * a);
        let r = r1.max(r2);
        if r > worst {
            worst = r;
        }
    }
    worst
}

fn shade_by_depth(c: Color32, depth: usize) -> Color32 {
    let factor = match depth {
        0 => 0.92,
        1 => 0.84,
        2 => 0.76,
        _ => 0.68,
    };
    let r = (c.r() as f32 * factor).clamp(0.0, 255.0) as u8;
    let g = (c.g() as f32 * factor).clamp(0.0, 255.0) as u8;
    let b = (c.b() as f32 * factor).clamp(0.0, 255.0) as u8;
    Color32::from_rgb(r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ExtCategory, Node, ScanMode};

    #[test]
    fn treemap_layout_stays_bounded_and_valid() {
        let mut tree = DiskTree::new("C:\\".into(), ScanMode::ParallelWalk);
        let (o, l) = tree.push_name("C:\\");
        tree.nodes
            .push(Node::new(o, l, ExtCategory::Folder, true, INVALID_NODE, 0, 0, 0));
        let mut root_children = Vec::new();
        for i in 0..800u64 {
            let (o, l) = tree.push_name(&format!("f{i}.bin"));
            let id = tree.nodes.len() as NodeId;
            tree.nodes.push(Node::new(
                o,
                l,
                ExtCategory::System,
                false,
                0,
                (801 - i) * 100,
                4096,
                0,
            ));
            root_children.push(id);
        }
        let mut lists = vec![Vec::new(); tree.nodes.len()];
        lists[0] = root_children;
        tree.finalize(lists);

        let mut cache = TreemapCache::default();
        let vp = Vec2::new(1000.0, 300.0);
        cache.ensure_layout(&tree, 0, vp);

        assert!(!cache.rects().is_empty());
        assert!(cache.rects().len() <= MAX_TREEMAP_RECTS);
        for r in cache.rects() {
            assert!(r.rect.min.x.is_finite() && r.rect.min.y.is_finite());
            assert!(r.rect.max.x.is_finite() && r.rect.max.y.is_finite());
            assert!(r.rect.min.x >= -0.5 && r.rect.min.y >= -0.5);
            assert!(r.rect.max.x <= vp.x + 0.5 && r.rect.max.y <= vp.y + 0.5);
        }
    }
}
