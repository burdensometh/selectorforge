mod args;
mod driver;
mod ingest;
mod json;
mod protocol;
mod render;
mod session;
mod walks;

use args::Invocation;
use std::io::{self, Write};
use std::process::ExitCode;

pub fn run() -> ExitCode {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let invocation = Invocation::parse(std::env::args_os().skip(1));
    let result = invocation.and_then(|invocation| driver::run(invocation, &mut out));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let code = match error.code() {
                "input" | "limit" => 2,
                "conflict" => 3,
                "unavailable" => 4,
                _ => 1,
            };
            let stderr = io::stderr();
            let mut err = stderr.lock();
            let _ = render::error(&error).write_line(&mut err);
            let _ = err.flush();
            ExitCode::from(code)
        }
    }
}
