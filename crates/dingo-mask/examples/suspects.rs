//! Prints the list "Are these names?" for text files, to look at it and to measure it.
//!
//!     cargo run -p dingo-mask --example suspects -- FILE...

use dingo_mask::suspects::{list, Harmless};

fn main() -> std::io::Result<()> {
    let texts = std::env::args()
        .skip(1)
        .map(std::fs::read_to_string)
        .collect::<Result<Vec<_>, _>>()?;
    for one in list(texts.iter().map(String::as_str), &[], &Harmless::default()) {
        let example = one.example;
        println!(
            "{}\t{}\t{}\t{}«{}»{}",
            one.name, one.places, one.reason, example.before, example.name, example.after
        );
    }
    Ok(())
}
