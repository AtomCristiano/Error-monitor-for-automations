//! Embeds `assets/automon.ico` as the exe icon (a compiled `.res` passed to
//! the MSVC linker, so no resource compiler is needed) and detects the
//! optional ECCO logo so `include_bytes!` is only used when it exists.

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(automon_logo)");
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let logo = manifest.join("../../../miscellaneous/automations/core/assets/ecco.png");
    println!("cargo::rerun-if-changed={}", logo.display());
    if logo.is_file() {
        println!("cargo::rustc-cfg=automon_logo");
    }

    let icon = manifest.join("assets").join("automon.ico");
    println!("cargo::rerun-if-changed={}", icon.display());
    let msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|v| v == "msvc");
    if msvc {
        let ico = fs::read(&icon).expect("read assets/automon.ico");
        let res = PathBuf::from(env::var("OUT_DIR").expect("set by cargo")).join("automon_icon.res");
        fs::write(&res, icon_res(&ico)).expect("write automon_icon.res");
        println!("cargo::rustc-link-arg-bins={}", res.display());
    }
}

/// One `.res` entry with a numeric type and name, data padded to 4 bytes.
fn entry(out: &mut Vec<u8>, kind: u16, name: u16, flags: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // header size
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // data version
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0x0409u16.to_le_bytes()); // en-US
    out.extend_from_slice(&0u32.to_le_bytes()); // version
    out.extend_from_slice(&0u32.to_le_bytes()); // characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// `.res` file with every image of the `.ico` as `RT_ICON` 1..n and an
/// `RT_GROUP_ICON` 1 that lists them (the exe icon Explorer shows).
fn icon_res(ico: &[u8]) -> Vec<u8> {
    let u16_at = |i: usize| u16::from_le_bytes([ico[i], ico[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([ico[i], ico[i + 1], ico[i + 2], ico[i + 3]]) as usize;
    assert!(ico.len() >= 6 && u16_at(2) == 1, "assets/automon.ico is not an icon file");
    let count = u16_at(4) as usize;

    let mut out = Vec::new();
    // The empty first entry every .res file starts with.
    out.extend_from_slice(&[0, 0, 0, 0, 0x20, 0, 0, 0, 0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0]);
    out.extend_from_slice(&[0; 16]);

    let mut group = Vec::new();
    group.extend_from_slice(&[0, 0, 1, 0]);
    group.extend_from_slice(&(count as u16).to_le_bytes());
    for i in 0..count {
        let dir = 6 + i * 16;
        let (size, offset) = (u32_at(dir + 8), u32_at(dir + 12));
        let id = (i + 1) as u16;
        entry(&mut out, RT_ICON, id, 0x1010, &ico[offset..offset + size]);
        group.extend_from_slice(&ico[dir..dir + 12]); // width .. bytes in resource
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut out, RT_GROUP_ICON, 1, 0x1030, &group);
    out
}
