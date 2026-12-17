mod defs;
mod update;

use clap::Parser;
use defs::Cli;

fn main() {
    let cli = Cli::parse();

    // All work happens in `update::run` so destructors (e.g. work dir cleanup) run before the process exits
    let code = update::run(cli);
    std::process::exit(code);
}
