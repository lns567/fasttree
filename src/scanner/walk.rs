use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
    WIN32_FIND_DATAW,
};

use crate::model::{
    filetime_to_unix_secs, DiskTree, ExtCategory, Node, NodeId, ScanMode, INVALID_NODE,
};
use crate::scanner::mft::build_tree_csr;
use crate::scanner::{to_wide_null, ScanProgress, PHASE_BUILD_TREE, PHASE_WALKING};

const CLUSTER_SIZE: u64 = 4096;

struct FindHandle(HANDLE);

impl Drop for FindHandle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            unsafe {
                FindClose(self.0);
            }
        }
    }
}

struct DirEntryData {
    name: String,
    is_dir: bool,
    is_reparse: bool,
    size: u64,
    allocated: u64,
    modified: i64,
}

struct WalkBuilder {
    tree: DiskTree,
}

/// 将普通 Windows 路径转换为 `\\?\` 长路径前缀的搜索通配符
fn make_search_pattern(dir_path: &str) -> String {
    let trimmed = dir_path.trim_end_matches(&['\\', '/'][..]);
    if trimmed.starts_with(r"\\?\") {
        format!(r"{trimmed}\*")
    } else if let Some(rest) = trimmed.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}\*")
    } else {
        format!(r"\\?\{trimmed}\*")
    }
}

#[inline]
fn decode_win32_filename(buf: &[u16; 260], out: &mut String) -> bool {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    // 跳过 "." 和 ".."
    if len == 0 || (len == 1 && buf[0] == b'.' as u16) {
        return false;
    }
    if len == 2 && buf[0] == b'.' as u16 && buf[1] == b'.' as u16 {
        return false;
    }
    out.clear();
    for ch in std::char::decode_utf16(buf[..len].iter().copied()) {
        out.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    true
}

fn read_dir_win32(dir_path: &str) -> Vec<DirEntryData> {
    let pattern = make_search_pattern(dir_path);
    let wide = to_wide_null(&pattern);
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };

    let handle = unsafe {
        FindFirstFileExW(
            wide.as_ptr(),
            FindExInfoBasic, // 跳过 8.3 短名查询，显著减少内核拷贝开销
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH, // 批量预取目录项，大幅降低系统调用次数
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let _guard = FindHandle(handle);

    let mut entries = Vec::new();
    let mut name_scratch = String::with_capacity(64);

    loop {
        if decode_win32_filename(&data.cFileName, &mut name_scratch) {
            let attrs = data.dwFileAttributes;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
            let (size, allocated) = if is_dir {
                (0, 0)
            } else {
                let s = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                let a = if s == 0 {
                    0
                } else {
                    s.div_ceil(CLUSTER_SIZE) * CLUSTER_SIZE
                };
                (s, a)
            };
            let ft = ((data.ftLastWriteTime.dwHighDateTime as u64) << 32)
                | (data.ftLastWriteTime.dwLowDateTime as u64);
            let modified = filetime_to_unix_secs(ft);

            entries.push(DirEntryData {
                name: name_scratch.clone(),
                is_dir,
                is_reparse,
                size,
                allocated,
                modified,
            });
        }

        let ok = unsafe { FindNextFileW(handle, &mut data) };
        if ok == 0 {
            break;
        }
    }

    entries
}

fn spawn_walk_dir<'scope>(
    s: &rayon::Scope<'scope>,
    builder: &'scope Mutex<WalkBuilder>,
    progress: &'scope Arc<ScanProgress>,
    dir_id: NodeId,
    dir_path: String,
) {
    if progress.is_cancelled() {
        return;
    }

    let entries = read_dir_win32(&dir_path);
    if entries.is_empty() {
        return;
    }

    let mut local_bytes = 0u64;
    let local_count = entries.len() as u64;
    let mut subdirs: Vec<(NodeId, String)> = Vec::new();

    {
        let mut guard = builder.lock().unwrap();
        let tree = &mut guard.tree;
        tree.nodes.reserve(entries.len());

        for entry in entries {
            local_bytes = local_bytes.saturating_add(entry.size);
            let cat = ExtCategory::from_name(&entry.name, entry.is_dir);
            let (off, len) = tree.push_name(&entry.name);
            let new_id = tree.nodes.len() as NodeId;
            tree.nodes.push(Node::new(
                off,
                len,
                cat,
                entry.is_dir,
                dir_id,
                entry.size,
                entry.allocated,
                entry.modified,
            ));

            // 跳过重解析点（Junction / 符号链接），避免死循环和重复计体积
            if entry.is_dir && !entry.is_reparse {
                let mut child_path =
                    String::with_capacity(dir_path.len() + 1 + entry.name.len());
                child_path.push_str(dir_path.trim_end_matches(&['\\', '/'][..]));
                child_path.push('\\');
                child_path.push_str(&entry.name);
                subdirs.push((new_id, child_path));
            }
        }
    }

    progress
        .entries_scanned
        .fetch_add(local_count, Ordering::Relaxed);
    progress
        .bytes_scanned
        .fetch_add(local_bytes, Ordering::Relaxed);

    // 动态工作窃取派发，彻底消除层间 Barrier 等待
    for (child_id, child_path) in subdirs {
        s.spawn(move |s2| {
            spawn_walk_dir(s2, builder, progress, child_id, child_path);
        });
    }
}

pub fn scan_parallel_walk(root_path: &str, progress: Arc<ScanProgress>) -> Result<DiskTree, String> {
    let io_start = Instant::now();
    progress.phase_code.store(PHASE_WALKING, Ordering::Relaxed);

    if !std::path::Path::new(root_path).exists() {
        return Err(format!("路径不存在: {root_path}"));
    }

    let mut tree = DiskTree::new(root_path.to_string(), ScanMode::ParallelWalk);
    let (root_off, root_len) = tree.push_name(root_path);
    tree.nodes.push(Node::new(
        root_off,
        root_len,
        ExtCategory::Folder,
        true,
        INVALID_NODE,
        0,
        0,
        0,
    ));

    let builder = Mutex::new(WalkBuilder { tree });
    let root_owned = root_path.to_string();

    rayon::scope(|s| {
        spawn_walk_dir(s, &builder, &progress, 0, root_owned);
    });

    if progress.is_cancelled() {
        return Err("扫描已取消".to_string());
    }

    let io_elapsed_ms = io_start.elapsed().as_millis() as u64;
    let build_start = Instant::now();
    progress
        .phase_code
        .store(PHASE_BUILD_TREE, Ordering::Relaxed);

    let mut tree = builder.into_inner().unwrap().tree;
    let (offsets, pool) = build_tree_csr(&tree.nodes);
    tree.finalize_csr(&offsets, pool);
    tree.io_elapsed_ms = io_elapsed_ms;
    tree.build_elapsed_ms = build_start.elapsed().as_millis() as u64;
    Ok(tree)
}
