mod commands;
mod config;
mod metadata;
mod notebook;
mod renewal;
mod timing;
mod walrus;
mod watcher;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "wfs", about = "Decentralised file system over Walrus")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Mkdir { path: String },
    Ls { path: String },
    Mv { src: String, dst: String },
    Cp { src: String, dst: String },
    Rm {
        path: String,
        #[arg(short, long)]
        recursive: bool,
    },
    Config,
    Refresh,
    Get { fs_path: String, local_file: String },
    Daemon,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Cmd::Mkdir { path } => commands::mkdir(&path).await?,
        Cmd::Ls { path } => commands::ls(&path)?,
        Cmd::Mv { src, dst } => commands::mv(&src, &dst).await?,
        Cmd::Cp { src, dst } => commands::cp(&src, &dst).await?,
        Cmd::Rm { path, recursive } => commands::rm(&path, recursive).await?,
        Cmd::Config => println!("{:#?}", config::load()?),
        Cmd::Refresh => commands::refresh().await?,
        Cmd::Get {
            fs_path,
            local_file,
        } => commands::get(&fs_path, &local_file).await?,
        Cmd::Daemon => {
            let config = config::load()?;
            tokio::select! {
                result = watcher::run(&config) => result,
                result = renewal::run(&config) => result,
            }?;
        }
    }
    Ok(())
}
