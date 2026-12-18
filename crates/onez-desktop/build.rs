use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app_icon.ico");

    // Only Windows needs a native executable icon resource. On other platforms the
    // runtime window icon comes from `Options::icon` in main.rs.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let ico = Path::new("assets/app_icon.ico").canonicalize().expect("app_icon.ico exists");

    let rc_src = out_dir.join("app_icon.rc");
    // `ICON` is a built-in resource keyword; no SDK headers are required.
    fs::write(
        &rc_src,
        format!("1 ICON \"{}\"\n", ico.to_string_lossy().replace('\\', "\\\\")),
    )
    .expect("write generated .rc");

    let res = out_dir.join("app_icon.res");
    let rc_exe = find_rc_exe().expect("a Windows SDK rc.exe (a C++ build toolchain is required)");
    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res)
        .arg(&rc_src)
        .status()
        .expect("run rc.exe");
    assert!(status.success(), "rc.exe failed to compile the icon resource");

    println!("cargo:rustc-link-arg-bin=1z={}", res.display());
}

/// Locate `rc.exe` from the installed Windows SDK / Visual Studio toolchain.
fn find_rc_exe() -> Option<PathBuf> {
    // 1. Honour an explicit override.
    if let Some(path) = env::var_os("RC_EXE") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }

    // 2. Ask the MSVC developer environment via `where`.
    if let Ok(output) = Command::new("where").arg("rc").output() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let path = PathBuf::from(line.trim());
            if path.is_file() {
                return Some(path);
            }
        }
    }

    // 3. Search common Windows SDK / VS install locations, newest first.
    let program_files = env::var("ProgramFiles(x86)")
        .or_else(|_| env::var("ProgramFiles"))
        .unwrap_or_else(|_| "C:\\Program Files (x86)".to_string());
    let mut roots = vec![
        PathBuf::from(&program_files).join("Windows Kits/10/bin"),
        PathBuf::from(&program_files).join("Microsoft Visual Studio/Shared/NuGetPackages/microsoft.windows.sdk.buildtools"),
    ];
    if let Ok(pf) = env::var("ProgramFiles") {
        roots.push(PathBuf::from(pf).join("Microsoft Visual Studio"));
    }
    roots.push(PathBuf::from(&program_files).join("Microsoft Visual Studio"));

    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        collect_rc(&root, 0, &mut candidates);
    }
    // Prefer x64 binaries and newer SDK versions.
    candidates.sort_by(|a, b| {
        let a_score = (a.to_string_lossy().contains("x64"), a.to_string_lossy().into_owned());
        let b_score = (b.to_string_lossy().contains("x64"), b.to_string_lossy().into_owned());
        b_score.cmp(&a_score)
    });
    candidates.into_iter().next()
}

fn collect_rc(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rc(&path, depth + 1, out);
            } else if path.file_name().and_then(|n| n.to_str()) == Some("rc.exe") {
                out.push(path);
            }
        }
    }
}
