use std::process::ExitCode;

fn main() -> ExitCode {
    tuff::cli::run().unwrap_or_else(|error| {
        eprintln!("tuff: {error:#}");
        ExitCode::FAILURE
    })
}
