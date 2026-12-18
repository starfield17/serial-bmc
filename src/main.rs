#![forbid(unsafe_code)]

use std::env;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let outcome = serial_bmc::cli::run(&args);
    println!("{}", outcome.stdout);
    process::exit(outcome.exit_code);
}
