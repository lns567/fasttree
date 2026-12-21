use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    match env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => embed_icon_msvc(),
        Ok("gnu") => embed_icon_gnu(),
        _ => {}
    }
}

fn embed_icon_msvc() {
    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found, skipping EXE icon embedding");
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let out_res = out_dir.join("app_res.res");

    let status = Command::new(&rc_exe)
        .args(["/nologo", "/i", "assets", "/fo"])
        .arg(&out_res)
        .arg("assets/app.rc")
        .status()
        .unwrap_or_else(|e| panic!("failed to run rc.exe ({}): {e}", rc_exe.display()));

    if !status.success() {
        panic!("rc.exe exited with status: {status}");
    }

    println!("cargo:rustc-link-arg-bin=fasttree={}", out_res.display());
}

fn embed_icon_gnu() {
    let Some(windres) = find_windres() else {
        println!("cargo:warning=windres not found, skipping EXE icon embedding");
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let out_obj = out_dir.join("app_res.o");

    let status = Command::new(&windres)
        .args(["-I", "assets", "-O", "coff", "assets/app.rc", "-o"])
        .arg(&out_obj)
        .status()
        .unwrap_or_else(|e| panic!("failed to run windres ({}): {e}", windres.display()));

    if !status.success() {
        panic!("windres exited with status: {status}");
    }

    println!("cargo:rustc-link-arg-bin=fasttree={}", out_obj.display());
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let arch_dir = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };

    let kits_bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = fs::read_dir(kits_bin).ok()?;
    let mut versions: Vec<(Vec<u64>, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let parts: Vec<u64> = name_str
            .split('.')
            .filter_map(|p| p.parse::<u64>().ok())
            .collect();
        if parts.is_empty() {
            continue;
        }
        let candidate = entry.path().join(arch_dir).join("rc.exe");
        if candidate.exists() {
            versions.push((parts, candidate));
        }
    }

    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.into_iter().next().map(|(_, p)| p)
}

fn find_windres() -> Option<PathBuf> {
    if Command::new("windres").arg("--version").output().is_ok() {
        return Some(PathBuf::from("windres"));
    }

    // Dynamically locate WinLibs windres installed via winget without hardcoding user paths.
    if let Some(local_app_data) = env::var_os("LOCALAPPDATA") {
        let packages_dir = PathBuf::from(local_app_data)
            .join("Microsoft")
            .join("WinGet")
            .join("Packages");
        if let Ok(entries) = fs::read_dir(packages_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with("BrechtSanders.WinLibs") {
                    let candidate = entry.path().join("mingw64").join("bin").join("windres.exe");
                    if candidate.exists() {
                        return Some(candidate);
                    }
                }
            }
        }
    }

    None
}
