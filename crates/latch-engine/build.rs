#[path = "../latch-shared/build/resources.rs"]
mod resources;

fn main() {
    resources::embed("Latch Engine");
}
