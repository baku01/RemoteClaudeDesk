//! Embeds `packaging/windows/AppIcon.ico` into the Windows executable using the Windows SDK
//! resource compiler (`rc.exe`), without adding external build-dependencies.

fn main() {
    println!("cargo:rerun-if-changed=../../packaging/windows/AppIcon.ico");
    println!("cargo:rerun-if-changed=../../packaging/macos/AppIcon.icns");
    println!("cargo:rerun-if-changed=../../packaging/macos/AppIcon512.png");
    println!("cargo:rerun-if-changed=../../packaging/macos/Info.plist");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    embed_windows_icon();
}

fn embed_windows_icon() {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let ico_path = manifest_dir.join("../../packaging/windows/AppIcon.ico");
    let Ok(ico_abs) = std::fs::canonicalize(&ico_path) else {
        println!("cargo:warning=Windows icon not found at {}", ico_path.display());
        return;
    };
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let rc_file = out_dir.join("app_icon.rc");
    let res_file = out_dir.join("app_icon.res");

    // Strip the \\?\ verbatim prefix that canonicalize adds on Windows; rc.exe rejects it.
    let ico_str = ico_abs.to_string_lossy().replace('\\', "/");
    let ico_clean = ico_str.strip_prefix("//?/").unwrap_or(&ico_str);
    let rc_contents = format!("1 ICON \"{ico_clean}\"\n");
    if std::fs::write(&rc_file, rc_contents).is_err() {
        return;
    }

    // CI sets GPUI_FXC_PATH to Windows Kits bin/<ver>/x64/fxc.exe; rc.exe lives beside it.
    let rc_exe = std::env::var_os("GPUI_FXC_PATH")
        .and_then(|p| Path::new(&p).parent().map(|dir| dir.join("rc.exe")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("rc.exe"));

    let status = Command::new(&rc_exe).args(["/nologo", "/fo"]).arg(&res_file).arg(&rc_file).status();

    match status {
        Ok(s) if s.success() && res_file.is_file() => {
            println!("cargo:rustc-link-arg-bin=remote-claude-desk={}", res_file.display());
        }
        _ => {
            println!("cargo:warning=could not compile Windows icon resource with {}", rc_exe.display());
        }
    }
}
