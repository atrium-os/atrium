//! Measure submit and wait-idle separately across both sides of the Fresco burst limit.
#[path = "offscreen/triangle.rs"]
mod triangle;

fn main() -> std::process::ExitCode {
    triangle::draw(triangle::Shading::VertexColorBenchmark { samples: 1_024, trace_calls: true })
}
