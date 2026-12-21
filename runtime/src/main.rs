//! The Docker image's entrypoint; the runtime itself is the library: #3112.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    darkmux_runtime::main_with(&args)
}
