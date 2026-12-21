use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Instant;

use rayon::prelude::*;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, SetFilePointerEx, FILE_BEGIN, FILE_FLAG_SEQUENTIAL_SCAN,
    FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::FSCTL_GET_NTFS_VOLUME_DATA;
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::model::{
    filetime_to_unix_secs, DiskTree, ExtCategory, Node, NodeId, ScanMode, INVALID_NODE,
};
use crate::scanner::{
    to_wide_null, ScanProgress, PHASE_BUILD_TREE, PHASE_MFT_INIT, PHASE_MFT_READ,
};

const MFT_RECORD_ROOT: u32 = 5;
const READ_CHUNK_SIZE: usize = 16 * 1024 * 1024; // 16 MiB 顺序大块读取
const PARSE_BATCH_RECORDS: usize = 512; // 每个 rayon 任务处理 512 条记录
const IO_RING_BUFFERS: usize = 3; // 3 缓冲重叠 IO 与 CPU 解析

const FLAG_IN_USE: u8 = 1 << 0;
const FLAG_IS_DIR: u8 = 1 << 1;

pub enum MftError {
    Cancelled,
    Fallback(String),
}

struct VolumeHandle(HANDLE);

// Win32 文件/卷句柄可安全转移所有权到单一工作线程（只读顺序访问，无跨线程共享）
unsafe impl Send for VolumeHandle {}

impl Drop for VolumeHandle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NtfsVolumeData {
    bytes_per_sector: u32,
    bytes_per_cluster: u32,
    record_size: u32,
    mft_valid_data_length: u64,
    mft_start_lcn: i64,
}

#[derive(Clone, Copy, Default)]
struct CompactRecord {
    parent_mft: u32,
    name_off: u32,
    name_len: u16,
    flags_prio: u8, // bit 0: in_use, bit 1: is_dir, bits 4..6: ns_prio
    size: u64,
    allocated: u64,
    modified: i64,
}

impl CompactRecord {
    #[inline]
    fn in_use(self) -> bool {
        (self.flags_prio & FLAG_IN_USE) != 0
    }

    #[inline]
    fn is_dir(self) -> bool {
        (self.flags_prio & FLAG_IS_DIR) != 0
    }

    #[inline]
    fn name<'a>(self, pool: &'a str) -> &'a str {
        let start = self.name_off as usize;
        let end = start + self.name_len as usize;
        if end <= pool.len() {
            &pool[start..end]
        } else {
            ""
        }
    }
}

struct ExtRecord {
    base_record: u32,
    parent_mft: u32,
    name_off: u32,
    name_len: u16,
    ns_prio: u8,
    size: u64,
    allocated: u64,
    modified: i64,
}

enum IoMsg {
    Data { buf: Vec<u8>, valid_len: usize },
    Sparse(usize),
    Error(MftError),
    Done,
}

struct ParsedBatch {
    records: Vec<CompactRecord>,
    names: String,
    exts: Vec<ExtRecord>,
    count: u64,
    bytes: u64,
}

#[inline]
fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn read_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off], b[off + 1], b[off + 2], b[off + 3], b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ])
}

#[inline]
fn read_i64(b: &[u8], off: usize) -> i64 {
    read_u64(b, off) as i64
}

#[inline]
fn read_mft_ref(b: &[u8], off: usize) -> u64 {
    read_u64(b, off) & 0x0000_FFFF_FFFF_FFFF
}

/// 应用 NTFS Update Sequence Array (USA) 扇区末尾校验修复
pub fn apply_usa_fixup(record: &mut [u8], bytes_per_sector: usize) -> bool {
    if record.len() < 48 || bytes_per_sector < 512 || record.len() % bytes_per_sector != 0 {
        return false;
    }
    let usa_offset = read_u16(record, 0x04) as usize;
    let usa_count = read_u16(record, 0x06) as usize;
    let sector_count = record.len() / bytes_per_sector;
    if usa_count < 2 || usa_count - 1 != sector_count {
        return false;
    }
    let usa_end = usa_offset + usa_count * 2;
    if usa_end > record.len() {
        return false;
    }
    let usn = [record[usa_offset], record[usa_offset + 1]];
    for i in 0..sector_count {
        let sector_end = (i + 1) * bytes_per_sector;
        if record[sector_end - 2] != usn[0] || record[sector_end - 1] != usn[1] {
            return false;
        }
        let orig_off = usa_offset + 2 + i * 2;
        record[sector_end - 2] = record[orig_off];
        record[sector_end - 1] = record[orig_off + 1];
    }
    true
}

/// 解析 NTFS Mapping Pairs Data Runs，返回 (start_lcn, cluster_count)，稀疏 run 的 start_lcn 为 -1
pub fn parse_data_runs(bytes: &[u8]) -> Vec<(i64, u64)> {
    let mut runs = Vec::new();
    let mut pos = 0usize;
    let mut current_lcn = 0i64;

    while pos < bytes.len() {
        let header = bytes[pos];
        if header == 0 {
            break;
        }
        pos += 1;
        let len_size = (header & 0x0F) as usize;
        let off_size = ((header >> 4) & 0x0F) as usize;
        if len_size == 0 || len_size > 8 || off_size > 8 || pos + len_size + off_size > bytes.len() {
            break;
        }

        let mut run_len = 0u64;
        for i in 0..len_size {
            run_len |= (bytes[pos + i] as u64) << (i * 8);
        }
        pos += len_size;

        if off_size == 0 {
            runs.push((-1, run_len));
            continue;
        }

        let mut rel_off = 0i64;
        for i in 0..off_size {
            rel_off |= (bytes[pos + i] as i64) << (i * 8);
        }
        let sign_bit = 1i64 << (off_size * 8 - 1);
        if (rel_off & sign_bit) != 0 && off_size < 8 {
            rel_off |= !((1i64 << (off_size * 8)) - 1);
        }
        pos += off_size;

        current_lcn = current_lcn.wrapping_add(rel_off);
        runs.push((current_lcn, run_len));
    }

    runs
}

fn read_at_exact(handle: HANDLE, offset: u64, buf: &mut [u8]) -> Result<usize, MftError> {
    let mut new_pos = 0i64;
    let ok_seek = unsafe { SetFilePointerEx(handle, offset as i64, &mut new_pos, FILE_BEGIN) };
    if ok_seek == 0 {
        return Err(MftError::Fallback(format!(
            "定位卷偏移失败 (err={})",
            unsafe { GetLastError() }
        )));
    }
    let mut total_read = 0usize;
    while total_read < buf.len() {
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                handle,
                buf[total_read..].as_mut_ptr() as *mut _,
                (buf.len() - total_read) as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(MftError::Fallback(format!(
                "读取卷数据失败 (err={})",
                unsafe { GetLastError() }
            )));
        }
        if read == 0 {
            break;
        }
        total_read += read as usize;
    }
    Ok(total_read)
}

fn get_ntfs_volume_data(handle: HANDLE) -> Result<NtfsVolumeData, MftError> {
    let mut out_buf = [0u8; 128];
    let mut bytes_returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            out_buf.as_mut_ptr() as *mut _,
            out_buf.len() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || bytes_returned < 96 {
        return Err(MftError::Fallback(format!(
            "获取 NTFS 卷信息失败 (err={})",
            unsafe { GetLastError() }
        )));
    }

    let bytes_per_sector = read_u32(&out_buf, 0x28);
    let bytes_per_cluster = read_u32(&out_buf, 0x2C);
    let record_size = read_u32(&out_buf, 0x30);
    let mft_valid_data_length = read_u64(&out_buf, 0x38);
    let mft_start_lcn = read_i64(&out_buf, 0x40);

    if bytes_per_sector < 512
        || bytes_per_cluster < bytes_per_sector
        || !(512..=4096).contains(&record_size)
        || mft_start_lcn <= 0
    {
        return Err(MftError::Fallback("NTFS 卷参数超出常规范围".to_string()));
    }

    Ok(NtfsVolumeData {
        bytes_per_sector,
        bytes_per_cluster,
        record_size,
        mft_valid_data_length,
        mft_start_lcn,
    })
}

fn extract_mft_data_runs(
    handle: HANDLE,
    vol: &NtfsVolumeData,
    rec0: &[u8],
) -> Result<Vec<(i64, u64)>, MftError> {
    let mut runs = Vec::new();
    let mut attr_list_data: Vec<u8> = Vec::new();
    let mut has_attr_list = false;

    collect_data_runs_from_record(
        rec0,
        &mut runs,
        &mut has_attr_list,
        &mut attr_list_data,
        vol,
        handle,
    )?;

    if has_attr_list && !attr_list_data.is_empty() {
        let mut ext_records = Vec::new();
        let mut pos = 0usize;
        while pos + 26 <= attr_list_data.len() {
            let attr_type = read_u32(&attr_list_data, pos);
            let entry_len = read_u16(&attr_list_data, pos + 4) as usize;
            let name_len = attr_list_data[pos + 6];
            if entry_len < 26 || pos + entry_len > attr_list_data.len() {
                break;
            }
            if attr_type == 0x80 && name_len == 0 {
                let mft_ref = read_mft_ref(&attr_list_data, pos + 16);
                if mft_ref != 0 && !ext_records.contains(&mft_ref) {
                    ext_records.push(mft_ref);
                }
            }
            pos += entry_len;
        }

        for ext_id in ext_records {
            if let Some(ext_rec) = read_single_mft_record(handle, vol, &runs, ext_id) {
                let mut ignored_has = false;
                let mut ignored_buf = Vec::new();
                let _ = collect_data_runs_from_record(
                    &ext_rec,
                    &mut runs,
                    &mut ignored_has,
                    &mut ignored_buf,
                    vol,
                    handle,
                );
            }
        }
    }

    if runs.is_empty() {
        return Err(MftError::Fallback("未能解析出 $MFT Data Runs".to_string()));
    }
    Ok(runs)
}

fn collect_data_runs_from_record(
    rec: &[u8],
    runs: &mut Vec<(i64, u64)>,
    has_attr_list: &mut bool,
    attr_list_data: &mut Vec<u8>,
    vol: &NtfsVolumeData,
    handle: HANDLE,
) -> Result<(), MftError> {
    if rec.len() < 48 || &rec[0..4] != b"FILE" {
        return Ok(());
    }
    let mut pos = read_u16(rec, 0x14) as usize;
    while pos + 16 <= rec.len() {
        let attr_type = read_u32(rec, pos);
        if attr_type == 0xFFFF_FFFF {
            break;
        }
        let attr_len = read_u32(rec, pos + 4) as usize;
        if attr_len < 16 || pos + attr_len > rec.len() {
            break;
        }
        let non_resident = rec[pos + 8];
        let name_len = rec[pos + 9];

        if attr_type == 0x80 && name_len == 0 && non_resident != 0 && attr_len >= 0x40 {
            let run_off = read_u16(rec, pos + 0x20) as usize;
            if run_off < attr_len {
                runs.extend(parse_data_runs(&rec[pos + run_off..pos + attr_len]));
            }
        } else if attr_type == 0x20 {
            *has_attr_list = true;
            if non_resident == 0 && attr_len >= 24 {
                let val_len = read_u32(rec, pos + 0x10) as usize;
                let val_off = read_u16(rec, pos + 0x14) as usize;
                if val_off + val_len <= attr_len {
                    attr_list_data.extend_from_slice(&rec[pos + val_off..pos + val_off + val_len]);
                }
            } else if non_resident != 0 && attr_len >= 0x40 {
                let run_off = read_u16(rec, pos + 0x20) as usize;
                let real_size = read_u64(rec, pos + 0x30) as usize;
                if run_off < attr_len && real_size > 0 && real_size < 16 * 1024 * 1024 {
                    let list_runs = parse_data_runs(&rec[pos + run_off..pos + attr_len]);
                    let bpc = vol.bytes_per_cluster as u64;
                    let mut buf = Vec::with_capacity(real_size);
                    for (lcn, count) in list_runs {
                        if lcn < 0 {
                            continue;
                        }
                        let run_bytes = (count * bpc) as usize;
                        let to_read = run_bytes.min(real_size.saturating_sub(buf.len()));
                        if to_read == 0 {
                            break;
                        }
                        let aligned = to_read.div_ceil(vol.bytes_per_sector as usize)
                            * vol.bytes_per_sector as usize;
                        let mut tmp = vec![0u8; aligned];
                        if let Ok(n) = read_at_exact(handle, (lcn as u64) * bpc, &mut tmp) {
                            buf.extend_from_slice(&tmp[..to_read.min(n)]);
                        }
                    }
                    attr_list_data.extend_from_slice(&buf);
                }
            }
        }
        pos += attr_len;
    }
    Ok(())
}

fn read_single_mft_record(
    handle: HANDLE,
    vol: &NtfsVolumeData,
    runs: &[(i64, u64)],
    record_idx: u64,
) -> Option<Vec<u8>> {
    let rec_size = vol.record_size as u64;
    let bpc = vol.bytes_per_cluster as u64;
    let target_byte = record_idx * rec_size;
    let mut cursor = 0u64;
    for &(lcn, count) in runs {
        let span = count * bpc;
        if target_byte >= cursor && target_byte + rec_size <= cursor + span {
            if lcn < 0 {
                return None;
            }
            let disk_off = (lcn as u64) * bpc + (target_byte - cursor);
            let mut buf = vec![0u8; vol.record_size as usize];
            if read_at_exact(handle, disk_off, &mut buf).ok()? == buf.len()
                && &buf[0..4] == b"FILE"
                && apply_usa_fixup(&mut buf, vol.bytes_per_sector as usize)
            {
                return Some(buf);
            }
            return None;
        }
        cursor += span;
    }
    None
}

#[inline]
fn ns_priority(ns: u8) -> u8 {
    match ns {
        1 | 3 => 3, // Win32 / Win32&DOS 最高优先级
        0 => 2,     // POSIX
        2 => 1,     // DOS 8.3 短名最低
        _ => 0,
    }
}

/// 零堆分配栈上解码 UTF-16LE 文件名并追加到分片名称池
#[inline]
fn decode_name_into(rec: &[u8], utf16_base: usize, fn_len: usize, names: &mut String) -> (u32, u16) {
    let mut u16s = [0u16; 256];
    let take = fn_len.min(256);
    for i in 0..take {
        u16s[i] = read_u16(rec, utf16_base + i * 2);
    }
    let off = names.len() as u32;
    for ch in std::char::decode_utf16(u16s[..take].iter().copied()) {
        names.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    let byte_len = (names.len() - off as usize).min(u16::MAX as usize) as u16;
    (off, byte_len)
}

fn parse_batch(batch: &mut [u8], rec_size: usize, bytes_per_sector: usize) -> ParsedBatch {
    let n_recs = batch.len() / rec_size;
    let mut records = Vec::with_capacity(n_recs);
    let mut names = String::with_capacity(n_recs * 14);
    let mut exts = Vec::new();
    let mut count = 0u64;
    let mut bytes = 0u64;

    for i in 0..n_recs {
        let rec = &mut batch[i * rec_size..(i + 1) * rec_size];
        if rec.len() < 48 || &rec[0..4] != b"FILE" {
            records.push(CompactRecord::default());
            continue;
        }
        let flags = read_u16(rec, 0x16);
        if (flags & 0x01) == 0 || !apply_usa_fixup(rec, bytes_per_sector) {
            records.push(CompactRecord::default());
            continue;
        }

        let is_dir = (flags & 0x02) != 0;
        let base_record = read_mft_ref(rec, 0x20);
        let mut parent_mft = 0u32;
        let mut name_off = 0u32;
        let mut name_len = 0u16;
        let mut best_prio = 0u8;
        let mut size = 0u64;
        let mut allocated = 0u64;
        let mut modified = 0i64;

        let mut pos = read_u16(rec, 0x14) as usize;
        while pos + 16 <= rec.len() {
            let attr_type = read_u32(rec, pos);
            if attr_type == 0xFFFF_FFFF {
                break;
            }
            let attr_len = read_u32(rec, pos + 4) as usize;
            if attr_len < 16 || pos + attr_len > rec.len() {
                break;
            }
            let non_resident = rec[pos + 8];
            let attr_name_len = rec[pos + 9];
            let attr_flags = read_u16(rec, pos + 0x0C);

            match attr_type {
                // $STANDARD_INFORMATION
                0x10 if non_resident == 0 && attr_len >= 0x18 => {
                    let val_len = read_u32(rec, pos + 0x10) as usize;
                    let val_off = read_u16(rec, pos + 0x14) as usize;
                    if val_len >= 16 && val_off + 16 <= attr_len {
                        modified = filetime_to_unix_secs(read_u64(rec, pos + val_off + 8));
                    }
                }
                // $FILE_NAME
                0x30 if non_resident == 0 && attr_len >= 0x18 => {
                    let val_len = read_u32(rec, pos + 0x10) as usize;
                    let val_off = read_u16(rec, pos + 0x14) as usize;
                    if val_len >= 66 && val_off + 66 <= attr_len {
                        let base = pos + val_off;
                        let fn_len = rec[base + 64] as usize;
                        let prio = ns_priority(rec[base + 65]);
                        if base + 66 + fn_len * 2 <= pos + attr_len
                            && (name_len == 0 || prio > best_prio)
                        {
                            parent_mft = read_mft_ref(rec, base).min(u32::MAX as u64) as u32;
                            if modified == 0 {
                                modified = filetime_to_unix_secs(read_u64(rec, base + 8));
                            }
                            let (o, l) = decode_name_into(rec, base + 66, fn_len, &mut names);
                            name_off = o;
                            name_len = l;
                            best_prio = prio;
                        }
                    }
                }
                // $DATA (默认数据流 attr_name_len == 0)
                0x80 if attr_name_len == 0 && !is_dir => {
                    if non_resident == 0 && attr_len >= 0x18 {
                        let val_len = read_u32(rec, pos + 0x10) as u64;
                        size = size.saturating_add(val_len);
                    } else if non_resident != 0 && attr_len >= 0x40 {
                        let lowest_vcn = read_u64(rec, pos + 0x10);
                        if lowest_vcn == 0 {
                            let run_off = read_u16(rec, pos + 0x20) as usize;
                            let real_size = read_u64(rec, pos + 0x30);
                            let is_comp_or_sparse = (attr_flags & (0x0001 | 0x8000)) != 0;
                            let alloc_size =
                                if is_comp_or_sparse && attr_len >= 0x48 && run_off >= 0x48 {
                                    read_u64(rec, pos + 0x40)
                                } else {
                                    read_u64(rec, pos + 0x28)
                                };
                            size = real_size;
                            allocated = alloc_size;
                        }
                    }
                }
                _ => {}
            }

            pos += attr_len;
        }

        if base_record != 0 {
            exts.push(ExtRecord {
                base_record: base_record.min(u32::MAX as u64) as u32,
                parent_mft,
                name_off,
                name_len,
                ns_prio: best_prio,
                size,
                allocated,
                modified,
            });
            records.push(CompactRecord::default());
        } else {
            count += 1;
            bytes = bytes.saturating_add(size);
            let mut fp = FLAG_IN_USE | ((best_prio & 0x07) << 4);
            if is_dir {
                fp |= FLAG_IS_DIR;
            }
            records.push(CompactRecord {
                parent_mft,
                name_off,
                name_len,
                flags_prio: fp,
                size,
                allocated,
                modified,
            });
        }
    }

    ParsedBatch {
        records,
        names,
        exts,
        count,
        bytes,
    }
}

/// CSR 两遍法构建父节点到子节点的扁平邻接表
fn build_csr_adjacency(records: &[CompactRecord]) -> (Vec<u32>, Vec<u32>) {
    let n = records.len();
    let mut counts = vec![0u32; n];
    for (i, r) in records.iter().enumerate() {
        let idx = i as u32;
        if !r.in_use() || idx == MFT_RECORD_ROOT || r.name_len == 0 {
            continue;
        }
        if idx < 24 && idx != MFT_RECORD_ROOT {
            continue;
        }
        let p = r.parent_mft as usize;
        if p >= n || p == i {
            continue;
        }
        counts[p] = counts[p].saturating_add(1);
    }

    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0u32);
    let mut total = 0u32;
    for &c in &counts {
        total = total.saturating_add(c);
        offsets.push(total);
    }

    let mut flat = vec![0u32; total as usize];
    let mut cursor = offsets[..n].to_vec();
    for (i, r) in records.iter().enumerate() {
        let idx = i as u32;
        if !r.in_use() || idx == MFT_RECORD_ROOT || r.name_len == 0 {
            continue;
        }
        if idx < 24 && idx != MFT_RECORD_ROOT {
            continue;
        }
        let p = r.parent_mft as usize;
        if p >= n || p == i {
            continue;
        }
        let pos = cursor[p] as usize;
        if pos < flat.len() {
            flat[pos] = idx;
            cursor[p] = cursor[p].saturating_add(1);
        }
    }

    (offsets, flat)
}

#[inline]
fn names_eq_ci(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

/// 从盘根 MFT Record 5 开始，沿子路径分段定位目标目录的 MFT 记录号
fn resolve_sub_path(
    records: &[CompactRecord],
    raw_names: &str,
    offsets: &[u32],
    flat_children: &[u32],
    components: &[&str],
) -> Option<u32> {
    let mut cur = MFT_RECORD_ROOT;
    for &comp in components {
        if comp.is_empty() {
            continue;
        }
        let ci = cur as usize;
        if ci + 1 >= offsets.len() {
            return None;
        }
        let start = offsets[ci] as usize;
        let end = offsets[ci + 1] as usize;
        let mut found = None;
        for &child in &flat_children[start..end] {
            let r = records[child as usize];
            if r.is_dir() && names_eq_ci(r.name(raw_names), comp) {
                found = Some(child);
                break;
            }
        }
        cur = found?;
    }
    Some(cur)
}

pub fn scan_ntfs_mft(
    drive_letter: char,
    sub_components: &[&str],
    root_display_path: &str,
    progress: Arc<ScanProgress>,
) -> Result<DiskTree, MftError> {
    let io_start = Instant::now();
    progress.phase_code.store(PHASE_MFT_INIT, Ordering::Relaxed);

    let dev_path = format!(r"\\.\{drive_letter}:");
    let wide = to_wide_null(&dev_path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        let msg = if err == ERROR_ACCESS_DENIED {
            "当前非管理员权限，无法直读 NTFS MFT，已自动切换为多线程目录扫描".to_string()
        } else {
            format!("无法打开卷设备 {dev_path} (err={err})，已回退多线程扫描")
        };
        return Err(MftError::Fallback(msg));
    }
    let handle = VolumeHandle(handle);

    let vol = get_ntfs_volume_data(handle.0)?;
    let bpc = vol.bytes_per_cluster as u64;
    let rec_size = vol.record_size as usize;

    // 读取 MFT Record 0 获取 $MFT 的全部 Data Runs
    let mut rec0 = vec![0u8; rec_size];
    read_at_exact(handle.0, (vol.mft_start_lcn as u64) * bpc, &mut rec0)?;
    if &rec0[0..4] != b"FILE" || !apply_usa_fixup(&mut rec0, vol.bytes_per_sector as usize) {
        return Err(MftError::Fallback(
            "MFT Record 0 校验失败，已回退多线程扫描".into(),
        ));
    }
    let runs = extract_mft_data_runs(handle.0, &vol, &rec0)?;

    let est_records = (vol.mft_valid_data_length / vol.record_size as u64) as usize;
    let mut records: Vec<CompactRecord> = Vec::with_capacity(est_records.min(8_000_000));
    let mut raw_names = String::with_capacity(est_records.min(8_000_000) * 14);
    let mut extensions: Vec<ExtRecord> = Vec::new();

    progress.phase_code.store(PHASE_MFT_READ, Ordering::Relaxed);

    let aligned_chunk = (READ_CHUNK_SIZE / rec_size) * rec_size;
    let batch_bytes = PARSE_BATCH_RECORDS * rec_size;
    let total_valid = vol.mft_valid_data_length;
    let bps = vol.bytes_per_sector as usize;

    // 3 缓冲池：独立 IO 读盘线程 + 主解析线程通过 rayon 并行解析 16 MiB 分块
    let (data_tx, data_rx) = mpsc::sync_channel::<IoMsg>(IO_RING_BUFFERS);
    let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(IO_RING_BUFFERS);
    for _ in 0..IO_RING_BUFFERS {
        let _ = free_tx.send(vec![0u8; aligned_chunk]);
    }

    let progress_io = progress.clone();
    let mut parse_error: Option<MftError> = None;

    std::thread::scope(|s| {
        let reader_handle = s.spawn(move || {
            let vol_handle = handle;
            let mut remaining = total_valid;
            for (lcn, cluster_count) in runs {
                if remaining == 0 || progress_io.is_cancelled() {
                    break;
                }
                let mut run_bytes = cluster_count * bpc;
                if run_bytes > remaining {
                    run_bytes = remaining;
                }
                remaining -= run_bytes;

                if lcn < 0 {
                    let skip = (run_bytes / vol.record_size as u64) as usize;
                    if data_tx.send(IoMsg::Sparse(skip)).is_err() {
                        return;
                    }
                    continue;
                }

                let mut disk_off = (lcn as u64) * bpc;
                let mut left = run_bytes as usize;
                while left > 0 {
                    if progress_io.is_cancelled() {
                        let _ = data_tx.send(IoMsg::Error(MftError::Cancelled));
                        return;
                    }
                    let Ok(mut buf) = free_rx.recv() else {
                        return;
                    };
                    let chunk = left.min(buf.len());
                    let read_len = (chunk.div_ceil(bps) * bps).min(buf.len());
                    match read_at_exact(vol_handle.0, disk_off, &mut buf[..read_len]) {
                        Ok(got) => {
                            let valid = (got.min(chunk) / rec_size) * rec_size;
                            if valid == 0 {
                                break;
                            }
                            if data_tx
                                .send(IoMsg::Data {
                                    buf,
                                    valid_len: valid,
                                })
                                .is_err()
                            {
                                return;
                            }
                            disk_off += valid as u64;
                            left -= valid;
                        }
                        Err(e) => {
                            let _ = data_tx.send(IoMsg::Error(e));
                            return;
                        }
                    }
                }
            }
            let _ = data_tx.send(IoMsg::Done);
        });

        let mut scanned_count = 0u64;
        let mut scanned_bytes = 0u64;

        while let Ok(msg) = data_rx.recv() {
            match msg {
                IoMsg::Data {
                    mut buf,
                    valid_len,
                } => {
                    if progress.is_cancelled() {
                        parse_error = Some(MftError::Cancelled);
                        break;
                    }
                    let batches: Vec<ParsedBatch> = buf[..valid_len]
                        .par_chunks_mut(batch_bytes)
                        .map(|slice| parse_batch(slice, rec_size, bps))
                        .collect();

                    // 把缓冲还给读盘线程继续预读下一块
                    let _ = free_tx.send(buf);

                    for mut b in batches {
                        let name_base = raw_names.len() as u32;
                        raw_names.push_str(&b.names);
                        for r in &mut b.records {
                            if r.name_len > 0 {
                                r.name_off = r.name_off.saturating_add(name_base);
                            }
                        }
                        for ext in &mut b.exts {
                            if ext.name_len > 0 {
                                ext.name_off = ext.name_off.saturating_add(name_base);
                            }
                        }
                        records.extend_from_slice(&b.records);
                        extensions.extend(b.exts);
                        scanned_count += b.count;
                        scanned_bytes = scanned_bytes.saturating_add(b.bytes);
                    }

                    progress
                        .entries_scanned
                        .store(scanned_count, Ordering::Relaxed);
                    progress
                        .bytes_scanned
                        .store(scanned_bytes, Ordering::Relaxed);
                }
                IoMsg::Sparse(skip) => {
                    records.resize(records.len() + skip, CompactRecord::default());
                }
                IoMsg::Error(e) => {
                    parse_error = Some(e);
                    break;
                }
                IoMsg::Done => break,
            }
        }

        // 释放接收端确保 IO 线程不被 free_rx 阻塞
        drop(data_rx);
        let _ = reader_handle.join();
    });

    if let Some(err) = parse_error {
        return Err(err);
    }
    if progress.is_cancelled() {
        return Err(MftError::Cancelled);
    }

    let io_elapsed_ms = io_start.elapsed().as_millis() as u64;
    let build_start = Instant::now();
    progress
        .phase_code
        .store(PHASE_BUILD_TREE, Ordering::Relaxed);

    // 合并扩展记录到对应主记录
    for ext in extensions {
        let bi = ext.base_record as usize;
        if bi < records.len() && records[bi].in_use() {
            let base = &mut records[bi];
            if base.size == 0 && ext.size > 0 {
                base.size = ext.size;
            }
            if base.allocated == 0 && ext.allocated > 0 {
                base.allocated = ext.allocated;
            }
            if base.name_len == 0 && ext.name_len > 0 {
                base.name_off = ext.name_off;
                base.name_len = ext.name_len;
                base.parent_mft = ext.parent_mft;
                base.flags_prio = (base.flags_prio & 0x0F) | ((ext.ns_prio & 0x07) << 4);
            }
            if base.modified == 0 && ext.modified > 0 {
                base.modified = ext.modified;
            }
        }
    }

    // CSR 扁平前缀和建邻接表（零 HashMap / 零 Vec<Vec>）
    let (adj_offsets, adj_children) = build_csr_adjacency(&records);

    // 若指定了子路径（如 ["Users", "Alice"]），直接在 MFT 中定位目标目录
    let target_mft = if sub_components.is_empty() {
        MFT_RECORD_ROOT
    } else {
        match resolve_sub_path(
            &records,
            &raw_names,
            &adj_offsets,
            &adj_children,
            sub_components,
        ) {
            Some(id) => id,
            None => {
                return Err(MftError::Fallback(
                    "目标路径包含重解析点或未在 MFT 直接命中，已切换多线程目录扫描".to_string(),
                ));
            }
        }
    };

    // 仅从 target_mft 提取目标子树写入 DiskTree
    let mut tree = DiskTree::new(root_display_path.to_string(), ScanMode::NtfsMft);
    let (root_off, root_len) = tree.push_name(root_display_path);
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

    let mut visited = vec![false; records.len()];
    if (target_mft as usize) < visited.len() {
        visited[target_mft as usize] = true;
    }

    let mut queue: Vec<(u32, NodeId)> = vec![(target_mft, 0)];
    let mut head = 0usize;
    while head < queue.len() {
        let (mft_id, node_id) = queue[head];
        head += 1;

        let mi = mft_id as usize;
        if mi + 1 >= adj_offsets.len() {
            continue;
        }
        let start = adj_offsets[mi] as usize;
        let end = adj_offsets[mi + 1] as usize;

        for &child_mft in &adj_children[start..end] {
            let ci = child_mft as usize;
            if ci >= records.len() || visited[ci] {
                continue;
            }
            visited[ci] = true;
            let r = records[ci];
            let name = r.name(&raw_names);
            let is_dir = r.is_dir();
            let cat = ExtCategory::from_name(name, is_dir);
            let (off, len) = tree.push_name(name);
            let new_id = tree.nodes.len() as NodeId;
            tree.nodes.push(Node::new(
                off,
                len,
                cat,
                is_dir,
                node_id,
                if is_dir { 0 } else { r.size },
                if is_dir { 0 } else { r.allocated },
                r.modified,
            ));
            if is_dir {
                queue.push((child_mft, new_id));
            }
        }
    }

    // 释放全盘临时结构再做最终聚合和排序，降低峰值内存
    drop(adj_offsets);
    drop(adj_children);
    drop(records);
    drop(raw_names);
    drop(visited);
    drop(queue);

    // 根据 tree.nodes[i].parent 用 CSR 两遍法构建 children_pool
    let (tree_offsets, tree_children) = build_tree_csr(&tree.nodes);
    tree.finalize_csr(&tree_offsets, tree_children);
    tree.io_elapsed_ms = io_elapsed_ms;
    tree.build_elapsed_ms = build_start.elapsed().as_millis() as u64;
    Ok(tree)
}

pub fn build_tree_csr(nodes: &[Node]) -> (Vec<u32>, Vec<NodeId>) {
    let n = nodes.len();
    let mut counts = vec![0u32; n];
    for (i, node) in nodes.iter().enumerate().skip(1) {
        let p = node.parent as usize;
        if p < n && p != i {
            counts[p] = counts[p].saturating_add(1);
        }
    }
    let mut offsets = Vec::with_capacity(n + 1);
    offsets.push(0u32);
    let mut total = 0u32;
    for &c in &counts {
        total = total.saturating_add(c);
        offsets.push(total);
    }
    let mut pool = vec![0u32; total as usize];
    let mut cursor = offsets[..n].to_vec();
    for (i, node) in nodes.iter().enumerate().skip(1) {
        let p = node.parent as usize;
        if p < n && p != i {
            let pos = cursor[p] as usize;
            if pos < pool.len() {
                pool[pos] = i as NodeId;
                cursor[p] = cursor[p].saturating_add(1);
            }
        }
    }
    (offsets, pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_runs_decode_multi_negative_and_sparse() {
        let bytes = [0x11, 0x10, 0x20, 0x11, 0x05, 0xFC, 0x01, 0x08, 0x00];
        let runs = parse_data_runs(&bytes);
        assert_eq!(runs, vec![(0x20, 0x10), (0x1C, 0x05), (-1, 0x08)]);
    }

    #[test]
    fn usa_fixup_restores_sector_tails() {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[0x04..0x06].copy_from_slice(&0x2Au16.to_le_bytes());
        rec[0x06..0x08].copy_from_slice(&3u16.to_le_bytes());
        rec[0x2A..0x30].copy_from_slice(&[0xAA, 0xBB, 0x11, 0x22, 0x33, 0x44]);
        rec[510..512].copy_from_slice(&[0xAA, 0xBB]);
        rec[1022..1024].copy_from_slice(&[0xAA, 0xBB]);

        assert!(apply_usa_fixup(&mut rec, 512));
        assert_eq!(&rec[510..512], &[0x11, 0x22]);
        assert_eq!(&rec[1022..1024], &[0x33, 0x44]);
    }

    #[test]
    fn csr_and_sub_path_resolve_case_insensitive() {
        let mut raw_names = String::new();
        let mut push = |s: &str| {
            let off = raw_names.len() as u32;
            raw_names.push_str(s);
            (off, s.len() as u16)
        };
        let mut records = vec![CompactRecord::default(); 30];
        records[5].flags_prio = FLAG_IN_USE | FLAG_IS_DIR;

        let (o, l) = push("Users");
        records[25] = CompactRecord {
            parent_mft: 5,
            name_off: o,
            name_len: l,
            flags_prio: FLAG_IN_USE | FLAG_IS_DIR,
            ..Default::default()
        };
        let (o, l) = push("中文用户");
        records[26] = CompactRecord {
            parent_mft: 25,
            name_off: o,
            name_len: l,
            flags_prio: FLAG_IN_USE | FLAG_IS_DIR,
            ..Default::default()
        };
        let (o, l) = push("big.dat");
        records[27] = CompactRecord {
            parent_mft: 26,
            name_off: o,
            name_len: l,
            flags_prio: FLAG_IN_USE,
            size: 1234,
            allocated: 4096,
            ..Default::default()
        };

        let (offsets, flat) = build_csr_adjacency(&records);
        assert_eq!(
            resolve_sub_path(&records, &raw_names, &offsets, &flat, &["users", "中文用户"]),
            Some(26)
        );
        assert_eq!(
            resolve_sub_path(&records, &raw_names, &offsets, &flat, &["nope"]),
            None
        );
    }
}
