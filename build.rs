#[allow(dead_code)]
mod icon_art {
    include!("src/icon_art.rs");
}

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/icon_art.rs");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=src/native/kage_player.c");
    println!("cargo:rerun-if-changed=src/native/kage_cut.c");
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let media = root.join("third_party").join("install");
    cc::Build::new().file("src/native/kage_player.c").file("src/native/kage_cut.c").include(media.join("include")).opt_level(2).warnings(false).compile("kage_player");
    println!("cargo:rustc-link-search=native={}", media.join("lib").display());
    for lib in ["avformat", "avcodec", "swscale", "swresample", "avutil", "dav1d", "atomic"] {
        println!("cargo:rustc-link-lib=static={lib}");
    }
    for lib in ["bcrypt", "ole32", "user32"] {
        println!("cargo:rustc-link-lib=dylib={lib}");
    }
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out_dir.join("kage.ico"), icon_art::build_ico(&[16, 20, 24, 32, 40, 48, 64, 128, 256])).unwrap();
    std::fs::copy(root.join("assets").join("app.manifest"), out_dir.join("app.manifest")).unwrap();
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut parts: Vec<u32> = version.split(['.', '-']).filter_map(|p| p.parse().ok()).collect();
    parts.resize(4, 0);
    let numeric = parts.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",");
    let rc = format!(
        "1 ICON \"kage.ico\"\n1 24 \"app.manifest\"\n1 VERSIONINFO\nFILEVERSION {numeric}\nPRODUCTVERSION {numeric}\nFILEOS 0x40004\nFILETYPE 0x1\nBEGIN\n BLOCK \"StringFileInfo\"\n BEGIN\n  BLOCK \"040904B0\"\n  BEGIN\n   VALUE \"FileDescription\", \"Kage Replay\"\n   VALUE \"ProductName\", \"Kage Replay\"\n   VALUE \"FileVersion\", \"{version}\"\n   VALUE \"ProductVersion\", \"{version}\"\n   VALUE \"InternalName\", \"KageReplay\"\n   VALUE \"OriginalFilename\", \"KageReplay.exe\"\n  END\n END\n BLOCK \"VarFileInfo\"\n BEGIN\n  VALUE \"Translation\", 0x409, 1200\n END\nEND\n"
    );
    std::fs::write(out_dir.join("kage.rc"), rc).unwrap();
    let resources = out_dir.join("kage_resources.o");
    let windres = std::env::var("WINDRES").unwrap_or_else(|_| "windres".into());
    let status = Command::new(windres)
        .current_dir(&out_dir)
        .args(["--input", "kage.rc", "--output-format=coff", "--target", "pe-x86-64", "-c", "65001", "--output"])
        .arg(&resources)
        .status()
        .expect("windres not found");
    assert!(status.success(), "windres failed to compile kage.rc");
    println!("cargo:rustc-link-arg-bins={}", resources.display());
}
