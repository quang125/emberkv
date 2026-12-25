#![forbid(unsafe_code)]

use emberkv_server::{parse_args, run, EXIT_USAGE, USAGE};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(parsed) => std::process::exit(run(&parsed)),
        Err(e) => {
            eprintln!("emberkv-server: {e}");
            eprintln!("{USAGE}");
            std::process::exit(EXIT_USAGE);
        }
    }
}
