//! Time first pipeline creation and repeated draw/copy submission to completion.
#[path = "offscreen/triangle.rs"]
mod triangle;

fn main() -> std::process::ExitCode {
    triangle::draw(triangle::Shading::VertexColorBenchmark { samples: 100, trace_calls: false })
}
