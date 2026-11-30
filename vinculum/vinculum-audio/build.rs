#[path = "../pdl/generate.rs"]
mod pdl;

fn main() {
    pdl::generate("avdtp");
    pdl::generate("avrcp");
}
