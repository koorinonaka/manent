fn main() {
    println!("cargo:rerun-if-changed=exports.def");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // COM loads this DLL by name. No client links against an import library.
        println!("cargo:rustc-cdylib-link-arg=/NOIMPLIB");
        println!("cargo:rustc-cdylib-link-arg=/NOEXP");
        let exports = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("exports.def");
        println!("cargo:rustc-cdylib-link-arg=/DEF:{}", exports.display());
    }
}
