use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match mcpfs::run_helper(&args) {
        Ok(status) => ExitCode::from(status),
        Err(error) => {
            eprintln!("mcpfs: {error:#}");
            if mcpfs::is_usage_error(&error) {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
