//! Builds the macOS Apple Silicon HVF SIMD Q-register C shim and links
//! `Hypervisor.framework` on `aarch64-apple-darwin` targets.

use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=src/backend/hvf_aarch64/simd.c");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_os != "macos" || target_arch != "aarch64" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out_dir.join("kumoba_hvf_simd.o");
    let lib = out_dir.join("libkumoba_hvf_simd.a");

    let status = Command::new("cc")
        .args([
            "-O2",
            "-c",
            "src/backend/hvf_aarch64/simd.c",
            "-o",
            obj.to_str().expect("obj path"),
        ])
        .status()
        .expect("invoke Apple cc for kumoba_hvf_simd");
    assert!(status.success(), "cc failed building simd.c");

    let status = Command::new("ar")
        .args([
            "crs",
            lib.to_str().expect("lib path"),
            obj.to_str().expect("obj path"),
        ])
        .status()
        .expect("invoke ar for kumoba_hvf_simd");
    assert!(status.success(), "ar failed archiving libkumoba_hvf_simd.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=kumoba_hvf_simd");
    println!("cargo:rustc-link-lib=framework=Hypervisor");
}
