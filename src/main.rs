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
mod datastore;
mod modes;
mod rpcclient;
mod utils;

/// Defines our command line flags and options
#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {

    /// display configuration information.
    #[clap(short, long)]
    config: bool,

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
    /// track the block reward (coinbase) outputs of the early blockchain.
    Coinbase {
        #[command(subcommand)]
        action: CoinbaseAction,
    },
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
    /// find the first spend of every tracked, still-unspent coinbase output.
    Scan {
        /// stay this many blocks behind the tip, to avoid recording spends that a reorg could undo.
        #[arg(long, default_value_t = coinbase::DEFAULT_CONFIRMATIONS)]
        confirmations: u64,
        /// number of parallel RPC connections used to fetch blocks.
        #[arg(long, default_value_t = coinbase::DEFAULT_WORKERS)]
        workers: usize,
        /// read the node's blocks/ directory (blk*.dat files) instead of fetching blocks over RPC.
        #[arg(long)]
        blocks_dir: Option<std::path::PathBuf>,
    },
}

#[tokio::main]
async fn main()  -> Result<(), Error> {

    // parce the command line arguments
    let cli = Cli::parse();

    // our mode of operation
    let mode = modes::Mode::new().await;

    if let Some(Commands::Coinbase { action }) = cli.command {
        let result = match action {
            CoinbaseAction::Status => coinbase::status(&mode).await,
            CoinbaseAction::Ingest { through } => coinbase::ingest(&mode, through).await,
            CoinbaseAction::Scan { confirmations, workers, blocks_dir } => {
                coinbase::scan(&mode, confirmations, workers, blocks_dir).await
            }
        };
        if let Err(e) = result {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    if cli.config {
        config();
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

/// Display configuration information.
/// * Location of the configuration file
/// * SQL configuration
/// * RPC configuration
fn config() {
    println!();
    println!("================================");
    println!("btcdb Configuration information:");
    println!("================================");
    println!();
    println!("btcdb configuration file lication:");
    println!("  {:?}", config::get_config_file());
    println!();
    println!("{}", config::get_sqlconfig());
    println!();
    println!("{}", config::get_rpcconfig());
    println!();
}

