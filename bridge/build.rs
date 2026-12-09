// build.rs — link against system libei + liboeffis.
fn main() {
    println!("cargo:rustc-link-lib=ei");
    println!("cargo:rustc-link-lib=oeffis");
    println!("cargo:rerun-if-changed=build.rs");
}
