//! Say whether a file is a surface stage a renderer may be given.
fn main() {
    let path = std::env::args().nth(1).expect("usage: admit_stage FILE.spv");
    let bytes = std::fs::read(&path).expect("read");
    match fresco_3d::admit_stage(&bytes) {
        Ok(words) => println!("admitted: {} words", words.len()),
        Err(why) => {
            println!("refused: {why}");
            std::process::exit(1);
        }
    }
}
