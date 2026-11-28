#[path = "offscreen/triangle.rs"]
mod triangle;

fn main() -> std::process::ExitCode {
    triangle::draw(triangle::Shading::VertexColor)
}
