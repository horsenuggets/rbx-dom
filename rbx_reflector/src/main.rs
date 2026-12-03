mod api_dump;
mod cli;
mod defaults;
mod patches;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::Args;

fn main() -> ExitCode {
    if let Err(err) = cli::install_cancellation_handler() {
        eprintln!("Error installing cancellation handler. {err:?}");
        return ExitCode::FAILURE;
    }

    let args = Args::parse();

    let log_env = env_logger::Env::default().default_filter_or("info");

    env_logger::Builder::from_env(log_env)
        .format_module_path(false)
        .format_timestamp(None)
        .init();

    if let Err(err) = args.run() {
        eprintln!("Error. {err:?}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
