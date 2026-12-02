//! Detects the optional ECCO icon/logo so `include_bytes!` is only used when
//! the files exist in the checkout.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(automon_icon)");
    println!("cargo::rustc-check-cfg=cfg(automon_logo)");
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let assets = manifest.join("../../../miscellaneous/automations/core/assets");
    for (file, cfg) in [("ecco_error.ico", "automon_icon"), ("ecco.png", "automon_logo")] {
        let path = assets.join(file);
        println!("cargo::rerun-if-changed={}", path.display());
        if path.is_file() {
            println!("cargo::rustc-cfg={cfg}");
        }
    }
}
