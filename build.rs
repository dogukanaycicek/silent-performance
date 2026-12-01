fn main() {
    // Texts marked with @tr are translated from lang/<language>/LC_MESSAGES/silent-performance.po,
    // keyed by the English text alone (no per-component context).
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_bundled_translations("lang")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint UI failed to compile");
    println!("cargo:rerun-if-changed=lang");

    // Fan control needs administrator rights: embed a manifest so Windows asks for them on launch.
    // Only the app binary gets it, so `cargo test` still runs without a UAC prompt.
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:level='requireAdministrator'");
}
