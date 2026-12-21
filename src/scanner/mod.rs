pub mod mft;
pub mod walk;

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetLogicalDrives, GetVolumeInformationW,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::model::{DiskTree, ScanMode};

pub const PHASE_MFT_INIT: u64 = 1;
pub const PHASE_MFT_READ: u64 = 2;
pub const PHASE_BUILD_TREE: u64 = 3;
pub const PHASE_WALKING: u64 = 4;

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub root: String,
    pub letter: char,
    pub label: String,
    pub fs_name: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
}

pub struct ScanProgress {
    pub entries_scanned: AtomicU64,
    pub bytes_scanned: AtomicU64,
    pub phase_code: AtomicU64,
    pub cancel: AtomicBool,
}

impl Default for ScanProgress {
    fn default() -> Self {
        Self {
            entries_scanned: AtomicU64::new(0),
            bytes_scanned: AtomicU64::new(0),
            phase_code: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
        }
    }
}

impl ScanProgress {
    pub fn reset(&self) {
        self.entries_scanned.store(0, Ordering::Relaxed);
        self.bytes_scanned.store(0, Ordering::Relaxed);
        self.phase_code.store(0, Ordering::Relaxed);
    }

    pub fn phase_label(&self) -> &'static str {
        match self.phase_code.load(Ordering::Relaxed) {
            PHASE_MFT_INIT => "正在读取 NTFS MFT 卷元数据...",
            PHASE_MFT_READ => "正在直读 NTFS $MFT 主文件表...",
            PHASE_BUILD_TREE => "正在构建目录树与并行排序...",
            PHASE_WALKING => "正在多线程扫描目录...",
            _ => "正在准备扫描...",
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

pub fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn list_logical_drives() -> Vec<DriveInfo> {
    let mut result = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if (mask & (1 << i)) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{letter}:\\");
        let wide_root = to_wide_null(&root);

        let mut free_available = 0u64;
        let mut total_bytes = 0u64;
        let mut total_free = 0u64;
        let ok_space = unsafe {
            GetDiskFreeSpaceExW(
                wide_root.as_ptr(),
                &mut free_available,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok_space == 0 || total_bytes == 0 {
            continue;
        }

        let mut label_buf = [0u16; 128];
        let mut fs_buf = [0u16; 64];
        let ok_vol = unsafe {
            GetVolumeInformationW(
                wide_root.as_ptr(),
                label_buf.as_mut_ptr(),
                label_buf.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_buf.as_mut_ptr(),
                fs_buf.len() as u32,
            )
        };
        let (label, fs_name) = if ok_vol != 0 {
            (utf16_z_to_string(&label_buf), utf16_z_to_string(&fs_buf))
        } else {
            (String::new(), String::new())
        };

        result.push(DriveInfo {
            root,
            letter,
            label,
            fs_name,
            total_bytes,
            used_bytes: total_bytes.saturating_sub(total_free),
        });
    }
    result
}

fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

pub fn relaunch_as_admin() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let op = to_wide_null("runas");
    let file = to_wide_null(&exe_str);
    let ret = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (ret as isize) > 32 {
        Ok(())
    } else {
        Err("用户取消或 UAC 提权启动失败".to_string())
    }
}

pub fn open_in_explorer(path: &str) {
    let _ = Command::new("explorer.exe")
        .arg(format!("/select,{path}"))
        .spawn();
}

/// 解析任意本地盘符路径（例如 `C:\`、`C:\Users\Alice`），返回 (盘符, 子目录分段)
fn split_local_path(target: &str) -> Option<(char, Vec<&str>)> {
    let t = target.trim();
    let bytes = t.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let letter = (bytes[0] as char).to_ascii_uppercase();
    if bytes.len() == 2 {
        return Some((letter, Vec::new()));
    }
    if bytes[2] != b'\\' && bytes[2] != b'/' {
        return None;
    }
    let comps: Vec<&str> = t[3..]
        .split(|c| c == '\\' || c == '/')
        .filter(|s| !s.is_empty())
        .collect();
    Some((letter, comps))
}

fn get_volume_fs(letter: char) -> Option<String> {
    let root = format!("{letter}:\\");
    let wide = to_wide_null(&root);
    let mut fs_buf = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_buf.as_mut_ptr(),
            fs_buf.len() as u32,
        )
    };
    if ok != 0 {
        Some(utf16_z_to_string(&fs_buf))
    } else {
        None
    }
}

/// 统一扫描调度：只要是本地 NTFS 卷上的盘根或任意子目录，都优先走 MFT 直读；
/// 权限不足或路径包含重解析点时自动无缝回退 Win32 并行遍历。
pub fn scan_path(target: &str, progress: Arc<ScanProgress>) -> Result<DiskTree, String> {
    let started = Instant::now();
    let parsed = split_local_path(target);
    let normalized = match &parsed {
        Some((letter, comps)) if comps.is_empty() => format!("{letter}:\\"),
        _ => target.trim().trim_end_matches(&['\\', '/'][..]).to_string(),
    };

    let mut fallback_reason: Option<String> = None;

    if let Some((letter, comps)) = parsed {
        if get_volume_fs(letter).as_deref() == Some("NTFS") {
            match mft::scan_ntfs_mft(letter, &comps, &normalized, progress.clone()) {
                Ok(mut tree) => {
                    tree.scan_mode = ScanMode::NtfsMft;
                    tree.scan_elapsed_ms = started.elapsed().as_millis() as u64;
                    return Ok(tree);
                }
                Err(mft::MftError::Cancelled) => {
                    return Err("扫描已取消".to_string());
                }
                Err(mft::MftError::Fallback(reason)) => {
                    fallback_reason = Some(reason);
                    progress.reset();
                }
            }
        }
    }

    let mut tree = walk::scan_parallel_walk(&normalized, progress)?;
    tree.scan_mode = ScanMode::ParallelWalk;
    tree.fallback_reason = fallback_reason;
    tree.scan_elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(tree)
}
