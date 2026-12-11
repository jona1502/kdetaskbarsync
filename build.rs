fn main() {
    // Fluent follows the system light/dark color scheme and is compact enough
    // for a single small window.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    if let Err(err) = slint_build::compile_with_config("ui/main.slint", config) {
        // Build scripts report failure by exiting non-zero.
        eprintln!("slint compile failed: {err}");
        std::process::exit(1);
    }
}
