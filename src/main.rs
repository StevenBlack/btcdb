/// Mapping of Bitcoin block headers to a local PostgreSQL datastore.
/// Copyright 2024-2026 Steven Black <s@sbc.io>,
///
/// Licensed under the MIT license
/// http://opensource.org/licenses/MIT
/// This file may not be copied, modified, or distributed
/// except according to those terms.
///
use clap::{Parser, Subcommand};
use tokio_postgres::Error;

use utils::*;

mod coinbase;
mod config;
mod configcmd;
mod datastore;
mod modes;
mod moves;
mod rpcclient;
mod utils;

/// Defines our command line flags and options
#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {

    /// raise the datastore height by an arbitrary nummber of blocks.
    #[clap(short, long)]
    raise: Option<u64>,

    /// display the status of the datastore and the local blockchain.
    #[clap(short, long)]
    status: bool,

    /// update the local datastore level with the local Bitcoin blockchain.
    #[clap(short, long)]
    update: bool,

    #[command(subcommand)]
    command: Option<Commands>,

    // /// verbose output from commands.
    // #[clap(short, long)]
    // verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// show, test or edit the btcdb configuration (default: show).
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// track the block reward (coinbase) outputs of the blockchain.
    Coinbase {
        #[command(subcommand)]
        action: CoinbaseAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// display the configuration in effect.
    Show,
    /// check that the database, Bitcoin RPC and blocks directory settings work.
    Test,
    /// open the configuration file in $EDITOR.
    Edit,
}

#[derive(Subcommand)]
enum CoinbaseAction {
    /// show how far the coinbase tables have been ingested and scanned.
    Status,
    /// record the coinbase outputs of every block up to a height (N).
    Ingest {
        /// ingest every block through this height.
        #[arg(long, default_value_t = 15_000)]
        through: u64,
    },
    /// report which recently spent coinbase outputs moved again (nothing is stored).
    Moves {
        /// look back this many days for first spends of coinbase outputs.
        #[arg(long, default_value_t = 30)]
        days: u64,
        /// number of parallel RPC connections used to fetch blocks.
        #[arg(long, default_value_t = coinbase::DEFAULT_WORKERS)]
        workers: usize,
        /// list at most this many transactions that moved again.
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// the node's blocks/ directory (blk*.dat files); defaults to `blocks_dir` in the config file.
        #[arg(long)]
        blocks_dir: Option<std::path::PathBuf>,
        /// fetch blocks over RPC instead of reading block files (slow).
        #[arg(long, conflicts_with = "blocks_dir")]
        rpc: bool,
    },
    /// find the first spend of every tracked, still-unspent coinbase output.
    Scan {
        /// stay this many blocks behind the tip, to avoid recording spends that a reorg could undo.
        #[arg(long, default_value_t = coinbase::DEFAULT_CONFIRMATIONS)]
        confirmations: u64,
        /// number of parallel RPC connections used to fetch blocks.
        #[arg(long, default_value_t = coinbase::DEFAULT_WORKERS)]
        workers: usize,
        /// the node's blocks/ directory (blk*.dat files); defaults to `blocks_dir` in the config file.
        #[arg(long)]
        blocks_dir: Option<std::path::PathBuf>,
        /// fetch blocks over RPC instead of reading block files (slow).
        #[arg(long, conflicts_with = "blocks_dir")]
        rpc: bool,
    },
}

#[tokio::main]
async fn main()  -> Result<(), Error> {

    // parce the command line arguments
    let cli = Cli::parse();

    // make sure a configuration file exists before anything reads it
    let created = match config::ensure_config_file() {
        Ok(created) => created,
        Err(e) => {
            eprintln!("error: cannot create {}: {e}", config::get_config_file().display());
            std::process::exit(1);
        }
    };
    if created {
        eprintln!("btcdb: created a default configuration file at");
        eprintln!("  {}", config::get_config_file().display());
        eprintln!("set your credentials with `btcdb config edit`, then check them with `btcdb config test`.");
    }

    // the config command needs no database or node connection
    if let Some(Commands::Config { action }) = &cli.command {
        match action {
            None | Some(ConfigAction::Show) => configcmd::show(),
            Some(ConfigAction::Test) => {
                if !configcmd::test().await {
                    std::process::exit(1);
                }
            }
            Some(ConfigAction::Edit) => {
                if let Err(e) = configcmd::edit() {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            }
        }
        return Ok(());
    }

    if created {
        // the new file only holds placeholder credentials
        std::process::exit(1);
    }

    // our mode of operation
    let mode = modes::Mode::new().await;

    if let Some(Commands::Coinbase { action }) = cli.command {
        let result = match action {
            CoinbaseAction::Status => coinbase::status(&mode).await,
            CoinbaseAction::Ingest { through } => coinbase::ingest(&mode, through).await,
            CoinbaseAction::Moves { days, workers, limit, blocks_dir, rpc } => {
                let blocks_dir = if rpc {
                    None
                } else {
                    Some(blocks_dir.unwrap_or_else(|| {
                        std::path::PathBuf::from(config::get_coinbaseconfig().blocks_dir)
                    }))
                };
                moves::run(&mode, days, workers, limit, blocks_dir).await
            }
            CoinbaseAction::Scan { confirmations, workers, blocks_dir, rpc } => {
                let blocks_dir = if rpc {
                    None
                } else {
                    Some(blocks_dir.unwrap_or_else(|| {
                        std::path::PathBuf::from(config::get_coinbaseconfig().blocks_dir)
                    }))
                };
                coinbase::scan(&mode, confirmations, workers, blocks_dir).await
            }
        };
        if let Err(e) = result {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    if cli.status {
        status().await;
        return Ok(());
    }

    if let Some(raise) = cli.raise {
        raise_blockstats_table(&mode, raise).await.unwrap();
        return Ok(());
    }

    if cli.update {
        update_blockstats_table(&mode).await.unwrap();
        return Ok(());
    }

    // if we get here, we have no command line arguments
    // so we just print the status
    status().await;

    Ok(())
}

/// Print the status of the local blockchain and our local data store.
async fn status() {
    let mode = modes::Mode::new().await;
    let blockchainheight = get_blockchain_height(&mode).await.unwrap();
    println!("blockchain height: {}", blockchainheight);
    let storeheight = get_store_height(&mode).await.unwrap();
    println!("store height: {}", storeheight);
    let delta = blockchainheight - storeheight;
    if delta > 0 {
        println!("store is {} blocks behind the local blockchain", blockchainheight - storeheight);
        return;
    }
    println!("store and the local blockchain have equal height");
}
