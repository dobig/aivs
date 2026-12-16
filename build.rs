// `aivs_fuse`: the FUSE daemon is built (always on Linux; with `--features macfuse` elsewhere).
fn main() {
    println!("cargo::rustc-check-cfg=cfg(aivs_fuse)");
    println!("cargo::rerun-if-changed=build.rs");
    let linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    if linux || std::env::var_os("CARGO_FEATURE_MACFUSE").is_some() {
        println!("cargo::rustc-cfg=aivs_fuse");
    }
}
