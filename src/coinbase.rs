//! Coinbase (block reward) output tracking.
//!
//! Two independent jobs share the `coinbase_outputs` table:
//!
//! * **ingest** records every coinbase output from block 1 up to a chosen height `N`.
//!   `N` is simply the highest height already present in the table, so it can be raised
//!   at any time by ingesting further.
//! * **scan** walks the chain looking for the first spend of every tracked output that is
//!   still unspent. Each row carries `spend_checked_height`, so outputs added later (by
//!   raising `N`) are caught up from their own height without rescanning the others.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Instant;

use bitcoin::{OutPoint, Script, Txid};
use bitcoincore_rpc::{Auth, RpcApi};
use tokio_postgres::Client;

use crate::config::get_rpcconfig;
use crate::modes::Mode;

type BoxErr = Box<dyn std::error::Error>;

/// Blocks per database transaction while ingesting.
const INGEST_BATCH: u64 = 1_000;
/// Blocks per database transaction while scanning for spends.
const SCAN_BATCH: u64 = 500;
/// Default number of blocks to stay behind the tip when scanning, to avoid recording spends
/// from blocks that may be reorganised away.
pub const DEFAULT_CONFIRMATIONS: u64 = 6;
/// Default number of parallel RPC workers while scanning. Bitcoin Core serves 4 RPC threads
/// by default (`rpcthreads`), so more than that only queues unless the node is configured for it.
pub const DEFAULT_WORKERS: usize = 4;

/// A spend found while scanning: outpoint, block height, block time, spending txid.
type Hit = (OutPoint, u64, i64, Txid);

/// Result of scanning one batch of blocks.
struct BatchResult {
    hits: Vec<Hit>,
    /// blocks skipped because `blockstats` says they have no non-coinbase inputs
    skipped: u64,
}

/// A fresh Bitcoin RPC client from the configuration (one per worker thread).
fn new_rpc_client() -> Result<bitcoincore_rpc::Client, BoxErr> {
    let config = get_rpcconfig();
    Ok(bitcoincore_rpc::Client::new(
        config.url.as_str(),
        Auth::UserPass(config.username, config.password),
    )?)
}

/// Scan `heights` for spends of any outpoint in `pending`, using one thread per client.
///
/// A block whose hash matches an entry of `no_inputs` (blocks `blockstats` records with
/// `ins = 0`) cannot contain a spend and is not downloaded.
fn scan_blocks(
    clients: &[bitcoincore_rpc::Client],
    heights: &[u64],
    pending: &HashMap<OutPoint, u64>,
    no_inputs: &HashMap<u64, String>,
) -> Result<BatchResult, String> {
    let next = AtomicUsize::new(0);
    let outcomes: Vec<Result<BatchResult, String>> = thread::scope(|scope| {
        let workers: Vec<_> = clients
            .iter()
            .map(|rpc| {
                let next = &next;
                scope.spawn(move || -> Result<BatchResult, String> {
                    let mut out = BatchResult { hits: Vec::new(), skipped: 0 };
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&height) = heights.get(i) else { break };
                        let hash = rpc.get_block_hash(height).map_err(|e| e.to_string())?;
                        if no_inputs.get(&height).is_some_and(|h| *h == hash.to_string()) {
                            out.skipped += 1;
                            continue;
                        }
                        let block = rpc.get_block(&hash).map_err(|e| e.to_string())?;
                        let time = block.header.time as i64;
                        for tx in block.txdata.iter().skip(1) {
                            for input in &tx.input {
                                if let Some(&checked) = pending.get(&input.previous_output) {
                                    if checked < height {
                                        out.hits.push((
                                            input.previous_output,
                                            height,
                                            time,
                                            tx.compute_txid(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    Ok(out)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap_or_else(|_| Err("scan worker panicked".to_string())))
            .collect()
    });

    let mut total = BatchResult { hits: Vec::new(), skipped: 0 };
    for outcome in outcomes {
        let part = outcome?;
        total.hits.extend(part.hits);
        total.skipped += part.skipped;
    }
    Ok(total)
}

/// A short label for the kind of output script.
fn script_type(script: &Script) -> &'static str {
    if script.is_p2pk() {
        "p2pk"
    } else if script.is_p2pkh() {
        "p2pkh"
    } else if script.is_p2sh() {
        "p2sh"
    } else if script.is_p2wpkh() {
        "p2wpkh"
    } else if script.is_p2wsh() {
        "p2wsh"
    } else if script.is_p2tr() {
        "p2tr"
    } else if script.is_op_return() {
        "op_return"
    } else {
        "other"
    }
}

/// Run `body` inside a database transaction, rolling back on error.
async fn in_transaction<T, F>(client: &Client, body: F) -> Result<T, BoxErr>
where
    F: AsyncFnOnce() -> Result<T, BoxErr>,
{
    client.batch_execute("BEGIN").await?;
    match body().await {
        Ok(value) => {
            client.batch_execute("COMMIT").await?;
            Ok(value)
        }
        Err(e) => {
            let _ = client.batch_execute("ROLLBACK").await;
            Err(e)
        }
    }
}

/// The highest block height whose coinbase outputs are stored (0 when empty).
pub async fn get_ingested_height(client: &Client) -> Result<u64, BoxErr> {
    let row = client
        .query_one(
            "SELECT COALESCE(MAX(height), 0) FROM public.coinbase_outputs",
            &[],
        )
        .await?;
    Ok(row.get::<_, i64>(0) as u64)
}

/// Record the coinbase outputs of blocks `(current N)+1 ..= through`.
pub async fn ingest(mode: &Mode, through: u64) -> Result<(), BoxErr> {
    let rpc = &mode.rpc.rpc;
    let client = &mode.store.client;

    let tip = rpc.get_block_count()?;
    if through > tip {
        return Err(format!("--through {through} is beyond the blockchain tip {tip}").into());
    }
    let current = get_ingested_height(client).await?;
    if through <= current {
        println!("already ingested through block {current}; nothing to do");
        return Ok(());
    }

    let started = Instant::now();
    let mut next = current + 1;
    while next <= through {
        let end = (next + INGEST_BATCH - 1).min(through);
        let inserted = in_transaction(client, async || {
            ingest_range(mode, next, end).await
        })
        .await?;
        println!(
            "ingested blocks {next}..={end} ({inserted} outputs) [{:.1}s elapsed]",
            started.elapsed().as_secs_f64()
        );
        next = end + 1;
    }
    Ok(())
}

/// Insert the coinbase outputs of blocks `from ..= to`. Caller provides the transaction.
async fn ingest_range(mode: &Mode, from: u64, to: u64) -> Result<u64, BoxErr> {
    let rpc = &mode.rpc.rpc;
    let client = &mode.store.client;

    // A later coinbase with the same txid replaces an earlier one (BIP30 exceptions near
    // blocks 91842 and 91880), so the later row wins and any spend state is reset.
    let insert = client
        .prepare(
            "INSERT INTO public.coinbase_outputs (
                 txid, vout, height, block_time, value, script_type, unspendable,
                 script_pubkey, spend_checked_height
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $3)
             ON CONFLICT (txid, vout) DO UPDATE SET
                 height = EXCLUDED.height,
                 block_time = EXCLUDED.block_time,
                 value = EXCLUDED.value,
                 script_type = EXCLUDED.script_type,
                 unspendable = EXCLUDED.unspendable,
                 script_pubkey = EXCLUDED.script_pubkey,
                 spend_checked_height = EXCLUDED.spend_checked_height,
                 spent_height = NULL,
                 spent_time = NULL,
                 spending_txid = NULL",
        )
        .await?;

    let mut inserted = 0u64;
    for height in from..=to {
        let hash = rpc.get_block_hash(height)?;
        let block = rpc.get_block(&hash)?;
        let coinbase = block
            .txdata
            .first()
            .ok_or_else(|| format!("block {height} has no transactions"))?;
        let txid = coinbase.compute_txid().to_string();
        let block_time = block.header.time as i64;

        for (vout, output) in coinbase.output.iter().enumerate() {
            let script = output.script_pubkey.as_script();
            client
                .execute(
                    &insert,
                    &[
                        &txid,
                        &(vout as i32),
                        &(height as i64),
                        &block_time,
                        &(output.value.to_sat() as i64),
                        &script_type(script),
                        &(script.is_op_return() || script.len() > 10_000),
                        &script.as_bytes(),
                    ],
                )
                .await?;
            inserted += 1;
        }
    }
    Ok(inserted)
}

/// Find the first spend of every tracked, still-unspent coinbase output.
///
/// Scans each block from the lowest `spend_checked_height` of any unspent output up to
/// `tip - confirmations`, so a freshly raised `N` is caught up and the rest resume where
/// they left off.
pub async fn scan(mode: &Mode, confirmations: u64, workers: usize) -> Result<(), BoxErr> {
    let rpc = &mode.rpc.rpc;
    let client = &mode.store.client;

    let tip = rpc.get_block_count()?;
    let target = tip.saturating_sub(confirmations);

    // outpoint -> highest block already checked for a spend of it
    let rows = client
        .query(
            "SELECT txid, vout, spend_checked_height
             FROM public.coinbase_outputs
             WHERE spent_height IS NULL AND NOT unspendable",
            &[],
        )
        .await?;
    let mut pending: HashMap<OutPoint, u64> = HashMap::with_capacity(rows.len());
    for row in &rows {
        let txid = Txid::from_str(row.get::<_, &str>(0))?;
        let vout = row.get::<_, i32>(1) as u32;
        let checked = row.get::<_, i64>(2) as u64;
        pending.insert(OutPoint::new(txid, vout), checked);
    }

    let Some(&lowest) = pending.values().min() else {
        println!("no unspent coinbase outputs to scan (is the table empty?)");
        return Ok(());
    };
    if lowest >= target {
        println!("scan is up to date through block {target}");
        return Ok(());
    }
    println!(
        "scanning blocks {}..={target} for spends of {} unspent coinbase outputs",
        lowest + 1,
        pending.len()
    );

    // Blocks that `blockstats` says have no non-coinbase inputs cannot contain a spend.
    // Each is still confirmed against the node's block hash before it is skipped.
    let no_input_rows = client
        .query(
            "SELECT height, blockhash FROM public.blockstats
             WHERE ins = 0 AND height > $1 AND height <= $2",
            &[&(lowest as i64), &(target as i64)],
        )
        .await?;
    let no_inputs: HashMap<u64, String> = no_input_rows
        .iter()
        .map(|r| (r.get::<_, i64>(0) as u64, r.get::<_, String>(1)))
        .collect();
    println!(
        "{} blocks have no inputs and will be skipped; using {workers} RPC workers",
        no_inputs.len()
    );

    let clients = (0..workers.max(1))
        .map(|_| new_rpc_client())
        .collect::<Result<Vec<_>, _>>()?;

    let started = Instant::now();
    let mut skipped_total = 0u64;
    let mut next = lowest + 1;
    while next <= target {
        let end = (next + SCAN_BATCH - 1).min(target);

        // Look for spends (reads only; nothing is written until the batch is complete).
        let heights: Vec<u64> = (next..=end).collect();
        let BatchResult { hits, skipped } = scan_blocks(&clients, &heights, &pending, &no_inputs)?;
        skipped_total += skipped;

        in_transaction(client, async || {
            for (outpoint, height, time, spending_txid) in &hits {
                client
                    .execute(
                        "UPDATE public.coinbase_outputs
                         SET spent_height = $3, spent_time = $4, spending_txid = $5
                         WHERE txid = $1 AND vout = $2",
                        &[
                            &outpoint.txid.to_string(),
                            &(outpoint.vout as i32),
                            &(*height as i64),
                            time,
                            &spending_txid.to_string(),
                        ],
                    )
                    .await?;
            }
            client
                .execute(
                    "UPDATE public.coinbase_outputs
                     SET spend_checked_height = $1
                     WHERE spent_height IS NULL AND NOT unspendable AND spend_checked_height < $1",
                    &[&(end as i64)],
                )
                .await?;
            Ok::<(), BoxErr>(())
        })
        .await?;

        for (outpoint, ..) in &hits {
            pending.remove(outpoint);
        }
        for checked in pending.values_mut() {
            if *checked < end {
                *checked = end;
            }
        }

        let done = end - lowest;
        let rate = done as f64 / started.elapsed().as_secs_f64().max(0.001);
        println!(
            "scanned through block {end}/{target}: {} spends this batch, {} still unspent, {skipped_total} blocks skipped [{rate:.1} blocks/s]",
            hits.len(),
            pending.len()
        );
        next = end + 1;
    }
    Ok(())
}

/// Print a summary of the coinbase tables and the scan position.
pub async fn status(mode: &Mode) -> Result<(), BoxErr> {
    let rpc = &mode.rpc.rpc;
    let client = &mode.store.client;
    let tip = rpc.get_block_count()?;

    let row = client
        .query_one(
            "SELECT COUNT(*),
                    COALESCE(MAX(height), 0),
                    COUNT(*) FILTER (WHERE unspendable),
                    COUNT(*) FILTER (WHERE spent_height IS NOT NULL),
                    COALESCE(MIN(spend_checked_height) FILTER (WHERE spent_height IS NULL AND NOT unspendable), 0)
             FROM public.coinbase_outputs",
            &[],
        )
        .await?;
    let total: i64 = row.get(0);
    let n: i64 = row.get(1);
    let unspendable: i64 = row.get(2);
    let spent: i64 = row.get(3);
    let scanned: i64 = row.get(4);

    println!("blockchain height: {tip}");
    println!("ingested through block (N): {n}");
    println!("coinbase outputs: {total} ({unspendable} unspendable)");
    println!("spent so far: {spent}");
    if total > 0 {
        println!("unspent outputs checked for spends through block: {scanned}");
    }
    Ok(())
}
