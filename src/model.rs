use egui::Color32;
use rayon::prelude::*;

pub type NodeId = u32;
pub const INVALID_NODE: NodeId = u32::MAX;

const FLAG_IS_DIR: u8 = 1 << 0;
const FLAG_DELETED: u8 = 1 << 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    NtfsMft,
    ParallelWalk,
}

impl ScanMode {
    pub fn label(self) -> &'static str {
        match self {
            ScanMode::NtfsMft => "NTFS MFT 极速直读",
            ScanMode::ParallelWalk => "多线程目录扫描",
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtCategory {
    Folder = 0,
    Video = 1,
    Audio = 2,
    Image = 3,
    Archive = 4,
    Executable = 5,
    Document = 6,
    Code = 7,
    System = 8,
    Other = 9,
}

impl ExtCategory {
    pub const ALL: [ExtCategory; 10] = [
        ExtCategory::Folder,
        ExtCategory::Video,
        ExtCategory::Audio,
        ExtCategory::Image,
        ExtCategory::Archive,
        ExtCategory::Executable,
        ExtCategory::Document,
        ExtCategory::Code,
        ExtCategory::System,
        ExtCategory::Other,
    ];

    pub fn from_name(name: &str, is_dir: bool) -> Self {
        if is_dir {
            return ExtCategory::Folder;
        }
        let Some(dot) = name.rfind('.') else {
            return ExtCategory::Other;
        };
        if dot + 1 >= name.len() {
            return ExtCategory::Other;
        }
        let ext = &name[dot + 1..];
        let lower = ext.to_ascii_lowercase();
        match lower.as_str() {
            "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg"
            | "rmvb" | "vob" => ExtCategory::Video,
            "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" | "aiff" => {
                ExtCategory::Audio
            }
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff"
            | "psd" | "heic" | "raw" | "cr2" | "nef" | "avif" => ExtCategory::Image,
            "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "bz2" | "zst" | "iso" | "cab" | "dmg"
            | "vhd" | "vhdx" | "wim" => ExtCategory::Archive,
            "exe" | "msi" | "dll" | "bat" | "cmd" | "ps1" | "com" | "scr" | "apk" | "appimage" => {
                ExtCategory::Executable
            }
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "rtf"
            | "csv" | "epub" | "mobi" => ExtCategory::Document,
            "rs" | "js" | "ts" | "tsx" | "jsx" | "py" | "c" | "cpp" | "cc" | "h" | "hpp" | "cs"
            | "java" | "go" | "php" | "rb" | "swift" | "kt" | "html" | "css" | "scss" | "json"
            | "toml" | "yaml" | "yml" | "xml" | "sql" | "sh" | "lua" | "wasm" | "lock" => {
                ExtCategory::Code
            }
            "sys" | "dat" | "bin" | "log" | "tmp" | "bak" | "dmp" | "etl" | "evtx" | "db"
            | "sqlite" | "sqlite3" | "pdb" | "lib" | "obj" | "o" | "a" | "rlib" | "cache"
            | "pak" | "regtrans-ms" | "blf" => ExtCategory::System,
            _ => ExtCategory::Other,
        }
    }

    pub fn color(self) -> Color32 {
        match self {
            ExtCategory::Folder => Color32::from_rgb(76, 130, 200),
            ExtCategory::Video => Color32::from_rgb(209, 91, 91),
            ExtCategory::Audio => Color32::from_rgb(176, 108, 212),
            ExtCategory::Image => Color32::from_rgb(68, 173, 148),
            ExtCategory::Archive => Color32::from_rgb(212, 149, 64),
            ExtCategory::Executable => Color32::from_rgb(222, 114, 72),
            ExtCategory::Document => Color32::from_rgb(78, 152, 224),
            ExtCategory::Code => Color32::from_rgb(104, 184, 102),
            ExtCategory::System => Color32::from_rgb(112, 126, 146),
            ExtCategory::Other => Color32::from_rgb(92, 112, 132),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ExtCategory::Folder => "文件夹",
            ExtCategory::Video => "视频",
            ExtCategory::Audio => "音频",
            ExtCategory::Image => "图片",
            ExtCategory::Archive => "压缩/镜像",
            ExtCategory::Executable => "程序",
            ExtCategory::Document => "文档",
            ExtCategory::Code => "代码",
            ExtCategory::System => "系统/数据",
            ExtCategory::Other => "其他",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Node {
    pub name_offset: u32,
    pub name_len: u16,
    pub ext_cat: ExtCategory,
    flags: u8,
    pub parent: NodeId,
    pub children_start: u32,
    pub children_len: u32,
    pub size: u64,
    pub allocated: u64,
    pub file_count: u32,
    pub dir_count: u32,
    pub modified: i64,
}

impl Node {
    pub fn new(
        name_offset: u32,
        name_len: u16,
        ext_cat: ExtCategory,
        is_dir: bool,
        parent: NodeId,
        size: u64,
        allocated: u64,
        modified: i64,
    ) -> Self {
        Self {
            name_offset,
            name_len,
            ext_cat,
            flags: if is_dir { FLAG_IS_DIR } else { 0 },
            parent,
            children_start: 0,
            children_len: 0,
            size,
            allocated,
            file_count: if is_dir { 0 } else { 1 },
            dir_count: 0,
            modified,
        }
    }

    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.flags & FLAG_IS_DIR) != 0
    }

    #[inline]
    pub fn is_deleted(&self) -> bool {
        (self.flags & FLAG_DELETED) != 0
    }

    #[inline]
    pub fn set_deleted(&mut self) {
        self.flags |= FLAG_DELETED;
    }
}

pub struct DiskTree {
    pub root_path: String,
    pub scan_mode: ScanMode,
    pub fallback_reason: Option<String>,
    pub scan_elapsed_ms: u64,
    pub io_elapsed_ms: u64,
    pub build_elapsed_ms: u64,
    pub nodes: Vec<Node>,
    pub name_pool: String,
    pub children_pool: Vec<NodeId>,
    pub sorted_files: Vec<NodeId>,
    pub version: u64,
}

impl DiskTree {
    pub fn new(root_path: String, scan_mode: ScanMode) -> Self {
        Self {
            root_path,
            scan_mode,
            fallback_reason: None,
            scan_elapsed_ms: 0,
            io_elapsed_ms: 0,
            build_elapsed_ms: 0,
            nodes: Vec::new(),
            name_pool: String::new(),
            children_pool: Vec::new(),
            sorted_files: Vec::new(),
            version: 1,
        }
    }

    pub fn push_name(&mut self, name: &str) -> (u32, u16) {
        let mut s = name;
        if s.len() > u16::MAX as usize {
            let mut end = u16::MAX as usize;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            s = &s[..end];
        }
        let offset = self.name_pool.len().min(u32::MAX as usize) as u32;
        if (offset as usize) + s.len() <= u32::MAX as usize {
            self.name_pool.push_str(s);
            (offset, s.len() as u16)
        } else {
            (0, 0)
        }
    }

    #[inline]
    pub fn node_name(&self, id: NodeId) -> &str {
        let Some(node) = self.nodes.get(id as usize) else {
            return "";
        };
        let start = node.name_offset as usize;
        let end = start + node.name_len as usize;
        if end <= self.name_pool.len() {
            &self.name_pool[start..end]
        } else {
            ""
        }
    }

    #[inline]
    pub fn children(&self, id: NodeId) -> &[NodeId] {
        let Some(node) = self.nodes.get(id as usize) else {
            return &[];
        };
        let start = node.children_start as usize;
        let end = start + node.children_len as usize;
        if end <= self.children_pool.len() {
            &self.children_pool[start..end]
        } else {
            &[]
        }
    }

    pub fn full_path(&self, id: NodeId) -> String {
        if self.nodes.is_empty() || id == 0 {
            return self.root_path.clone();
        }
        let mut parts: Vec<&str> = Vec::with_capacity(12);
        let mut cur = id;
        let mut guard = 0usize;
        while cur != 0 && cur != INVALID_NODE && guard < 1024 {
            let Some(node) = self.nodes.get(cur as usize) else {
                break;
            };
            parts.push(self.node_name(cur));
            cur = node.parent;
            guard += 1;
        }
        let mut out = String::with_capacity(self.root_path.len() + parts.len() * 16);
        out.push_str(&self.root_path);
        for part in parts.into_iter().rev() {
            if !out.ends_with('\\') && !out.ends_with('/') {
                out.push('\\');
            }
            out.push_str(part);
        }
        out
    }

    pub fn ancestors(&self, id: NodeId) -> Vec<NodeId> {
        let mut chain = Vec::new();
        let mut cur = id;
        let mut guard = 0usize;
        while cur != INVALID_NODE && (cur as usize) < self.nodes.len() && guard < 1024 {
            chain.push(cur);
            if cur == 0 {
                break;
            }
            cur = self.nodes[cur as usize].parent;
            guard += 1;
        }
        chain.reverse();
        chain
    }

    /// 扁平 CSR 入口：零 Vec<Vec<NodeId>> 堆分配，迭代 BFS 聚合 + 并行切片排序 + 缓存友好全量文件排序。
    pub fn finalize_csr(&mut self, child_offsets: &[u32], children_pool: Vec<NodeId>) {
        let n = self.nodes.len();
        if n == 0 {
            return;
        }
        self.children_pool = children_pool;
        let pool_len = self.children_pool.len();

        for i in 0..n {
            let start = child_offsets.get(i).copied().unwrap_or(0) as usize;
            let end = child_offsets.get(i + 1).copied().unwrap_or(start as u32) as usize;
            let s = start.min(pool_len);
            let e = end.min(pool_len).max(s);
            self.nodes[i].children_start = s as u32;
            self.nodes[i].children_len = (e - s) as u32;
        }

        // 1. 构建 BFS 遍历序（防止深层目录递归栈溢出）
        let mut order: Vec<NodeId> = Vec::with_capacity(n);
        let mut visited = vec![false; n];
        visited[0] = true;
        order.push(0);
        let mut head = 0usize;
        while head < order.len() {
            let u = order[head] as usize;
            head += 1;
            let start = self.nodes[u].children_start as usize;
            let end = start + self.nodes[u].children_len as usize;
            for &child in &self.children_pool[start..end] {
                let ci = child as usize;
                if ci < n && !visited[ci] {
                    visited[ci] = true;
                    order.push(child);
                }
            }
        }

        // 2. 逆序自底向上聚合
        for &u_id in order.iter().rev() {
            let u = u_id as usize;
            if !self.nodes[u].is_dir() {
                continue;
            }
            let start = self.nodes[u].children_start as usize;
            let end = start + self.nodes[u].children_len as usize;
            let mut sum_size = 0u64;
            let mut sum_alloc = 0u64;
            let mut sum_files = 0u32;
            let mut sum_dirs = 0u32;
            let mut max_mod = self.nodes[u].modified;
            for &child in &self.children_pool[start..end] {
                let c = &self.nodes[child as usize];
                if c.is_deleted() {
                    continue;
                }
                sum_size = sum_size.saturating_add(c.size);
                sum_alloc = sum_alloc.saturating_add(c.allocated);
                sum_files = sum_files.saturating_add(c.file_count);
                if c.is_dir() {
                    sum_dirs = sum_dirs.saturating_add(1).saturating_add(c.dir_count);
                }
                if c.modified > max_mod {
                    max_mod = c.modified;
                }
            }
            self.nodes[u].size = sum_size;
            self.nodes[u].allocated = sum_alloc;
            self.nodes[u].file_count = sum_files;
            self.nodes[u].dir_count = sum_dirs;
            self.nodes[u].modified = max_mod;
        }

        // 3. 并行排序每个目录的不相交子节点切片（零 unsafe）
        {
            let nodes_ref = &self.nodes;
            let pool_ref = self.name_pool.as_str();
            let name_of = |id: NodeId| -> &str {
                let node = &nodes_ref[id as usize];
                let start = node.name_offset as usize;
                let end = start + node.name_len as usize;
                if end <= pool_ref.len() {
                    &pool_ref[start..end]
                } else {
                    ""
                }
            };

            let mut slices: Vec<&mut [NodeId]> = Vec::new();
            let mut rest = self.children_pool.as_mut_slice();
            let mut consumed = 0usize;
            for i in 0..n {
                let start = child_offsets.get(i).copied().unwrap_or(0) as usize;
                let end = child_offsets.get(i + 1).copied().unwrap_or(start as u32) as usize;
                let s = start.min(pool_len);
                let e = end.min(pool_len).max(s);
                if e <= s {
                    continue;
                }
                if s > consumed {
                    let (_, after) = rest.split_at_mut(s - consumed);
                    rest = after;
                }
                let len = e - s;
                let (seg, after) = rest.split_at_mut(len);
                rest = after;
                consumed = e;
                if seg.len() > 1 {
                    slices.push(seg);
                }
            }

            slices.par_iter_mut().for_each(|children| {
                children.sort_unstable_by(|&a, &b| {
                    let na = &nodes_ref[a as usize];
                    let nb = &nodes_ref[b as usize];
                    nb.size
                        .cmp(&na.size)
                        .then_with(|| nb.allocated.cmp(&na.allocated))
                        .then_with(|| name_of(a).cmp(name_of(b)))
                });
            });
        }

        // 4. 收集紧凑 (size, node_id) 数组并行排序，避免直接随机访问 56 字节 Node 造成 L3 未命中
        let mut pairs: Vec<(u64, NodeId)> = Vec::with_capacity(order.len());
        for &id in &order {
            let node = &self.nodes[id as usize];
            if !node.is_dir() && !node.is_deleted() {
                pairs.push((node.size, id));
            }
        }
        pairs.par_sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        self.sorted_files = pairs.into_iter().map(|(_, id)| id).collect();
        self.version = self.version.wrapping_add(1);
    }

    /// 便捷入口：由邻接表 `Vec<Vec<NodeId>>` 转为扁平 CSR 调用 `finalize_csr`。
    #[cfg(test)]
    pub fn finalize(&mut self, mut child_lists: Vec<Vec<NodeId>>) {
        let n = self.nodes.len();
        if n == 0 {
            return;
        }
        child_lists.resize_with(n, Vec::new);
        let total: usize = child_lists.iter().map(|v| v.len()).sum();
        let mut offsets = Vec::with_capacity(n + 1);
        let mut pool = Vec::with_capacity(total);
        offsets.push(0);
        for list in child_lists {
            pool.extend_from_slice(&list);
            offsets.push(pool.len() as u32);
        }
        self.finalize_csr(&offsets, pool);
    }

    pub fn mark_deleted(&mut self, id: NodeId) {
        let idx = id as usize;
        if id == 0 || idx >= self.nodes.len() || self.nodes[idx].is_deleted() {
            return;
        }

        let delta_size = self.nodes[idx].size;
        let delta_alloc = self.nodes[idx].allocated;
        let delta_files = self.nodes[idx].file_count;
        let delta_dirs = if self.nodes[idx].is_dir() {
            self.nodes[idx].dir_count.saturating_add(1)
        } else {
            0
        };
        let parent_id = self.nodes[idx].parent;

        // 迭代标记自身及全部后代为 deleted
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            let ci = cur as usize;
            if ci >= self.nodes.len() || self.nodes[ci].is_deleted() {
                continue;
            }
            self.nodes[ci].set_deleted();
            let start = self.nodes[ci].children_start as usize;
            let len = self.nodes[ci].children_len as usize;
            let end = (start + len).min(self.children_pool.len());
            for &ch in &self.children_pool[start..end] {
                stack.push(ch);
            }
        }

        // 沿父链向上扣减统计值
        let mut cur = parent_id;
        let mut guard = 0usize;
        while cur != INVALID_NODE && (cur as usize) < self.nodes.len() && guard < 1024 {
            let p = &mut self.nodes[cur as usize];
            p.size = p.size.saturating_sub(delta_size);
            p.allocated = p.allocated.saturating_sub(delta_alloc);
            p.file_count = p.file_count.saturating_sub(delta_files);
            p.dir_count = p.dir_count.saturating_sub(delta_dirs);
            if cur == 0 {
                break;
            }
            cur = p.parent;
            guard += 1;
        }

        // 重排直接父节点子节点，把已删除项挪到末尾
        if parent_id != INVALID_NODE && (parent_id as usize) < self.nodes.len() {
            let start = self.nodes[parent_id as usize].children_start as usize;
            let len = self.nodes[parent_id as usize].children_len as usize;
            let end = (start + len).min(self.children_pool.len());
            let nodes_ref = &self.nodes;
            self.children_pool[start..end].sort_unstable_by(|&a, &b| {
                let na = &nodes_ref[a as usize];
                let nb = &nodes_ref[b as usize];
                na.is_deleted()
                    .cmp(&nb.is_deleted())
                    .then_with(|| nb.size.cmp(&na.size))
            });
        }

        self.version = self.version.wrapping_add(1);
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        if b >= 100.0 * MB {
            format!("{:.1} MB", b / MB)
        } else {
            format!("{:.2} MB", b / MB)
        }
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_count(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// 将 Windows FILETIME（1601-01-01 起 100ns 计）转为 Unix 秒
pub fn filetime_to_unix_secs(ft: u64) -> i64 {
    const EPOCH_DIFF_SECS: i64 = 11_644_473_600;
    if ft == 0 {
        return 0;
    }
    let secs = (ft / 10_000_000) as i64;
    secs - EPOCH_DIFF_SECS
}

/// 纯算法将 Unix 秒转为本地偏移友好的 UTC+8 时间文本（YYYY-MM-DD HH:MM）
pub fn format_timestamp(unix_secs: i64) -> String {
    if unix_secs <= 0 {
        return "-".to_string();
    }
    // 加上 +8 小时用于中国常见桌面展示，避免额外依赖 chrono/time
    let adjusted = unix_secs + 8 * 3600;
    let days = adjusted.div_euclid(86_400);
    let secs_of_day = adjusted.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// Howard Hinnant 公历转换算法（Unix days -> Y-M-D）
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_aggregate_sort_and_delete() {
        let mut tree = DiskTree::new("C:\\".into(), ScanMode::ParallelWalk);
        let (off, len) = tree.push_name("C:\\");
        tree.nodes.push(Node::new(off, len, ExtCategory::Folder, true, INVALID_NODE, 0, 0, 0));

        let (off, len) = tree.push_name("sub");
        tree.nodes.push(Node::new(off, len, ExtCategory::Folder, true, 0, 0, 0, 100));

        let (off, len) = tree.push_name("big.mp4");
        tree.nodes.push(Node::new(off, len, ExtCategory::Video, false, 1, 5000, 8192, 200));

        let (off, len) = tree.push_name("small.txt");
        tree.nodes.push(Node::new(off, len, ExtCategory::Document, false, 0, 100, 4096, 150));

        let child_lists = vec![vec![3, 1], vec![2], vec![], vec![]];
        tree.finalize(child_lists);

        assert_eq!(tree.nodes[0].size, 5100);
        assert_eq!(tree.nodes[0].allocated, 12288);
        assert_eq!(tree.nodes[0].file_count, 2);
        assert_eq!(tree.nodes[0].dir_count, 1);
        assert_eq!(tree.children(0), &[1, 3]);
        assert_eq!(tree.sorted_files, vec![2, 3]);
        assert_eq!(tree.full_path(2), "C:\\sub\\big.mp4");

        tree.mark_deleted(1);
        assert!(tree.nodes[1].is_deleted());
        assert!(tree.nodes[2].is_deleted());
        assert_eq!(tree.nodes[0].size, 100);
        assert_eq!(tree.nodes[0].allocated, 4096);
        assert_eq!(tree.nodes[0].file_count, 1);
        assert_eq!(tree.nodes[0].dir_count, 0);
        assert_eq!(tree.children(0)[0], 3);
    }

    #[test]
    fn formatters_work() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024 * 1024 * 5), "5.00 MB");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_timestamp(0), "-");
        // 2024-01-01 00:00:00 UTC -> 2024-01-01 08:00 UTC+8
        assert_eq!(format_timestamp(1_704_067_200), "2024-01-01 08:00");
    }
}
