fn main() {
    // Watch the absolute path: if the checkout that filled the cache is gone, cargo reruns this script.
    let exports = std::env::current_dir().unwrap().join("exports.def");
    println!("cargo:rerun-if-changed={}", exports.display());
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // COM loads this DLL by name. No client links against an import library.
        println!("cargo:rustc-cdylib-link-arg=/NOIMPLIB");
        println!("cargo:rustc-cdylib-link-arg=/NOEXP");
        println!("cargo:rustc-cdylib-link-arg=/DEF:{}", exports.display());
    }
}
