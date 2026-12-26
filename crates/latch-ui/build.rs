#[path = "../latch-shared/build/resources.rs"]
mod resources;

fn main() {
    resources::embed("Latch Quick Controls");
    slint_build::compile("ui/quick.slint").expect("slint compile");
}
