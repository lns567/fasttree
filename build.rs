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
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("gnu") {
        return;
    }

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
