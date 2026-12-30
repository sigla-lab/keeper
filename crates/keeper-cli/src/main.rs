//! `keeperd`: the long-running daemon and its command line are one binary.

mod daemon;
mod envelope;
mod pair;
mod replay;
mod reset;
mod status;
mod stop;
mod time;

use std::error::Error;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Trades on Hyperliquid from this machine.
#[derive(Parser)]
#[command(name = "keeperd")]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Init(daemon::Init),
    Run(daemon::Run),
    Start(daemon::Start),
    Pair(pair::Arguments),
    Status(status::Arguments),
    Pause(stop::Pause),
    End(stop::End),
    KillSwitch(stop::KillSwitch),
    Reset(reset::Arguments),
    CheckKeyLeaks(daemon::CheckKeyLeaks),
    Replay(replay::Arguments),
}

fn main() -> ExitCode {
    let result: Result<(), Box<dyn Error>> = match Arguments::parse().command {
        Command::Init(arguments) => arguments.run(),
        Command::Run(arguments) => arguments.run(),
        Command::Start(arguments) => arguments.run(),
        Command::Pair(arguments) => arguments.run(),
        Command::Status(arguments) => arguments.run(),
        Command::Pause(arguments) => arguments.run(),
        Command::End(arguments) => arguments.run(),
        Command::KillSwitch(arguments) => arguments.run(),
        Command::Reset(arguments) => arguments.run(),
        Command::CheckKeyLeaks(arguments) => arguments.run(),
        Command::Replay(arguments) => replay::run(&arguments),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
