//! Platform app icon and macOS bundle/Spotlight integration.
//!
//! On macOS:
//! 1. Sets `[NSApplication sharedApplication].applicationIconImage` at runtime from the
//!    embedded 512px PNG, so the Dock and Cmd+Tab switcher always show the current icon even
//!    after an in-place self-update.
//! 2. When running from a `.app` bundle, keeps `Contents/Resources/AppIcon.icns`,
//!    `Contents/PkgInfo`, and `Contents/Info.plist` synced with the running binary (fixing
//!    in-place self-updates), re-signs ad-hoc so `Info.plist` stays bound, and triggers
//!    LaunchServices (`lsregister -f`) + Spotlight (`mdimport`) so the app always appears
//!    in Spotlight search.

pub fn init() {
    #[cfg(target_os = "macos")]
    {
        macos::set_dock_icon();
        macos::sync_bundle_and_spotlight();
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_void};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const ICON_PNG: &[u8] = include_bytes!("../../../packaging/macos/AppIcon512.png");
    const ICON_ICNS: &[u8] = include_bytes!("../../../packaging/macos/AppIcon.icns");
    const INFO_PLIST_TEMPLATE: &str = include_str!("../../../packaging/macos/Info.plist");
    const PKG_INFO: &[u8] = b"APPL????";

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    /// Sets `[NSApplication sharedApplication].applicationIconImage` on the main thread.
    pub fn set_dock_icon() {
        unsafe {
            let msg_0: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void = std::mem::transmute(objc_msgSend as *const c_void);
            let msg_1: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const c_void);
            let msg_void_1: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) = std::mem::transmute(objc_msgSend as *const c_void);
            let msg_data: extern "C" fn(*mut c_void, *mut c_void, *const c_void, usize) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const c_void);
            let msg_void_0: extern "C" fn(*mut c_void, *mut c_void) = std::mem::transmute(objc_msgSend as *const c_void);

            let ns_app_cls = objc_getClass(c"NSApplication".as_ptr());
            let ns_data_cls = objc_getClass(c"NSData".as_ptr());
            let ns_image_cls = objc_getClass(c"NSImage".as_ptr());
            if ns_app_cls.is_null() || ns_data_cls.is_null() || ns_image_cls.is_null() {
                return;
            }

            let app = msg_0(ns_app_cls, sel_registerName(c"sharedApplication".as_ptr()));
            if app.is_null() {
                return;
            }

            let data = msg_data(
                ns_data_cls,
                sel_registerName(c"dataWithBytes:length:".as_ptr()),
                ICON_PNG.as_ptr().cast(),
                ICON_PNG.len(),
            );
            if data.is_null() {
                return;
            }

            let image_alloc = msg_0(ns_image_cls, sel_registerName(c"alloc".as_ptr()));
            let image = msg_1(image_alloc, sel_registerName(c"initWithData:".as_ptr()), data);
            if image.is_null() {
                return;
            }

            msg_void_1(app, sel_registerName(c"setApplicationIconImage:".as_ptr()), image);
            msg_void_0(image, sel_registerName(c"release".as_ptr()));
        }
    }

    /// Ensures the enclosing `.app` bundle (if any) has up-to-date metadata/icon and is
    /// registered with LaunchServices and Spotlight. Runs on a background thread.
    pub fn sync_bundle_and_spotlight() {
        std::thread::spawn(|| {
            let Ok(exe) = std::env::current_exe() else { return };
            let Some(bundle) = enclosing_app_bundle(&exe) else {
                return;
            };
            // Never mutate a read-only translocated copy.
            if bundle.to_string_lossy().contains("/AppTranslocation/") {
                return;
            }

            let version = rcd_core::update::CURRENT_VERSION;
            let contents = bundle.join("Contents");
            let resources = contents.join("Resources");
            let icns_path = resources.join("AppIcon.icns");
            let plist_path = contents.join("Info.plist");
            let pkg_info_path = contents.join("PkgInfo");
            let expected_plist = INFO_PLIST_TEMPLATE.replace("__VERSION__", version);

            let mut changed = false;
            if std::fs::read(&icns_path).ok().as_deref() != Some(ICON_ICNS)
                && std::fs::create_dir_all(&resources).is_ok()
                && std::fs::write(&icns_path, ICON_ICNS).is_ok()
            {
                changed = true;
            }
            if std::fs::read(&pkg_info_path).ok().as_deref() != Some(PKG_INFO) && std::fs::write(&pkg_info_path, PKG_INFO).is_ok() {
                changed = true;
            }
            if std::fs::read_to_string(&plist_path).ok().as_deref() != Some(expected_plist.as_str())
                && std::fs::write(&plist_path, &expected_plist).is_ok()
            {
                changed = true;
            }

            if changed {
                // Re-bind Info.plist and Resources into the ad-hoc signature and bump mtime so
                // Finder and Dock invalidate any cached generic icon.
                let _ = Command::new("codesign").args(["--force", "--sign", "-"]).arg(&bundle).status();
                let _ = Command::new("touch").arg(&bundle).status();
            }

            if changed || should_reindex(version, &bundle) {
                register_and_index(&bundle);
                record_indexed(version, &bundle);
            }
        });
    }

    fn enclosing_app_bundle(exe: &Path) -> Option<PathBuf> {
        // Expect: <Name>.app/Contents/MacOS/<exe>
        let macos_dir = exe.parent()?;
        if macos_dir.file_name()?.to_str()? != "MacOS" {
            return None;
        }
        let contents_dir = macos_dir.parent()?;
        if contents_dir.file_name()?.to_str()? != "Contents" {
            return None;
        }
        let bundle = contents_dir.parent()?;
        (bundle.extension()?.to_str()? == "app").then(|| bundle.to_path_buf())
    }

    fn stamp_path() -> Option<PathBuf> {
        Some(rcd_core::identity::config_dir().ok()?.join("spotlight_indexed.txt"))
    }

    fn stamp_value(version: &str, bundle: &Path) -> String {
        format!("{version}\n{}", bundle.display())
    }

    fn should_reindex(version: &str, bundle: &Path) -> bool {
        let Some(path) = stamp_path() else { return true };
        std::fs::read_to_string(path).ok().as_deref() != Some(stamp_value(version, bundle).as_str())
    }

    fn record_indexed(version: &str, bundle: &Path) {
        if let Some(path) = stamp_path() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, stamp_value(version, bundle));
        }
    }

    fn register_and_index(bundle: &Path) {
        let lsregister = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
        let _ = Command::new(lsregister).args(["-f", "-R"]).arg(bundle).status();
        let _ = Command::new("mdimport").arg(bundle).status();
    }
}
