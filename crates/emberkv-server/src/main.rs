#![forbid(unsafe_code)]

use emberkv_server::{execute, parse_args, EXIT_USAGE, USAGE};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(cmd) => std::process::exit(execute(&cmd)),
        Err(e) => {
            eprintln!("emberkv-server: {e}");
            eprintln!("{USAGE}");
            std::process::exit(EXIT_USAGE);
        }
    }
}
