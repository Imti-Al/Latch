#[path = "../latch-shared/build/resources.rs"]
mod resources;

fn main() {
    resources::embed("Latch Tray Menu");
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/popup.slint", config).expect("slint compile");
}
