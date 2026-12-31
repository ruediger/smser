#[tokio::main]
async fn main() -> std::process::ExitCode {
    smser::cli::run().await
}
