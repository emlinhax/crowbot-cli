use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    crowbot::cli::run().await
}
