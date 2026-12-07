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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Instant;

use bitcoin::block::Header;
use bitcoin::{Block, BlockHash, OutPoint, Script, Txid};
use bitcoincore_rpc::{Auth, RpcApi};
use tokio_postgres::Client;

use crate::config::get_rpcconfig;
use crate::modes::Mode;

type BoxErr = Box<dyn std::error::Error>;

/// Blocks per database transaction while ingesting.
const INGEST_BATCH: u64 = 1_000;
/// Blocks per database transaction while scanning for spends.
pub(crate) const SCAN_BATCH: u64 = 500;
/// Default number of blocks to stay behind the tip when scanning, to avoid recording spends
/// from blocks that may be reorganised away.
pub const DEFAULT_CONFIRMATIONS: u64 = 6;
/// Default number of parallel RPC workers while scanning. Bitcoin Core serves 4 RPC threads
/// by default (`rpcthreads`), so more than that only queues unless the node is configured for it.
pub const DEFAULT_WORKERS: usize = 4;

/// A spend found while scanning: outpoint, block height, block time, spending txid.
pub(crate) type Hit = (OutPoint, u64, i64, Txid);

/// Result of scanning one batch of blocks.
pub(crate) struct BatchResult {
    pub(crate) hits: Vec<Hit>,
    /// blocks skipped because `blockstats` says they have no non-coinbase inputs
    #[allow(dead_code)]
    pub(crate) skipped: u64,
}

/// A fresh Bitcoin RPC client from the configuration (one per worker thread).
pub(crate) fn new_rpc_client() -> Result<bitcoincore_rpc::Client, BoxErr> {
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
pub(crate) fn scan_blocks(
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
pub async fn scan(
    mode: &Mode,
    confirmations: u64,
    workers: usize,
    blocks_dir: Option<PathBuf>,
) -> Result<(), BoxErr> {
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

    if let Some(dir) = blocks_dir {
        return scan_files(mode, &dir, workers, &pending, lowest, target).await;
    }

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

        record_batch(client, &hits, end).await?;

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

/// Store the spends found in a scan and advance every unspent output's checked height to `end`.
async fn record_batch(client: &Client, hits: &[Hit], end: u64) -> Result<(), BoxErr> {
    in_transaction(client, async || {
        for (outpoint, height, time, spending_txid) in hits {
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
    .await
}

// ---------------------------------------------------------------------------------------------
// Scanning the node's block files (blk*.dat) directly
// ---------------------------------------------------------------------------------------------

/// Network magic that precedes every block in a mainnet `blk*.dat` file.
pub(crate) const MAINNET_MAGIC: [u8; 4] = [0xf9, 0xbe, 0xb4, 0xd9];

/// What one block file contributed to a scan.
struct FileResult {
    hits: Vec<Hit>,
    /// heights of the main-chain blocks found in the file
    seen: Vec<u64>,
    skipped: u64,
}

/// The obfuscation key Bitcoin Core applies to its block files (`xor.dat`); zero when absent.
pub(crate) fn read_xor_key(blocks_dir: &Path) -> Result<[u8; 8], BoxErr> {
    let path = blocks_dir.join("xor.dat");
    match std::fs::read(&path) {
        Ok(bytes) if bytes.len() == 8 => {
            let mut key = [0u8; 8];
            key.copy_from_slice(&bytes);
            Ok(key)
        }
        Ok(bytes) => {
            Err(format!("{} has unexpected length {}", path.display(), bytes.len()).into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok([0u8; 8]),
        Err(e) => Err(e.into()),
    }
}

/// Copy `buf[start..start + len]`, removing the file obfuscation (the key repeats from byte 0).
pub(crate) fn unxor(buf: &[u8], start: usize, len: usize, key: &[u8; 8]) -> Vec<u8> {
    let mut out = buf[start..start + len].to_vec();
    if *key != [0u8; 8] {
        for (i, byte) in out.iter_mut().enumerate() {
            *byte ^= key[(start + i) % 8];
        }
    }
    out
}

/// Scan one `blk*.dat` file: every block on the main chain (per `heights`) is checked for
/// spends of the `pending` outputs. Blocks not on the main chain are ignored.
fn scan_block_file(
    path: &Path,
    key: &[u8; 8],
    heights: &HashMap<BlockHash, u64>,
    no_inputs: &HashSet<BlockHash>,
    pending: &HashMap<OutPoint, u64>,
) -> Result<FileResult, String> {
    let name = path.display();
    let buf = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
    let mut out = FileResult { hits: Vec::new(), seen: Vec::new(), skipped: 0 };

    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let frame = unxor(&buf, pos, 8, key);
        if frame[..4] != MAINNET_MAGIC[..] {
            break; // zero padding after the last block (or an unreadable tail)
        }
        let size = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize;
        let start = pos + 8;
        if size < 80 || start + size > buf.len() {
            return Err(format!("{name}: truncated block record at offset {pos}"));
        }
        pos = start + size;

        let header: Header = bitcoin::consensus::deserialize(&unxor(&buf, start, 80, key))
            .map_err(|e| format!("{name}: bad block header at offset {start}: {e}"))?;
        let hash = header.block_hash();
        let Some(&height) = heights.get(&hash) else { continue };
        out.seen.push(height);
        if no_inputs.contains(&hash) {
            out.skipped += 1;
            continue;
        }

        let block: Block = bitcoin::consensus::deserialize(&unxor(&buf, start, size, key))
            .map_err(|e| format!("{name}: bad block at height {height}: {e}"))?;
        let time = block.header.time as i64;
        for tx in block.txdata.iter().skip(1) {
            for input in &tx.input {
                if let Some(&checked) = pending.get(&input.previous_output) {
                    if checked < height {
                        out.hits.push((input.previous_output, height, time, tx.compute_txid()));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Scan for spends by reading the node's block files instead of asking for each block over RPC.
///
/// The main chain is taken from the `blockstats` table (height -> block hash), so blocks in the
/// files that are not on it (stale forks) are ignored. Nothing is recorded unless every
/// main-chain block in range was found, so a partial pass never advances the scan position.
async fn scan_files(
    mode: &Mode,
    blocks_dir: &Path,
    workers: usize,
    pending: &HashMap<OutPoint, u64>,
    lowest: u64,
    target: u64,
) -> Result<(), BoxErr> {
    let client = &mode.store.client;

    let rows = client
        .query(
            "SELECT height, blockhash, ins FROM public.blockstats
             WHERE height > $1 AND height <= $2",
            &[&(lowest as i64), &(target as i64)],
        )
        .await?;
    let mut heights: HashMap<BlockHash, u64> = HashMap::with_capacity(rows.len());
    let mut no_inputs: HashSet<BlockHash> = HashSet::new();
    let mut effective_target = lowest;
    let mut tip_hash = String::new();
    for row in &rows {
        let height = row.get::<_, i64>(0) as u64;
        let hash_text = row.get::<_, &str>(1);
        let hash = BlockHash::from_str(hash_text)?;
        heights.insert(hash, height);
        if row.get::<_, i64>(2) == 0 {
            no_inputs.insert(hash);
        }
        if height > effective_target {
            effective_target = height;
            tip_hash = hash_text.to_string();
        }
    }
    let expected = effective_target - lowest;
    if heights.len() as u64 != expected {
        return Err(format!(
            "blockstats has gaps between blocks {} and {effective_target}: {} rows, expected {expected}",
            lowest + 1,
            heights.len()
        )
        .into());
    }
    if effective_target < target {
        println!("blockstats ends at block {effective_target}; scanning through it (run `btcdb -u` to extend it)");
    }
    // Make sure blockstats and the node agree on the chain.
    let node_hash = mode.rpc.rpc.get_block_hash(effective_target)?.to_string();
    if node_hash != tip_hash {
        return Err(format!(
            "blockstats disagrees with the node at block {effective_target} (reorg?); update blockstats and retry"
        )
        .into());
    }

    let key = read_xor_key(blocks_dir)?;
    let mut files: Vec<PathBuf> = std::fs::read_dir(blocks_dir)
        .map_err(|e| {
            format!(
                "cannot read the blocks directory {}: {e}\n  set it with `btcdb config edit`, pass --blocks-dir, or use --rpc",
                blocks_dir.display()
            )
        })?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("blk") && n.ends_with(".dat"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no blk*.dat files found in {}", blocks_dir.display()).into());
    }
    println!(
        "reading {} block files from {} with {workers} workers; looking for spends in blocks {}..={effective_target} of {} unspent coinbase outputs",
        files.len(),
        blocks_dir.display(),
        lowest + 1,
        pending.len()
    );

    let started = Instant::now();
    let next_file = AtomicUsize::new(0);
    let files_done = AtomicUsize::new(0);
    let outcomes: Vec<Result<Vec<FileResult>, String>> = thread::scope(|scope| {
        let handles: Vec<_> = (0..workers.max(1))
            .map(|_| {
                let (files, key, heights, no_inputs) = (&files, &key, &heights, &no_inputs);
                let (next_file, files_done) = (&next_file, &files_done);
                scope.spawn(move || -> Result<Vec<FileResult>, String> {
                    let mut results = Vec::new();
                    loop {
                        let i = next_file.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = files.get(i) else { break };
                        results.push(scan_block_file(path, key, heights, no_inputs, pending)?);
                        let done = files_done.fetch_add(1, Ordering::Relaxed) + 1;
                        if done % 10 == 0 || done == files.len() {
                            println!(
                                "processed {done}/{} block files [{:.0}s elapsed]",
                                files.len(),
                                started.elapsed().as_secs_f64()
                            );
                        }
                    }
                    Ok(results)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err("scan worker panicked".to_string())))
            .collect()
    });

    let mut hits: Vec<Hit> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::with_capacity(heights.len());
    let mut skipped = 0u64;
    for outcome in outcomes {
        for file in outcome? {
            hits.extend(file.hits);
            seen.extend(file.seen);
            skipped += file.skipped;
        }
    }
    if seen.len() as u64 != expected {
        let missing: Vec<u64> = (lowest + 1..=effective_target)
            .filter(|h| !seen.contains(h))
            .take(10)
            .collect();
        return Err(format!(
            "found {} of {expected} main-chain blocks in the block files (first missing heights: {missing:?}); nothing was recorded",
            seen.len()
        )
        .into());
    }

    record_batch(client, &hits, effective_target).await?;
    println!(
        "done: {} spends found through block {effective_target} ({skipped} blocks skipped as input-free) in {:.0}s",
        hits.len(),
        started.elapsed().as_secs_f64()
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::absolute::LockTime;
    use bitcoin::block::Version;
    use bitcoin::hashes::Hash;
    use bitcoin::{
        transaction, Amount, CompactTarget, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode,
        TxOut, Witness,
    };

    fn tx_spending(inputs: Vec<OutPoint>) -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: LockTime::ZERO,
            input: inputs
                .into_iter()
                .map(|previous_output| TxIn {
                    previous_output,
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                })
                .collect(),
            output: vec![TxOut { value: Amount::from_sat(1), script_pubkey: ScriptBuf::new() }],
        }
    }

    fn block(nonce: u32, txdata: Vec<Transaction>) -> Block {
        Block {
            header: Header {
                version: Version::ONE,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: 1_231_006_505 + nonce,
                bits: CompactTarget::from_consensus(0x1d00ffff),
                nonce,
            },
            txdata,
        }
    }

    /// Frame blocks like a blk*.dat file, add trailing zero padding, then obfuscate with `key`.
    fn block_file(blocks: &[&Block], key: &[u8; 8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for b in blocks {
            let raw = bitcoin::consensus::serialize(*b);
            bytes.extend_from_slice(&MAINNET_MAGIC);
            bytes.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&raw);
        }
        bytes.extend_from_slice(&[0u8; 32]);
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte ^= key[i % 8];
        }
        bytes
    }

    #[test]
    fn finds_spend_in_obfuscated_block_file() {
        let target = OutPoint::new(Txid::from_byte_array([7u8; 32]), 0);
        let other = OutPoint::new(Txid::from_byte_array([9u8; 32]), 3);
        let coinbase = tx_spending(vec![OutPoint::null()]);
        let spender = tx_spending(vec![other, target]);

        let on_chain = block(1, vec![coinbase.clone(), spender.clone()]);
        let stale_fork = block(2, vec![coinbase.clone(), spender]); // not in the height map
        let empty = block(3, vec![coinbase]); // on chain, flagged as having no inputs

        let heights = HashMap::from([(on_chain.block_hash(), 50u64), (empty.block_hash(), 51u64)]);
        let no_inputs = HashSet::from([empty.block_hash()]);
        let pending = HashMap::from([(target, 10u64)]);

        for key in [[0u8; 8], [1, 2, 3, 4, 5, 6, 7, 8]] {
            let path = std::env::temp_dir().join(format!(
                "btcdb-test-blk-{}-{}.dat",
                std::process::id(),
                key[0]
            ));
            std::fs::write(&path, block_file(&[&stale_fork, &on_chain, &empty], &key)).unwrap();
            let result = scan_block_file(&path, &key, &heights, &no_inputs, &pending).unwrap();
            std::fs::remove_file(&path).unwrap();

            let mut seen = result.seen.clone();
            seen.sort();
            assert_eq!(seen, vec![50, 51]);
            assert_eq!(result.skipped, 1);
            assert_eq!(result.hits.len(), 1);
            let (outpoint, height, time, _txid) = &result.hits[0];
            assert_eq!(*outpoint, target);
            assert_eq!(*height, 50);
            assert_eq!(*time, on_chain.header.time as i64);
        }
    }

    #[test]
    fn already_checked_heights_are_not_reported() {
        let target = OutPoint::new(Txid::from_byte_array([7u8; 32]), 0);
        let coinbase = tx_spending(vec![OutPoint::null()]);
        let b = block(1, vec![coinbase, tx_spending(vec![target])]);
        let heights = HashMap::from([(b.block_hash(), 50u64)]);
        let pending = HashMap::from([(target, 50u64)]); // already checked through block 50

        let key = [0u8; 8];
        let path = std::env::temp_dir().join(format!("btcdb-test-blk-{}-checked.dat", std::process::id()));
        std::fs::write(&path, block_file(&[&b], &key)).unwrap();
        let result = scan_block_file(&path, &key, &heights, &HashSet::new(), &pending).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(result.hits.is_empty());
    }
}
