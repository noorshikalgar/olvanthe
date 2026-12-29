//! Windows gives the main thread 1 MB of stack. Debug builds of deep GPUI
//! render trees (the side's database → table → columns) need more, so the
//! app asks for 8 MB, as macOS and Linux give by default.
//!
//! The app icon: GPUI loads icon resource 1 from the exe for the window and
//! taskbar, and Explorer shows it for the file. The Windows SDK's rc.exe
//! compiles assets/brand/olvanthe.ico into a .res that the linker takes as
//! is, so no extra crate is needed. Without the SDK the build still works,
//! with Windows' plain default icon and a warning.
use std::path::{Path, PathBuf};

fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows") && target.contains("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        embed_icon();
    }
}

fn embed_icon() {
    let ico = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets/brand/olvanthe.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-env-changed=RC");
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe (Windows SDK) not found: the app is built without its icon");
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let script = out.join("olvanthe.rc");
    let res = out.join("olvanthe.res");
    // rc.exe reads backslashes in strings as escapes; forward slashes work.
    let path = ico.display().to_string().replace('\\', "/");
    std::fs::write(&script, format!("1 ICON \"{path}\"\n")).unwrap();
    let ok = std::process::Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res)
        .arg(&script)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        println!("cargo:rustc-link-arg-bins={}", res.display());
    } else {
        println!("cargo:warning=rc.exe failed: the app is built without its icon");
    }
}

/// `RC` if set, else the newest x64 rc.exe in the Windows 10/11 SDK.
fn find_rc() -> Option<PathBuf> {
    if let Some(rc) = std::env::var_os("RC") {
        return Some(rc.into());
    }
    let kits = std::env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"))
        .join(r"Windows Kits\10\bin");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&kits)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path().join(r"x64\rc.exe"))
        .filter(|p| p.is_file())
        .collect();
    // Version folders (10.0.26100.0) sort right as text within one major.
    found.sort();
    found.pop()
}
