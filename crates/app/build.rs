fn main() {
    println!("cargo::rerun-if-changed=build.rs");

    // Windows reserves 1 MiB for the main thread, which debug builds overflow while building the
    // UI. Reserve 8 MiB, matching the Linux and macOS default.
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" && env == "msvc" {
        println!("cargo::rustc-link-arg-bins=/STACK:8388608");
    }
}
