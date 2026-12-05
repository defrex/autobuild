//! `ab-tickets-github`: the GitHub Issues ticket adapter companion binary.
//! Spawned by `ab` and spoken to over stdio NDJSON JSON-RPC 2.0.

use std::io;
use std::process::ExitCode;

use ab_tickets_github::{Deps, VERSION, run};

const USAGE: &str = "usage: ab-tickets-github [--version | --help]\n\n\
Autobuild's GitHub Issues ticket adapter. It speaks the stdio NDJSON JSON-RPC \
protocol and is spawned by `ab` when `[tickets].source = \"github\"`; it is not \
meant to be run by hand.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => {}
        [flag] if flag == "--version" || flag == "-V" => {
            println!("ab-tickets-github {VERSION}");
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
    // `io::Stdout` (not its `!Send` lock): watch workers write events too,
    // serialized line by line by the server.
    match run(io::stdin().lock(), io::stdout(), Deps::production()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ab-tickets-github: {e}");
            ExitCode::FAILURE
        }
    }
}
