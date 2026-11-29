// On Linux, with the `uhd` feature: tell the linker and the loader where
// libuhd is.
//
// sdr-uhd finds libuhd in a prefix ($SDRPREFIX, by default ~/.sdr/prefix)
// that the system's loader does not search, and a link argument from its
// build script does not reach the binaries of a crate that depends on it.
// It publishes the prefix instead (`links = "uhd"`), which a crate that
// depends on it directly reads here as DEP_UHD_PREFIX (sdr-uhd's README,
// "Linking on Linux"). Without this the link fails on libuhd's own Boost
// libraries, and a binary that did link would not find libuhd when run.
//
// `--disable-new-dtags` makes the path a DT_RPATH, which unlike a
// DT_RUNPATH is also searched for the libraries libuhd itself needs.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let Ok(prefix) = std::env::var("DEP_UHD_PREFIX") else {
        return;
    };
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg=-Wl,--disable-new-dtags");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{prefix}/lib");
        println!("cargo:rustc-link-arg=-Wl,-rpath-link,{prefix}/lib");
    }
}
