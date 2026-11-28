//! Measure sustained synchronous submission against a single warm pipeline.
#[path = "offscreen/triangle.rs"]
mod triangle;

fn main() -> std::process::ExitCode {
    triangle::draw(triangle::Shading::VertexColorBenchmark { samples: 10_000, trace_calls: false })
}
