fn main() {
    // Slint looks for catalogues named after the package, and they are lily.po.
    // SAFETY: a build script has one thread.
    unsafe { std::env::set_var("CARGO_PKG_NAME", "lily") };
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        // One catalogue serves Slint and Rust, so its entries carry no context.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations("../lang");
    slint_build::compile_with_config("app.slint", config).expect("Slint UI compiles");
}
