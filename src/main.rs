use std::process::ExitCode;

fn main() -> ExitCode {
    if let Err(err) = relai::cli::run() {
        eprintln!("{}", relai::format_error(&err));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
