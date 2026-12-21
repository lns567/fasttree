#[allow(dead_code)]
#[path = "../src/model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../src/scanner/mod.rs"]
mod scanner;

use std::sync::Arc;

fn main() {
    let target = std::env::args()
        .nth(1)
        .unwrap_or_else(|| ".".to_string());
    println!("开始扫描: {target}");
    println!("当前是否管理员权限: {}", scanner::is_elevated());

    let progress = Arc::new(scanner::ScanProgress::default());
    match scanner::scan_path(&target, progress) {
        Ok(tree) => {
            let root = &tree.nodes[0];
            println!("扫描模式: {}", tree.scan_mode.label());
            if let Some(reason) = &tree.fallback_reason {
                println!("回退原因: {reason}");
            }
            println!(
                "耗时: {} ms ({:.2} s) [读/解析: {} ms, 建树/排序: {} ms]",
                tree.scan_elapsed_ms,
                tree.scan_elapsed_ms as f64 / 1000.0,
                tree.io_elapsed_ms,
                tree.build_elapsed_ms
            );
            println!(
                "总大小: {} | 磁盘占用: {} | 文件数: {} | 目录数: {}",
                model::format_bytes(root.size),
                model::format_bytes(root.allocated),
                model::format_count(root.file_count as u64),
                model::format_count(root.dir_count as u64),
            );
            println!("\nTop 5 子项:");
            for &cid in tree.children(0).iter().take(5) {
                let c = &tree.nodes[cid as usize];
                println!(
                    "  {}  [{}]  {}",
                    model::format_bytes(c.size),
                    if c.is_dir() { "DIR" } else { "FILE" },
                    tree.node_name(cid)
                );
            }
            println!("\nTop 5 最大文件:");
            for &fid in tree.sorted_files.iter().take(5) {
                let f = &tree.nodes[fid as usize];
                println!("  {}  {}", model::format_bytes(f.size), tree.full_path(fid));
            }
        }
        Err(err) => {
            eprintln!("扫描失败: {err}");
            std::process::exit(1);
        }
    }
}
