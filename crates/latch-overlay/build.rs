#[path = "../latch-shared/build/resources.rs"]
mod resources;

fn main() {
    resources::embed("Latch Sidebar");
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/sidebar.slint", config).expect("slint compile");
}
