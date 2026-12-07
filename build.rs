// Types from zlib.h through bindgen (its size/offset tests are the layout check), and the cdylib's
// link arguments: on Linux SONAME libz.so.1 and zlib.map's symbol versions, on macOS libz.1.dylib.
use std::{env, path::PathBuf};

fn main() {
    let inc = env::var("ZLIB_INCLUDE")
        .unwrap_or_else(|_| format!("{}/include", env::var("CARGO_MANIFEST_DIR").unwrap()));
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());

    bindgen::Builder::default()
        .header(format!("{inc}/zlib.h"))
        .clang_arg(format!("-I{inc}"))
        .allowlist_file(format!("{inc}/zlib.h"))
        .allowlist_file(format!("{inc}/zconf.h"))
        // Functions are defined by the port, not imported: only types and constants.
        .blocklist_function(".*")
        .layout_tests(true)
        .derive_default(true)
        .generate()
        .expect("bindgen zlib.h")
        .write_to_file(out.join("zlib_h.rs"))
        .expect("write zlib_h.rs");

    // z_off_t/z_off64_t are macros, so their size comes from the C compiler: the port uses off_t for both.
    let probe = out.join("off.c");
    std::fs::write(&probe, "#include <zlib.h>\n_Static_assert(sizeof(z_off_t) == 8 && sizeof(z_off64_t) == 8 && sizeof(off_t) == 8, \"z_off_t\");\n").unwrap();
    let ok = std::process::Command::new("cc")
        .args(["-fsyntax-only", &format!("-I{inc}")])
        .arg(&probe)
        .status()
        .expect("cc");
    assert!(ok.success(), "z_off_t/z_off64_t are not 64-bit off_t");

    let map = dir.join("zlib.map");
    match env::var("CARGO_CFG_TARGET_OS").unwrap().as_str() {
        "macos" => {
            // As C zlib's configure links libz.dylib on macOS: the install name libz.1.dylib (install.sh
            // sets its directory), compatibility version 1, current version 1.3.1. Mach-O has no symbol
            // versions; rustc already exports exactly the #[no_mangle] functions, zlib.map's names.
            println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/libz.1.dylib");
            println!("cargo:rustc-cdylib-link-arg=-Wl,-compatibility_version,1.0.0");
            println!("cargo:rustc-cdylib-link-arg=-Wl,-current_version,1.3.1");
            // Room for install.sh to set the installed directory in the install name.
            println!("cargo:rustc-cdylib-link-arg=-Wl,-headerpad_max_install_names");
            // Drop dylibs nothing uses: the libc crate links libiconv on Apple targets, which the library
            // never calls, so it depends only on libSystem, as C zlib does.
            println!("cargo:rustc-cdylib-link-arg=-Wl,-dead_strip_dylibs");
        }
        _ => {
            // ELF with GNU ld (linker.sh): SONAME libz.so.1 and zlib.map's symbol versions.
            println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libz.so.1");
            // Hide symbols from linked archives (std, libc crate): rust_eh_personality would otherwise be exported.
            println!("cargo:rustc-cdylib-link-arg=-Wl,--exclude-libs,ALL");
            println!(
                "cargo:rustc-cdylib-link-arg=-Wl,--version-script={}",
                map.display()
            );
        }
    }
    println!("cargo:rerun-if-changed={}", map.display());
    println!("cargo:rerun-if-changed={inc}/zlib.h");
    println!("cargo:rerun-if-changed={inc}/zconf.h");
    println!("cargo:rerun-if-env-changed=ZLIB_INCLUDE");
}
