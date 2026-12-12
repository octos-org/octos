//! `octos-kernel`: the minimal entry as its own binary.
//! `octos --minimal` runs the same code.
use std::process::ExitCode;

fn main() -> ExitCode {
    match octos_drivers::minimal::run(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        // The message and its causes on one line, without the source location.
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
