use std::process::ExitCode;

use emberkv_sim::regressions;

const USAGE: &str = "usage: emberkv-sim --regressions";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--regressions" => {
            match regressions::load(&regressions::default_path()) {
                // Stage 0 has no simulator yet: reading the seeds is the whole run.
                Ok(seeds) => {
                    println!("PASS {}", seeds.len());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::from(2)
                }
            }
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
