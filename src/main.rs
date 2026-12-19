#![forbid(unsafe_code)]

use std::env;
use std::io;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Some(mcp_args) = serial_bmc::cli::extract_mcp_args(&args) {
        let code = serial_bmc::cli::run_mcp(mcp_args, io::stdin().lock(), io::stdout().lock());
        process::exit(code);
    }
    let outcome = serial_bmc::cli::run(&args);
    println!("{}", outcome.stdout);
    process::exit(outcome.exit_code);
}
