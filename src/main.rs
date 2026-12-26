use std::io::{self, ErrorKind};
use std::process::ExitCode;

fn main() -> ExitCode {
    match tuff::cli::run() {
        Ok(code) => code,
        Err(error) => {
            let pipe = error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == ErrorKind::BrokenPipe);
            if pipe {
                return ExitCode::SUCCESS;
            }
            eprintln!("tuff: {error:#}");
            ExitCode::FAILURE
        }
    }
}
