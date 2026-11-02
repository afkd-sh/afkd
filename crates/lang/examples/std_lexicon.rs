//! Prints the lexicon of the standard library, the markdown page the site publishes at
//! `/docs/stdlib`, generated from the checker's own table.

use std::process::ExitCode;

fn main() -> ExitCode {
    match afkd_lang::std_lexicon() {
        Ok(page) => {
            print!("{page}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("std_lexicon: {message}");
            ExitCode::FAILURE
        }
    }
}
