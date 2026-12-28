use std::{env, path::PathBuf};

/// The bundled libaec release, extracted from its tarball (README.md).
const LIBAEC_DIR: &str = "libaec-1.1.8";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    // Cargo scans a directory whole, so an edit to the bundled sources
    // rebuilds the library too.
    println!("cargo:rerun-if-changed={LIBAEC_DIR}");

    // The static libraries only, installed in `lib` on every platform:
    // GNUInstallDirs would pick `lib64` on some 64-bit Linux distributions.
    // libaec's own tests are not built.
    let dst = cmake::Config::new(LIBAEC_DIR)
        .define("BUILD_SHARED_LIBS", "OFF")
        .define("BUILD_STATIC_LIBS", "ON")
        .define("BUILD_TESTING", "OFF")
        .define("CMAKE_INSTALL_LIBDIR", "lib")
        .build();
    println!(
        "cargo:rustc-link-search=native={}",
        dst.join("lib").display()
    );
    // libaec's CMake names the static library `aec-static` with MSVC
    // (`lib/aec-static.lib`), and `aec` elsewhere (`lib/libaec.a`).
    let lib_name = if env::var("CARGO_CFG_TARGET_OS")? == "windows" {
        "aec-static"
    } else {
        "aec"
    };
    println!("cargo:rustc-link-lib=static={lib_name}");

    let out_dir = env::var("OUT_DIR")?;
    let bindings = bindgen::Builder::default()
        .header(format!("{out_dir}/include/libaec.h"))
        .blocklist_var("^LIBAEC_.*")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()?;
    let out_path = PathBuf::from(&out_dir);
    bindings.write_to_file(out_path.join("bindings.rs"))?;

    Ok(())
}
