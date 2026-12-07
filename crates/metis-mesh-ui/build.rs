fn main() {
    let mut config = slint_build::CompilerConfiguration::new();

    if std::env::var_os("CARGO_FEATURE_EMBEDDED").is_some() {
        config = config
            .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer);
    }

    // Host builds (simulator and tests) keep element debug info so the headless Slint
    // testing backend can query the element tree. Embedded + wasm stay lean.
    if std::env::var_os("CARGO_FEATURE_EMBEDDED").is_none()
        && std::env::var_os("CARGO_FEATURE_WASM").is_none()
    {
        config = config.with_debug_info(true);
    }

    slint_build::compile_with_config("ui/main.slint", config)
        .expect("Failed to compile Metis Mesh OS Slint UI");
}
