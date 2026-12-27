use std::env;
use std::path::Path;

fn main() {
    // Keep the checkout's local library path out of release binaries.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || env::var("PROFILE").as_deref() != Ok("debug")
    {
        return;
    }

    let frameworks = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/plum-runtime/Frameworks");
    let library = frameworks.join("libmpv.dylib");
    println!("cargo::rerun-if-changed={}", library.display());
    if library.is_file() {
        // The linker needs the unversioned name. At launch, dyld
        // resolves `@rpath/libmpv.2.dylib` from the same directory.
        println!("cargo::rustc-link-search=native={}", frameworks.display());
        println!("cargo::rustc-link-arg=-Wl,-rpath,{}", frameworks.display());
    }
}
