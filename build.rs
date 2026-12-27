use std::env;

fn main() {
    configure_local_libmpv();
}

// MacPorts needs full Xcode to build `mpv` from source. IINA's
// prebuilt libraries let us build Plum with just the Command Line
// Tools, including in release mode.
fn configure_local_libmpv() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    println!("cargo::rerun-if-env-changed=HOME");
    let Some(home) = env::home_dir() else {
        return;
    };
    let frameworks = home.join(".local/share/plum/Frameworks");
    let library = frameworks.join("libmpv.dylib");
    println!("cargo::rerun-if-changed={}", library.display());
    if library.is_file() {
        // The linker needs the unversioned name. At launch, dyld
        // resolves `@rpath/libmpv.2.dylib` from the same directory.
        println!("cargo::rustc-link-search=native={}", frameworks.display());
        println!("cargo::rustc-link-arg=-Wl,-rpath,{}", frameworks.display());
    }
}
