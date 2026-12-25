use emberkv_bench::{run, BenchError, USAGE};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = std::io::stdout().lock();
    if let Err(e) = run(&args, &mut out) {
        eprintln!("emberkv-bench: {e}");
        if matches!(e, BenchError::Usage(_)) {
            eprintln!("{USAGE}");
        }
        std::process::exit(e.exit_code());
    }
}
