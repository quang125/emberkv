//! `emberkv-sim`: the simulator command line (`docs/sim.md` section 7).

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(emberkv_sim::cli::run(&args));
}
