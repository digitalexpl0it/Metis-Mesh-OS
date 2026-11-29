fn main() {
    println!("cargo:rerun-if-changed=memory_5m.x");
    println!("cargo:rerun-if-changed=rodata_desc.x");
    println!(
        "cargo:rustc-link-search={}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap()
    );
}
