use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "paw", version, about = "CLI control surface for pawd")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show daemon status and connected surfaces/plugins.
    Status,
    /// List active and recent background jobs.
    Jobs,
    /// Approve a pending Tier 2 action by approval ID.
    Approve { id: String },
    /// Reject a pending Tier 2 action by approval ID.
    Reject {
        id: String,
        #[arg(short, long)]
        reason: Option<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Status => println!("pawd local IPC not yet connected (Milestone 1.2)"),
        Command::Jobs => println!("no jobs (local IPC implemented in Milestone 1.2)"),
        Command::Approve { id } => println!("approval `{id}` queued (Milestone 1.2)"),
        Command::Reject { id, reason } => {
            println!("rejection `{id}` queued (reason: {reason:?}; Milestone 1.2)");
        }
    }
}
