// The self-updater needs the target triple at compile time to pick its release asset.
fn main() {
    println!("cargo:rustc-env=RCD_TARGET={}", std::env::var("TARGET").unwrap());
    println!("cargo:rerun-if-env-changed=RCD_UPDATE_REPO");
    println!("cargo:rerun-if-env-changed=RCD_VERSION");
}
