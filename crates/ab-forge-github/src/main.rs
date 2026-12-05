//! `ab-forge-github`: the GitHub forge adapter companion binary.
//! Spawned by `ab` and spoken to over stdio NDJSON JSON-RPC 2.0.

use std::io;
use std::process::ExitCode;

use ab_forge_github::{Deps, VERSION, run};

const USAGE: &str = "usage: ab-forge-github [--version]\n\n\
Autobuild's GitHub forge adapter. It speaks the stdio NDJSON JSON-RPC \
protocol and is spawned by `ab` when `[forge].provider = \"github\"`; it is not \
meant to be run by hand.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => {}
        [flag] if flag == "--version" || flag == "-V" => {
            println!("ab-forge-github {VERSION}");
            return ExitCode::SUCCESS;
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    }
    let stdin = io::stdin();
    match run(stdin.lock(), io::stdout(), Deps::production()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ab-forge-github: {e}");
            ExitCode::FAILURE
        }
    }
}
