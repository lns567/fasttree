use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, CornerRadius, FontId, Id, Layout, Margin, Rect, RichText, ScrollArea,
    Sense, Stroke, StrokeKind, Vec2,
};

use crate::model::{
    format_bytes, format_count, format_timestamp, DiskTree, ExtCategory, NodeId, ScanMode,
};
use crate::scanner::{self, DriveInfo, ScanProgress};
use crate::treemap::{TreemapCache, TreemapEvent};

const ROW_HEIGHT: f32 = 22.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Tree,
    LargeFiles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MinSizeFilter {
    All,
    Mb10,
    Mb100,
    Gb1,
}

impl MinSizeFilter {
    fn threshold(self) -> u64 {
        match self {
            MinSizeFilter::All => 0,
            MinSizeFilter::Mb10 => 10 * 1024 * 1024,
            MinSizeFilter::Mb100 => 100 * 1024 * 1024,
            MinSizeFilter::Gb1 => 1024 * 1024 * 1024,
        }
    }

    fn label(self) -> &'static str {
        match self {
            MinSizeFilter::All => "全部大小",
            MinSizeFilter::Mb10 => "> 10 MB",
            MinSizeFilter::Mb100 => "> 100 MB",
            MinSizeFilter::Gb1 => "> 1 GB",
        }
    }
}

struct PendingScan {
    target: String,
    started_at: Instant,
    progress: Arc<ScanProgress>,
    rx: Receiver<Result<DiskTree, String>>,
}

struct PendingFilter {
    seq: u64,
    rx: Receiver<(u64, Vec<NodeId>)>,
}

struct DeleteConfirm {
    node_id: NodeId,
    path: String,
    size: u64,
    is_dir: bool,
}

pub struct FastTreeApp {
    drives: Vec<DriveInfo>,
    is_admin: bool,
    active_tab: ActiveTab,
    show_treemap: bool,

    tree: Option<Arc<DiskTree>>,
    current_target: Option<String>,
    pending_scan: Option<PendingScan>,
    status_toast: Option<(String, Instant, bool)>,

    // 文件树视图状态（仅展开/变更时重建 visible_rows，渲染严格虚拟化）
    expanded: HashSet<NodeId>,
    visible_rows: Vec<(NodeId, u16)>,
    rows_dirty: bool,
    selected_node: Option<NodeId>,
    scroll_to_row: Option<usize>,

    // Treemap 状态
    treemap_root: NodeId,
    treemap_cache: TreemapCache,

    // 大文件异步过滤状态
    filter_query: String,
    filter_min_size: MinSizeFilter,
    filter_cat: Option<ExtCategory>,
    filtered_files: Vec<NodeId>,
    filter_seq: u64,
    pending_filter: Option<PendingFilter>,
    filter_dirty: bool,
    filter_busy: bool,

    // 删除确认弹窗
    delete_confirm: Option<DeleteConfirm>,
}

impl FastTreeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_dark_theme(&cc.egui_ctx);
        setup_chinese_fonts(&cc.egui_ctx);

        Self {
            drives: scanner::list_logical_drives(),
            is_admin: scanner::is_elevated(),
            active_tab: ActiveTab::Tree,
            show_treemap: true,

            tree: None,
            current_target: None,
            pending_scan: None,
            status_toast: None,

            expanded: HashSet::new(),
            visible_rows: Vec::new(),
            rows_dirty: true,
            selected_node: None,
            scroll_to_row: None,

            treemap_root: 0,
            treemap_cache: TreemapCache::default(),

            filter_query: String::new(),
            filter_min_size: MinSizeFilter::All,
            filter_cat: None,
            filtered_files: Vec::new(),
            filter_seq: 0,
            pending_filter: None,
            filter_dirty: true,
            filter_busy: false,

            delete_confirm: None,
        }
    }

    fn toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_toast = Some((msg.into(), Instant::now(), is_error));
    }

    fn start_scan(&mut self, target: String) {
        if let Some(prev) = self.pending_scan.take() {
            prev.progress.cancel.store(true, Ordering::Relaxed);
        }
        let progress = Arc::new(ScanProgress::default());
        let progress_bg = progress.clone();
        let target_bg = target.clone();
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let res = scanner::scan_path(&target_bg, progress_bg);
            let _ = tx.send(res);
        });

        self.current_target = Some(target.clone());
        self.pending_scan = Some(PendingScan {
            target,
            started_at: Instant::now(),
            progress,
            rx,
        });
    }

    fn poll_background_tasks(&mut self, ctx: &egui::Context) {
        // 轮询扫描任务
        let mut scan_done = None;
        if let Some(pending) = &self.pending_scan {
            match pending.rx.try_recv() {
                Ok(res) => scan_done = Some(res),
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(80));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    scan_done = Some(Err("扫描线程异常退出".to_string()));
                }
            }
        }
        if let Some(res) = scan_done {
            self.pending_scan = None;
            match res {
                Ok(new_tree) => {
                    let mode_label = new_tree.scan_mode.label();
                    let elapsed = new_tree.scan_elapsed_ms as f64 / 1000.0;
                    let fallback = new_tree.fallback_reason.clone();
                    self.tree = Some(Arc::new(new_tree));
                    self.expanded.clear();
                    self.expanded.insert(0);
                    self.selected_node = Some(0);
                    self.treemap_root = 0;
                    self.treemap_cache.invalidate();
                    self.rows_dirty = true;
                    self.filter_dirty = true;
                    self.scroll_to_row = Some(0);
                    if let Some(reason) = fallback {
                        self.toast(reason, false);
                    } else {
                        self.toast(format!("扫描完成 ({mode_label}, {elapsed:.2}s)"), false);
                    }
                }
                Err(err) => {
                    self.toast(err, true);
                }
            }
        }

        // 轮询异步过滤任务
        let mut filter_done = None;
        if let Some(pf) = &self.pending_filter {
            match pf.rx.try_recv() {
                Ok((seq, list)) => filter_done = Some((seq, list)),
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(30));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    filter_done = Some((pf.seq, Vec::new()));
                }
            }
        }
        if let Some((seq, list)) = filter_done {
            self.pending_filter = None;
            if seq == self.filter_seq {
                self.filtered_files = list;
                self.filter_busy = false;
            }
        }

        if self.filter_dirty {
            self.filter_dirty = false;
            self.trigger_async_filter();
        }
    }

    fn trigger_async_filter(&mut self) {
        let Some(tree) = self.tree.clone() else {
            self.filtered_files.clear();
            self.filter_busy = false;
            return;
        };
        self.filter_seq = self.filter_seq.wrapping_add(1);
        let seq = self.filter_seq;
        let query = self.filter_query.trim().to_ascii_lowercase();
        let min_size = self.filter_min_size.threshold();
        let cat_filter = self.filter_cat;
        let (tx, rx) = mpsc::channel();
        self.filter_busy = true;

        thread::spawn(move || {
            let mut out = Vec::new();
            let has_query = !query.is_empty();
            for &id in &tree.sorted_files {
                let node = &tree.nodes[id as usize];
                if node.is_deleted() {
                    continue;
                }
                if node.size < min_size {
                    // sorted_files 已按 size 降序排列，可直接提前终止！
                    break;
                }
                if let Some(cat) = cat_filter {
                    if node.ext_cat != cat {
                        continue;
                    }
                }
                if has_query {
                    let name_match = tree.node_name(id).to_ascii_lowercase().contains(&query);
                    if !name_match && !tree.full_path(id).to_ascii_lowercase().contains(&query) {
                        continue;
                    }
                }
                out.push(id);
                // 限制最大展示条数避免极端无过滤查询占用大量内存，100k 足够浏览
                if out.len() >= 100_000 {
                    break;
                }
            }
            let _ = tx.send((seq, out));
        });

        self.pending_filter = Some(PendingFilter { seq, rx });
    }

    fn rebuild_visible_rows(&mut self) {
        self.visible_rows.clear();
        let Some(tree) = &self.tree else {
            self.rows_dirty = false;
            return;
        };
        if tree.nodes.is_empty() {
            self.rows_dirty = false;
            return;
        }
        // 迭代 DFS 展开可见行（防止深层目录栈溢出）
        let mut stack: Vec<(NodeId, u16)> = vec![(0, 0)];
        while let Some((id, depth)) = stack.pop() {
            let node = &tree.nodes[id as usize];
            if node.is_deleted() {
                continue;
            }
            self.visible_rows.push((id, depth));
            if node.is_dir() && self.expanded.contains(&id) {
                let children = tree.children(id);
                for &cid in children.iter().rev() {
                    if !tree.nodes[cid as usize].is_deleted() {
                        stack.push((cid, depth.saturating_add(1)));
                    }
                }
            }
        }
        self.rows_dirty = false;
    }

    fn reveal_node_in_tree(&mut self, node_id: NodeId) {
        let Some(tree) = &self.tree else {
            return;
        };
        for anc in tree.ancestors(node_id) {
            if anc != node_id && tree.nodes[anc as usize].is_dir() {
                self.expanded.insert(anc);
            }
        }
        self.selected_node = Some(node_id);
        self.rows_dirty = true;
        self.rebuild_visible_rows();
        if let Some(row_idx) = self.visible_rows.iter().position(|&(id, _)| id == node_id) {
            self.scroll_to_row = Some(row_idx);
        }
    }

    fn perform_delete(&mut self, confirm: DeleteConfirm) {
        match trash::delete(&confirm.path) {
            Ok(()) => {
                if let Some(tree_arc) = self.tree.take() {
                    let mut owned = match Arc::try_unwrap(tree_arc) {
                        Ok(t) => t,
                        Err(shared) => DiskTree {
                            root_path: shared.root_path.clone(),
                            scan_mode: shared.scan_mode,
                            fallback_reason: shared.fallback_reason.clone(),
                            scan_elapsed_ms: shared.scan_elapsed_ms,
                            io_elapsed_ms: shared.io_elapsed_ms,
                            build_elapsed_ms: shared.build_elapsed_ms,
                            nodes: shared.nodes.clone(),
                            name_pool: shared.name_pool.clone(),
                            children_pool: shared.children_pool.clone(),
                            sorted_files: shared.sorted_files.clone(),
                            version: shared.version,
                        },
                    };
                    owned.mark_deleted(confirm.node_id);
                    self.tree = Some(Arc::new(owned));
                }
                if self.treemap_root == confirm.node_id {
                    self.treemap_root = 0;
                }
                if self.selected_node == Some(confirm.node_id) {
                    self.selected_node = None;
                }
                self.treemap_cache.invalidate();
                self.rows_dirty = true;
                self.filter_dirty = true;
                self.toast(format!("已移入回收站: {}", confirm.path), false);
            }
            Err(e) => {
                self.toast(format!("删除失败: {e}"), true);
            }
        }
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_toolbar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(24, 27, 34))
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(42, 47, 58))),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("FastTree")
                            .strong()
                            .size(16.0)
                            .color(Color32::from_rgb(104, 178, 255)),
                    );
                    ui.separator();

                    // 盘符快捷按钮
                    for drive in self.drives.clone() {
                        let label = if drive.fs_name.is_empty() {
                            format!("{}", drive.root)
                        } else {
                            format!("{} ({})", drive.root, drive.fs_name)
                        };
                        let is_active = self
                            .current_target
                            .as_deref()
                            .map(|t| t.eq_ignore_ascii_case(&drive.root))
                            .unwrap_or(false);
                        let btn = egui::Button::new(label)
                            .selected(is_active)
                            .corner_radius(CornerRadius::same(4));
                        let hover = if drive.label.is_empty() {
                            format!(
                                "已用 {} / 总共 {}",
                                format_bytes(drive.used_bytes),
                                format_bytes(drive.total_bytes)
                            )
                        } else {
                            format!(
                                "{} ({}:)  已用 {} / 总共 {}",
                                drive.label,
                                drive.letter,
                                format_bytes(drive.used_bytes),
                                format_bytes(drive.total_bytes)
                            )
                        };
                        if ui
                            .add(btn)
                            .on_hover_text(hover)
                            .clicked()
                        {
                            self.start_scan(drive.root);
                        }
                    }

                    if ui.button("选择文件夹...").clicked() {
                        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                            self.start_scan(folder.to_string_lossy().into_owned());
                        }
                    }

                    if let Some(pending) = &self.pending_scan {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("取消扫描").color(Color32::from_rgb(255, 130, 120)),
                                )
                                .corner_radius(CornerRadius::same(4)),
                            )
                            .clicked()
                        {
                            pending.progress.cancel.store(true, Ordering::Relaxed);
                        }
                    } else if let Some(target) = self.current_target.clone() {
                        if ui.button("重新扫描").clicked() {
                            self.start_scan(target);
                        }
                    }

                    ui.separator();

                    ui.selectable_value(&mut self.active_tab, ActiveTab::Tree, "文件树视图");
                    ui.selectable_value(
                        &mut self.active_tab,
                        ActiveTab::LargeFiles,
                        "大文件筛选视图",
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.is_admin {
                            ui.label(
                                RichText::new("管理员模式 (支持 MFT)")
                                    .small()
                                    .color(Color32::from_rgb(106, 204, 132)),
                            );
                        } else if ui
                            .button(
                                RichText::new("以管理员重启 (启用 MFT)")
                                    .color(Color32::from_rgb(255, 204, 102)),
                            )
                            .on_hover_text("提权后扫描 NTFS 盘根或任意子文件夹均可直读 $MFT 主文件表，速度提升数倍")
                            .clicked()
                        {
                            match scanner::relaunch_as_admin() {
                                Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                                Err(e) => self.toast(e, true),
                            }
                        }

                        ui.separator();
                        let tm_label = if self.show_treemap {
                            "隐藏色块图"
                        } else {
                            "显示色块图"
                        };
                        if ui
                            .add(egui::Button::new(tm_label).selected(self.show_treemap))
                            .clicked()
                        {
                            self.show_treemap = !self.show_treemap;
                        }
                    });
                });
            });
    }

    fn render_status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(22, 25, 31))
                    .inner_margin(Margin::symmetric(12, 4))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(38, 42, 52))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if let Some(pending) = &self.pending_scan {
                        ui.spinner();
                        let entries = pending.progress.entries_scanned.load(Ordering::Relaxed);
                        let bytes = pending.progress.bytes_scanned.load(Ordering::Relaxed);
                        let secs = pending.started_at.elapsed().as_secs_f32();
                        ui.label(format!(
                            "{}  |  目标: {}  |  已发现 {} 项 ({})  |  {:.1}s",
                            pending.progress.phase_label(),
                            pending.target,
                            format_count(entries),
                            format_bytes(bytes),
                            secs
                        ));
                    } else if let Some(tree) = &self.tree {
                        let root = &tree.nodes[0];
                        let mode_color = match tree.scan_mode {
                            ScanMode::NtfsMft => Color32::from_rgb(106, 204, 132),
                            ScanMode::ParallelWalk => Color32::from_rgb(112, 180, 255),
                        };
                        ui.colored_label(mode_color, tree.scan_mode.label());
                        ui.separator();
                        ui.label(format!(
                            "路径: {}  |  总大小: {}  |  占用: {}  |  文件: {}  |  目录: {}  |  耗时: {:.2}s (读 {:.2}s + 树 {:.2}s)",
                            tree.root_path,
                            format_bytes(root.size),
                            format_bytes(root.allocated),
                            format_count(root.file_count as u64),
                            format_count(root.dir_count as u64),
                            tree.scan_elapsed_ms as f64 / 1000.0,
                            tree.io_elapsed_ms as f64 / 1000.0,
                            tree.build_elapsed_ms as f64 / 1000.0
                        ));
                    } else {
                        ui.label(
                            RichText::new("请选择上方盘符或点击「选择文件夹...」开始扫描")
                                .color(Color32::from_rgb(148, 156, 172)),
                        );
                    }

                    // 右侧临时提示
                    if let Some((msg, at, is_err)) = &self.status_toast {
                        if at.elapsed() < Duration::from_secs(6) {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let col = if *is_err {
                                    Color32::from_rgb(255, 118, 118)
                                } else {
                                    Color32::from_rgb(148, 212, 160)
                                };
                                ui.colored_label(col, msg);
                            });
                        } else {
                            self.status_toast = None;
                        }
                    }
                });
            });
    }

    fn render_treemap_panel(&mut self, ctx: &egui::Context) {
        if !self.show_treemap || self.tree.is_none() {
            return;
        }
        let Some(tree) = self.tree.clone() else {
            return;
        };

        egui::TopBottomPanel::bottom("treemap_panel")
            .resizable(true)
            .default_height(260.0)
            .min_height(120.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(20, 22, 28))
                    .inner_margin(Margin::symmetric(8, 6))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(44, 49, 60))),
            )
            .show(ctx, |ui| {
                // 面包屑导航条
                ui.horizontal(|ui| {
                    ui.label(RichText::new("色块图:").strong().small());
                    if ui.small_button("返回根目录").clicked() {
                        self.treemap_root = 0;
                    }
                    ui.separator();
                    let chain = tree.ancestors(self.treemap_root);
                    for (i, anc) in chain.iter().enumerate() {
                        if i > 0 {
                            ui.label(RichText::new("›").color(Color32::GRAY));
                        }
                        let name = tree.node_name(*anc);
                        let is_last = i + 1 == chain.len();
                        let text = if is_last {
                            RichText::new(name).strong().color(Color32::WHITE)
                        } else {
                            RichText::new(name).color(Color32::from_rgb(156, 186, 224))
                        };
                        if ui.link(text).clicked() {
                            self.treemap_root = *anc;
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("单击联动定位 | 双击目录深入 | 悬停查看详情")
                                .small()
                                .color(Color32::from_rgb(126, 134, 150)),
                        );
                    });
                });
                ui.add_space(4.0);

                let event = self
                    .treemap_cache
                    .render(ui, &tree, self.treemap_root, self.selected_node);

                match event {
                    TreemapEvent::Clicked(id) => {
                        self.active_tab = ActiveTab::Tree;
                        self.reveal_node_in_tree(id);
                    }
                    TreemapEvent::DoubleClicked(id) => {
                        if tree.nodes[id as usize].is_dir() {
                            self.treemap_root = id;
                            self.reveal_node_in_tree(id);
                        }
                    }
                    TreemapEvent::Hovered(_) | TreemapEvent::None => {}
                }
            });
    }

    fn render_tree_view(&mut self, ui: &mut egui::Ui) {
        if self.rows_dirty {
            self.rebuild_visible_rows();
        }
        let Some(tree) = self.tree.clone() else {
            render_empty_state(ui);
            return;
        };

        let root_size = tree.nodes[0].size.max(1) as f64;
        let total_rows = self.visible_rows.len();

        // 计算列宽
        let full_w = ui.available_width().max(640.0);
        let col_pct = 120.0;
        let col_size = 90.0;
        let col_alloc = 90.0;
        let col_files = 80.0;
        let col_time = 126.0;
        let col_name = (full_w - col_pct - col_size - col_alloc - col_files - col_time - 24.0)
            .max(180.0);

        // 表头
        egui::Frame::new()
            .fill(Color32::from_rgb(28, 32, 40))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    header_cell(ui, "名称", col_name, Align::Min);
                    header_cell(ui, "占比", col_pct, Align::Min);
                    header_cell(ui, "大小", col_size, Align::Max);
                    header_cell(ui, "磁盘占用", col_alloc, Align::Max);
                    header_cell(ui, "文件数", col_files, Align::Max);
                    header_cell(ui, "修改时间", col_time, Align::Max);
                });
            });

        let mut toggle_expand: Option<NodeId> = None;
        let mut new_selected: Option<NodeId> = None;
        let mut focus_treemap: Option<NodeId> = None;
        let mut req_delete: Option<DeleteConfirm> = None;
        let mut copy_msg: Option<String> = None;

        let mut scroll = ScrollArea::vertical().auto_shrink([false, false]);
        if let Some(target_row) = self.scroll_to_row.take() {
            scroll = scroll.vertical_scroll_offset(target_row as f32 * ROW_HEIGHT);
        }

        scroll.show_rows(ui, ROW_HEIGHT, total_rows, |ui, row_range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for row_idx in row_range {
                let (node_id, depth) = self.visible_rows[row_idx];
                let node = &tree.nodes[node_id as usize];
                let is_selected = self.selected_node == Some(node_id);
                let is_expanded = self.expanded.contains(&node_id);

                let (row_rect, resp) = ui.allocate_exact_size(
                    Vec2::new(full_w, ROW_HEIGHT),
                    Sense::click(),
                );

                // 背景斑马纹 / 选中 / 悬停
                let bg = if is_selected {
                    Color32::from_rgb(44, 72, 112)
                } else if resp.hovered() {
                    Color32::from_rgb(36, 41, 52)
                } else if row_idx % 2 == 1 {
                    Color32::from_rgb(24, 27, 33)
                } else {
                    Color32::from_rgb(20, 22, 28)
                };
                let painter = ui.painter();
                painter.rect_filled(row_rect, 0.0, bg);

                let mut x = row_rect.min.x + 8.0;
                let cy = row_rect.center().y;
                let name_right = x + col_name;

                // 名称列：缩进 + 折叠箭头 + 类别色点 + 文本
                let indent = (depth as f32 * 16.0).min(col_name * 0.45);
                let mut nx = x + indent;

                let arrow_rect = Rect::from_center_size(
                    egui::pos2(nx + 7.0, cy),
                    Vec2::new(14.0, ROW_HEIGHT),
                );
                if node.is_dir() && !tree.children(node_id).is_empty() {
                    let arrow = if is_expanded { "▾" } else { "▸" };
                    painter.text(
                        arrow_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        arrow,
                        FontId::proportional(12.0),
                        Color32::from_rgb(176, 188, 206),
                    );
                    if resp.clicked() {
                        if let Some(pos) = resp.interact_pointer_pos() {
                            if arrow_rect.expand(4.0).contains(pos) {
                                toggle_expand = Some(node_id);
                            }
                        }
                    }
                }
                nx += 16.0;

                // 轻量类别彩色标识（替代阻塞式 Shell 图标）
                let dot_color = node.ext_cat.color();
                if node.is_dir() {
                    let r = Rect::from_center_size(egui::pos2(nx + 5.0, cy), Vec2::new(10.0, 8.0));
                    painter.rect_filled(r, CornerRadius::same(2), dot_color);
                } else {
                    painter.circle_filled(egui::pos2(nx + 5.0, cy), 4.0, dot_color);
                }
                nx += 15.0;

                let name_clip = Rect::from_min_max(
                    egui::pos2(nx, row_rect.min.y),
                    egui::pos2(name_right, row_rect.max.y),
                );
                let name = tree.node_name(node_id);
                let name_color = if node.is_dir() {
                    Color32::from_rgb(232, 238, 248)
                } else {
                    Color32::from_rgb(202, 210, 222)
                };
                painter.with_clip_rect(name_clip).text(
                    egui::pos2(nx, cy),
                    egui::Align2::LEFT_CENTER,
                    name,
                    FontId::proportional(12.5),
                    name_color,
                );

                // 占比列（相对于根节点）
                x = name_right + 6.0;
                let pct = (node.size as f64 / root_size).clamp(0.0, 1.0);
                let bar_w = col_pct - 50.0;
                let bar_rect = Rect::from_min_size(
                    egui::pos2(x, cy - 5.0),
                    Vec2::new(bar_w, 10.0),
                );
                painter.rect_filled(bar_rect, CornerRadius::same(2), Color32::from_rgb(38, 43, 54));
                let fill_w = (bar_w * pct as f32).max(if node.size > 0 { 1.5 } else { 0.0 });
                let fill_rect = Rect::from_min_size(bar_rect.min, Vec2::new(fill_w, 10.0));
                painter.rect_filled(fill_rect, CornerRadius::same(2), dot_color);
                painter.rect_stroke(
                    bar_rect,
                    CornerRadius::same(2),
                    Stroke::new(0.5_f32, Color32::from_rgb(56, 62, 74)),
                    StrokeKind::Inside,
                );
                painter.text(
                    egui::pos2(x + col_pct - 2.0, cy),
                    egui::Align2::RIGHT_CENTER,
                    format!("{:.1}%", pct * 100.0),
                    FontId::monospace(11.0),
                    Color32::from_rgb(176, 184, 198),
                );

                // 大小
                x += col_pct + 6.0;
                painter.text(
                    egui::pos2(x + col_size, cy),
                    egui::Align2::RIGHT_CENTER,
                    format_bytes(node.size),
                    FontId::monospace(11.5),
                    Color32::from_rgb(230, 234, 240),
                );

                // 磁盘占用
                x += col_size + 6.0;
                painter.text(
                    egui::pos2(x + col_alloc, cy),
                    egui::Align2::RIGHT_CENTER,
                    format_bytes(node.allocated),
                    FontId::monospace(11.5),
                    Color32::from_rgb(164, 174, 190),
                );

                // 文件数
                x += col_alloc + 6.0;
                painter.text(
                    egui::pos2(x + col_files, cy),
                    egui::Align2::RIGHT_CENTER,
                    if node.is_dir() {
                        format_count(node.file_count as u64)
                    } else {
                        "-".to_string()
                    },
                    FontId::monospace(11.0),
                    Color32::from_rgb(154, 164, 180),
                );

                // 修改时间
                x += col_files + 6.0;
                painter.text(
                    egui::pos2(x + col_time, cy),
                    egui::Align2::RIGHT_CENTER,
                    format_timestamp(node.modified),
                    FontId::monospace(11.0),
                    Color32::from_rgb(142, 152, 168),
                );

                if resp.clicked() && toggle_expand.is_none() {
                    new_selected = Some(node_id);
                }
                if resp.double_clicked() && node.is_dir() {
                    toggle_expand = Some(node_id);
                }

                // 右键菜单
                resp.context_menu(|ui| {
                    let full_path = tree.full_path(node_id);
                    if ui.button("在资源管理器中定位").clicked() {
                        scanner::open_in_explorer(&full_path);
                        ui.close_menu();
                    }
                    if ui.button("复制完整路径").clicked() {
                        ui.ctx().copy_text(full_path.clone());
                        copy_msg = Some("已复制路径到剪贴板".to_string());
                        ui.close_menu();
                    }
                    if node.is_dir() && ui.button("在色块图中聚焦此目录").clicked() {
                        focus_treemap = Some(node_id);
                        ui.close_menu();
                    }
                    if node_id != 0 {
                        ui.separator();
                        if ui
                            .button(
                                RichText::new("移入回收站...")
                                    .color(Color32::from_rgb(255, 118, 118)),
                            )
                            .clicked()
                        {
                            req_delete = Some(DeleteConfirm {
                                node_id,
                                path: full_path,
                                size: node.size,
                                is_dir: node.is_dir(),
                            });
                            ui.close_menu();
                        }
                    }
                });
            }
        });

        if let Some(id) = new_selected {
            self.selected_node = Some(id);
        }
        if let Some(id) = toggle_expand {
            if !self.expanded.remove(&id) {
                self.expanded.insert(id);
            }
            self.rows_dirty = true;
        }
        if let Some(id) = focus_treemap {
            self.treemap_root = id;
            self.show_treemap = true;
        }
        if let Some(c) = req_delete {
            self.delete_confirm = Some(c);
        }
        if let Some(m) = copy_msg {
            self.toast(m, false);
        }
    }

    fn render_large_files_view(&mut self, ui: &mut egui::Ui) {
        let Some(tree) = self.tree.clone() else {
            render_empty_state(ui);
            return;
        };

        // 顶部筛选栏
        egui::Frame::new()
            .fill(Color32::from_rgb(26, 30, 38))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("关键词:");
                    let te = egui::TextEdit::singleline(&mut self.filter_query)
                        .hint_text("输入文件名、扩展名或路径关键字...")
                        .desired_width(240.0);
                    if ui.add(te).changed() {
                        self.filter_dirty = true;
                    }

                    ui.separator();
                    for opt in [
                        MinSizeFilter::All,
                        MinSizeFilter::Mb10,
                        MinSizeFilter::Mb100,
                        MinSizeFilter::Gb1,
                    ] {
                        if ui
                            .selectable_value(&mut self.filter_min_size, opt, opt.label())
                            .clicked()
                        {
                            self.filter_dirty = true;
                        }
                    }

                    ui.separator();
                    egui::ComboBox::from_id_salt("cat_filter_combo")
                        .selected_text(match self.filter_cat {
                            None => "全部类型",
                            Some(c) => c.label(),
                        })
                        .show_ui(ui, |ui| {
                            if ui.selectable_value(&mut self.filter_cat, None, "全部类型").clicked() {
                                self.filter_dirty = true;
                            }
                            for c in ExtCategory::ALL {
                                if c == ExtCategory::Folder {
                                    continue;
                                }
                                if ui
                                    .selectable_value(&mut self.filter_cat, Some(c), c.label())
                                    .clicked()
                                {
                                    self.filter_dirty = true;
                                }
                            }
                        });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.filter_busy {
                            ui.spinner();
                            ui.label("筛选中...");
                        } else {
                            ui.label(
                                RichText::new(format!(
                                    "匹配 {} 个文件 (按大小降序)",
                                    format_count(self.filtered_files.len() as u64)
                                ))
                                .small()
                                .color(Color32::from_rgb(156, 166, 184)),
                            );
                        }
                    });
                });
            });

        let full_w = ui.available_width().max(640.0);
        let col_size = 90.0;
        let col_alloc = 90.0;
        let col_cat = 80.0;
        let col_time = 126.0;
        let col_path = (full_w - col_size - col_alloc - col_cat - col_time - 24.0).max(200.0);

        egui::Frame::new()
            .fill(Color32::from_rgb(28, 32, 40))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    header_cell(ui, "文件路径", col_path, Align::Min);
                    header_cell(ui, "类型", col_cat, Align::Min);
                    header_cell(ui, "大小", col_size, Align::Max);
                    header_cell(ui, "磁盘占用", col_alloc, Align::Max);
                    header_cell(ui, "修改时间", col_time, Align::Max);
                });
            });

        let mut req_delete: Option<DeleteConfirm> = None;
        let mut copy_msg: Option<String> = None;
        let mut reveal_id: Option<NodeId> = None;

        ScrollArea::vertical()
            .id_salt("large_files_scroll")
            .auto_shrink([false, false])
            .show_rows(ui, ROW_HEIGHT, self.filtered_files.len(), |ui, row_range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for row_idx in row_range {
                    let node_id = self.filtered_files[row_idx];
                    let node = &tree.nodes[node_id as usize];
                    let (row_rect, resp) = ui.allocate_exact_size(
                        Vec2::new(full_w, ROW_HEIGHT),
                        Sense::click(),
                    );
                    let bg = if resp.hovered() {
                        Color32::from_rgb(36, 41, 52)
                    } else if row_idx % 2 == 1 {
                        Color32::from_rgb(24, 27, 33)
                    } else {
                        Color32::from_rgb(20, 22, 28)
                    };
                    let painter = ui.painter();
                    painter.rect_filled(row_rect, 0.0, bg);

                    let mut x = row_rect.min.x + 8.0;
                    let cy = row_rect.center().y;
                    let path_str = tree.full_path(node_id);

                    painter.circle_filled(egui::pos2(x + 4.0, cy), 4.0, node.ext_cat.color());
                    let path_clip = Rect::from_min_max(
                        egui::pos2(x + 14.0, row_rect.min.y),
                        egui::pos2(x + col_path, row_rect.max.y),
                    );
                    painter.with_clip_rect(path_clip).text(
                        egui::pos2(x + 14.0, cy),
                        egui::Align2::LEFT_CENTER,
                        &path_str,
                        FontId::proportional(12.0),
                        Color32::from_rgb(214, 220, 232),
                    );

                    x += col_path + 6.0;
                    painter.text(
                        egui::pos2(x, cy),
                        egui::Align2::LEFT_CENTER,
                        node.ext_cat.label(),
                        FontId::proportional(11.5),
                        node.ext_cat.color(),
                    );

                    x += col_cat + 6.0;
                    painter.text(
                        egui::pos2(x + col_size, cy),
                        egui::Align2::RIGHT_CENTER,
                        format_bytes(node.size),
                        FontId::monospace(11.5),
                        Color32::from_rgb(230, 234, 240),
                    );

                    x += col_size + 6.0;
                    painter.text(
                        egui::pos2(x + col_alloc, cy),
                        egui::Align2::RIGHT_CENTER,
                        format_bytes(node.allocated),
                        FontId::monospace(11.5),
                        Color32::from_rgb(164, 174, 190),
                    );

                    x += col_alloc + 6.0;
                    painter.text(
                        egui::pos2(x + col_time, cy),
                        egui::Align2::RIGHT_CENTER,
                        format_timestamp(node.modified),
                        FontId::monospace(11.0),
                        Color32::from_rgb(142, 152, 168),
                    );

                    if resp.double_clicked() {
                        reveal_id = Some(node_id);
                    }

                    resp.context_menu(|ui| {
                        if ui.button("在资源管理器中定位").clicked() {
                            scanner::open_in_explorer(&path_str);
                            ui.close_menu();
                        }
                        if ui.button("复制完整路径").clicked() {
                            ui.ctx().copy_text(path_str.clone());
                            copy_msg = Some("已复制路径到剪贴板".to_string());
                            ui.close_menu();
                        }
                        if ui.button("在文件树中定位").clicked() {
                            reveal_id = Some(node_id);
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui
                            .button(
                                RichText::new("移入回收站...")
                                    .color(Color32::from_rgb(255, 118, 118)),
                            )
                            .clicked()
                        {
                            req_delete = Some(DeleteConfirm {
                                node_id,
                                path: path_str,
                                size: node.size,
                                is_dir: false,
                            });
                            ui.close_menu();
                        }
                    });
                }
            });

        if let Some(id) = reveal_id {
            self.active_tab = ActiveTab::Tree;
            self.reveal_node_in_tree(id);
        }
        if let Some(c) = req_delete {
            self.delete_confirm = Some(c);
        }
        if let Some(m) = copy_msg {
            self.toast(m, false);
        }
    }

    fn render_delete_modal(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.delete_confirm.as_ref() else {
            return;
        };
        let path = pending.path.clone();
        let size_str = format_bytes(pending.size);
        let kind = if pending.is_dir { "文件夹" } else { "文件" };

        let mut action: Option<bool> = None;
        egui::Window::new("确认移入回收站")
            .id(Id::new("confirm_delete_modal"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width(480.0);
                ui.label(format!("确定将以下{kind}移入回收站吗？"));
                ui.add_space(6.0);
                ui.colored_label(Color32::from_rgb(255, 208, 118), &path);
                ui.add_space(4.0);
                ui.label(format!("大小: {size_str}"));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new(
                            RichText::new("确认移入回收站")
                                .color(Color32::from_rgb(255, 118, 118)),
                        ))
                        .clicked()
                    {
                        action = Some(true);
                    }
                    if ui.button("取消").clicked() {
                        action = Some(false);
                    }
                });
            });

        if let Some(confirmed) = action {
            let item = self.delete_confirm.take().unwrap();
            if confirmed {
                self.perform_delete(item);
            }
        }
    }
}

impl eframe::App for FastTreeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background_tasks(ctx);
        self.render_top_bar(ctx);
        self.render_status_bar(ctx);
        self.render_treemap_panel(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::from_rgb(20, 22, 28)))
            .show(ctx, |ui| match self.active_tab {
                ActiveTab::Tree => self.render_tree_view(ui),
                ActiveTab::LargeFiles => self.render_large_files_view(ui),
            });

        self.render_delete_modal(ctx);
    }
}

fn header_cell(ui: &mut egui::Ui, label: &str, width: f32, align: Align) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::hover());
    let (pos, anchor) = match align {
        Align::Max => (egui::pos2(rect.max.x, rect.center().y), egui::Align2::RIGHT_CENTER),
        _ => (egui::pos2(rect.min.x, rect.center().y), egui::Align2::LEFT_CENTER),
    };
    ui.painter().text(
        pos,
        anchor,
        label,
        FontId::proportional(12.0),
        Color32::from_rgb(164, 174, 192),
    );
}

fn render_empty_state(ui: &mut egui::Ui) {
    ui.centered_and_justified(|ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.35);
            ui.label(
                RichText::new("FastTree 磁盘空间分析")
                    .size(20.0)
                    .strong()
                    .color(Color32::from_rgb(190, 202, 220)),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "点击顶部盘符或「选择文件夹...」开始极速扫描\n\
                     • 扁平 Arena 内存结构 + 严格虚拟化滚动，百万文件不卡顿\n\
                     • 零同步 Shell 图标调用 + 像素级剪枝 Treemap",
                )
                .color(Color32::from_rgb(130, 140, 158)),
            );
        });
    });
}

fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(20, 22, 28);
    visuals.window_fill = Color32::from_rgb(28, 32, 40);
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(28, 32, 40);
    visuals.selection.bg_fill = Color32::from_rgb(52, 92, 148);
    ctx.set_visuals(visuals);
}

fn setup_chinese_fonts(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\Deng.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("cjk".to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            ctx.set_fonts(fonts);
            return;
        }
    }
}
