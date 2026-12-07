fn main() {
    // The shim loads Antithesis' Linux/macOS libvoidstar at runtime. There is
    // no equivalent library in the Windows guest environment, so Windows
    // builds link no shim and the Rust API below compiles to no-ops.
    if std::env::var("CARGO_CFG_TARGET_FAMILY").as_deref() == Ok("unix") {
        cc::Build::new()
            .file("src/libvoidstar_shim.c")
            .opt_level(3)
            .warnings(true)
            .warnings_into_errors(true)
            .flag_if_supported("-Wextra")
            .compile("libvoidstar_shim");
    }
    println!("cargo::rerun-if-changed=src/libvoidstar_shim.c");
}
