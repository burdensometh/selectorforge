#![forbid(unsafe_code)]

mod console;

fn main() -> std::process::ExitCode {
    console::run()
}
