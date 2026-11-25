fn main() {
    let mut config = slint_build::CompilerConfiguration::new();

    if std::env::var_os("CARGO_FEATURE_EMBEDDED").is_some() {
        config = config
            .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer);
    }

    slint_build::compile_with_config("ui/main.slint", config)
        .expect("Failed to compile Metis Mesh OS Slint UI");
}
