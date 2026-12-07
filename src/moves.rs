//! `btcdb coinbase moves`: which recently spent coinbase outputs moved again?
//!
//! A coinbase output can only be spent once, so a "second move" is a spend of one of the
//! outputs created by the transaction that spent it. This is a one-off report: it reads the
//! first spends already recorded in `coinbase_outputs`, fetches those spending transactions,
//! scans the blocks since for spends of their outputs, and prints a summary. Nothing is stored.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bitcoin::block::Header;
use bitcoin::{Block, BlockHash, OutPoint, Transaction, Txid};
use bitcoincore_rpc::RpcApi;

use crate::coinbase::{
    new_rpc_client, read_xor_key, scan_blocks, unxor, Hit, MAINNET_MAGIC, SCAN_BATCH,
};
use crate::modes::Mode;

type BoxErr = Box<dyn std::error::Error>;

/// A transaction that spent coinbase outputs inside the report window.
struct Spend {
    txid: Txid,
    height: u64,
    time: i64,
    coinbase_inputs: u32,
    value: u64,
    min_mined: u64,
    max_mined: u64,
    n_in: usize,
    n_out: usize,
}

/// A later spend of one of a `Spend`'s outputs.
struct Again {
    vout: u32,
    time: i64,
    txid: Txid,
    n_in: usize,
    n_out: usize,
}

/// Fetch the transactions in `wanted` (block height -> txids) using one thread per client.
fn fetch_txs(
    clients: &[bitcoincore_rpc::Client],
    wanted: &HashMap<u64, HashSet<Txid>>,
) -> Result<HashMap<Txid, Transaction>, String> {
    let heights: Vec<u64> = wanted.keys().copied().collect();
    let next = AtomicUsize::new(0);
    let outcomes: Vec<Result<Vec<(Txid, Transaction)>, String>> = thread::scope(|scope| {
        let workers: Vec<_> = clients
            .iter()
            .map(|rpc| {
                let (heights, next) = (&heights, &next);
                scope.spawn(move || -> Result<Vec<(Txid, Transaction)>, String> {
                    let mut found = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&height) = heights.get(i) else { break };
                        let hash = rpc.get_block_hash(height).map_err(|e| e.to_string())?;
                        let block = rpc.get_block(&hash).map_err(|e| e.to_string())?;
                        for tx in block.txdata {
                            let txid = tx.compute_txid();
                            if wanted[&height].contains(&txid) {
                                found.push((txid, tx));
                            }
                        }
                    }
                    Ok(found)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap_or_else(|_| Err("fetch worker panicked".to_string())))
            .collect()
    });

    let mut all = HashMap::new();
    for outcome in outcomes {
        all.extend(outcome?);
    }
    let expected: usize = wanted.values().map(|set| set.len()).sum();
    if all.len() != expected {
        return Err(format!("found {} of {expected} transactions in their blocks", all.len()));
    }
    Ok(all)
}

pub async fn run(
    mode: &Mode,
    days: u64,
    workers: usize,
    limit: usize,
    blocks_dir: Option<PathBuf>,
) -> Result<(), BoxErr> {
    let rpc = &mode.rpc.rpc;
    let client = &mode.store.client;
    let started = Instant::now();

    let tip = rpc.get_block_count()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let cutoff = now - days as i64 * 86_400;

    // 1. coinbase outputs first spent inside the window, grouped by spending transaction
    let rows = client
        .query(
            "SELECT height, value, spent_height, spent_time, spending_txid
             FROM public.coinbase_outputs
             WHERE spent_height IS NOT NULL AND spent_time >= $1
             ORDER BY spent_height, spending_txid",
            &[&cutoff],
        )
        .await?;
    let mut spends: BTreeMap<(u64, String), Spend> = BTreeMap::new();
    for row in &rows {
        let mined = row.get::<_, i64>(0) as u64;
        let value = row.get::<_, i64>(1) as u64;
        let height = row.get::<_, i64>(2) as u64;
        let time = row.get::<_, i64>(3);
        let txid_text: String = row.get(4);
        let entry = spends.entry((height, txid_text.clone())).or_insert_with(|| Spend {
            txid: txid_text.parse().expect("stored txid is valid"),
            height,
            time,
            coinbase_inputs: 0,
            value: 0,
            min_mined: u64::MAX,
            max_mined: 0,
            n_in: 0,
            n_out: 0,
        });
        entry.coinbase_inputs += 1;
        entry.value += value;
        entry.min_mined = entry.min_mined.min(mined);
        entry.max_mined = entry.max_mined.max(mined);
    }
    let mut spends: Vec<Spend> = spends.into_values().collect();

    let scanned = client
        .query_one(
            "SELECT COALESCE(MIN(spend_checked_height) FILTER (WHERE spent_height IS NULL AND NOT unspendable), 0)
             FROM public.coinbase_outputs",
            &[],
        )
        .await?
        .get::<_, i64>(0) as u64;
    println!("blockchain height {tip}; coinbase spends are recorded through block {scanned}");
    if scanned + 6 < tip {
        println!(
            "note: spends after block {scanned} are not recorded yet; run `btcdb -u` and `btcdb coinbase scan` to include them"
        );
    }
    if spends.is_empty() {
        println!("no coinbase outputs were first spent in the last {days} days");
        return Ok(());
    }
    println!(
        "{} coinbase outputs first spent in the last {days} days, in {} transactions",
        spends.iter().map(|s| s.coinbase_inputs as usize).sum::<usize>(),
        spends.len()
    );

    let clients = (0..workers.max(1))
        .map(|_| new_rpc_client())
        .collect::<Result<Vec<_>, _>>()?;
    let again = match blocks_dir {
        Some(dir) => find_again_in_files(&clients, &dir, &mut spends, tip, started)?,
        None => find_again_over_rpc(&clients, &mut spends, tip, started)?,
    };

    println!();
    print!("{}", render(&spends, &again, now, days, limit));
    Ok(())
}

/// Slow path: fetch every block over RPC.
fn find_again_over_rpc(
    clients: &[bitcoincore_rpc::Client],
    spends: &mut [Spend],
    tip: u64,
    started: Instant,
) -> Result<HashMap<Txid, Vec<Again>>, BoxErr> {
    // fetch the spending transactions and note the outputs they created
    let mut wanted: HashMap<u64, HashSet<Txid>> = HashMap::new();
    for spend in spends.iter() {
        wanted.entry(spend.height).or_default().insert(spend.txid);
    }
    let fetched = fetch_txs(clients, &wanted)?;

    // outputs of those transactions, to be watched; same-block spends count (checked = height - 1)
    let mut pending: HashMap<OutPoint, u64> = HashMap::new();
    for spend in spends.iter_mut() {
        let tx = &fetched[&spend.txid];
        spend.n_in = tx.input.len();
        spend.n_out = tx.output.len();
        for (vout, output) in tx.output.iter().enumerate() {
            if !output.script_pubkey.is_op_return() {
                pending.insert(OutPoint::new(spend.txid, vout as u32), spend.height - 1);
            }
        }
    }

    // scan the blocks since the earliest spend for spends of those outputs
    let first_height = spends.iter().map(|s| s.height).min().expect("spends is not empty");
    println!(
        "scanning blocks {first_height}..={tip} over RPC for spends of {} outputs ({} workers)",
        pending.len(),
        clients.len()
    );
    let heights: Vec<u64> = (first_height..=tip).collect();
    let no_inputs = HashMap::new();
    let mut hits: Vec<Hit> = Vec::new();
    for chunk in heights.chunks(SCAN_BATCH as usize) {
        hits.extend(scan_blocks(clients, chunk, &pending, &no_inputs)?.hits);
        println!(
            "  scanned through block {} [{:.0}s elapsed]",
            chunk[chunk.len() - 1],
            started.elapsed().as_secs_f64()
        );
    }

    // fetch the second-move transactions, to see their shape
    let mut wanted2: HashMap<u64, HashSet<Txid>> = HashMap::new();
    for (_, height, _, txid) in &hits {
        wanted2.entry(*height).or_default().insert(*txid);
    }
    let second = fetch_txs(clients, &wanted2)?;
    let mut again: HashMap<Txid, Vec<Again>> = HashMap::new();
    for (outpoint, _height, time, txid) in &hits {
        let tx = &second[txid];
        again.entry(outpoint.txid).or_default().push(Again {
            vout: outpoint.vout,
            time: *time,
            txid: *txid,
            n_in: tx.input.len(),
            n_out: tx.output.len(),
        });
    }
    Ok(again)
}

/// What one block file contributed to the report.
#[derive(Default)]
struct RangeScan {
    /// heights of the in-range blocks found in the file
    seen: Vec<u64>,
    /// shape (inputs, outputs) of the first-spend transactions found
    shapes: HashMap<Txid, (usize, usize)>,
    /// spends of outputs of the first-spend transactions
    children: Vec<(OutPoint, i64, Txid, usize, usize)>,
}

/// Scan one block file. Any input spending an output of a first-spend transaction is a second
/// move, so matching on the parent txid alone needs no knowledge of its outputs up front.
fn scan_range_file(
    path: &Path,
    key: &[u8; 8],
    heights: &HashMap<BlockHash, u64>,
    spend_txids: &HashSet<Txid>,
    shape_heights: &HashSet<u64>,
) -> Result<RangeScan, String> {
    let name = path.display();
    let buf = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
    let mut out = RangeScan::default();

    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let frame = unxor(&buf, pos, 8, key);
        if frame[..4] != MAINNET_MAGIC[..] {
            break; // zero padding after the last block
        }
        let size = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize;
        let start = pos + 8;
        if size < 80 || start + size > buf.len() {
            return Err(format!("{name}: truncated block record at offset {pos}"));
        }
        pos = start + size;

        let header: Header = bitcoin::consensus::deserialize(&unxor(&buf, start, 80, key))
            .map_err(|e| format!("{name}: bad block header at offset {start}: {e}"))?;
        let Some(&height) = heights.get(&header.block_hash()) else { continue };
        out.seen.push(height);

        let block: Block = bitcoin::consensus::deserialize(&unxor(&buf, start, size, key))
            .map_err(|e| format!("{name}: bad block at height {height}: {e}"))?;
        let time = block.header.time as i64;
        let want_shapes = shape_heights.contains(&height);
        for tx in &block.txdata {
            if want_shapes {
                let txid = tx.compute_txid();
                if spend_txids.contains(&txid) {
                    out.shapes.insert(txid, (tx.input.len(), tx.output.len()));
                }
            }
            let mut spender: Option<Txid> = None;
            for input in &tx.input {
                if spend_txids.contains(&input.previous_output.txid) {
                    let txid = *spender.get_or_insert_with(|| tx.compute_txid());
                    out.children.push((
                        input.previous_output,
                        time,
                        txid,
                        tx.input.len(),
                        tx.output.len(),
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// Fast path: read the newest block files, newest first, until every block since the earliest
/// first spend has been seen. The blocks of the last weeks sit in the last few files.
fn find_again_in_files(
    clients: &[bitcoincore_rpc::Client],
    blocks_dir: &Path,
    spends: &mut [Spend],
    tip: u64,
    started: Instant,
) -> Result<HashMap<Txid, Vec<Again>>, BoxErr> {
    let first_height = spends.iter().map(|s| s.height).min().expect("spends is not empty");
    let expected = (tip - first_height + 1) as usize;

    // main-chain hashes of the blocks in range
    let heights_list: Vec<u64> = (first_height..=tip).collect();
    let next_height = AtomicUsize::new(0);
    let hashed: Vec<Result<Vec<(BlockHash, u64)>, String>> = thread::scope(|scope| {
        let workers: Vec<_> = clients
            .iter()
            .map(|rpc| {
                let (heights_list, next_height) = (&heights_list, &next_height);
                scope.spawn(move || -> Result<Vec<(BlockHash, u64)>, String> {
                    let mut found = Vec::new();
                    loop {
                        let i = next_height.fetch_add(1, Ordering::Relaxed);
                        let Some(&height) = heights_list.get(i) else { break };
                        let hash = rpc.get_block_hash(height).map_err(|e| e.to_string())?;
                        found.push((hash, height));
                    }
                    Ok(found)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap_or_else(|_| Err("hash worker panicked".to_string())))
            .collect()
    });
    let mut heights: HashMap<BlockHash, u64> = HashMap::with_capacity(expected);
    for part in hashed {
        heights.extend(part?);
    }

    let spend_txids: HashSet<Txid> = spends.iter().map(|s| s.txid).collect();
    let shape_heights: HashSet<u64> = spends.iter().map(|s| s.height).collect();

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
    files.reverse(); // newest first
    if files.is_empty() {
        return Err(format!("no blk*.dat files found in {}", blocks_dir.display()).into());
    }
    println!(
        "reading block files from {} (newest first) for blocks {first_height}..={tip} ({} workers)",
        blocks_dir.display(),
        clients.len()
    );

    let next_file = AtomicUsize::new(0);
    let files_read = AtomicUsize::new(0);
    let seen: Mutex<HashSet<u64>> = Mutex::new(HashSet::with_capacity(expected));
    let outcomes: Vec<Result<Vec<RangeScan>, String>> = thread::scope(|scope| {
        let workers: Vec<_> = (0..clients.len())
            .map(|_| {
                let (files, key, heights) = (&files, &key, &heights);
                let (spend_txids, shape_heights) = (&spend_txids, &shape_heights);
                let (next_file, files_read, seen) = (&next_file, &files_read, &seen);
                scope.spawn(move || -> Result<Vec<RangeScan>, String> {
                    let mut results = Vec::new();
                    loop {
                        if seen.lock().expect("lock").len() >= expected {
                            break; // every block in range has been found
                        }
                        let i = next_file.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = files.get(i) else { break };
                        let part = scan_range_file(path, key, heights, spend_txids, shape_heights)?;
                        seen.lock().expect("lock").extend(part.seen.iter().copied());
                        files_read.fetch_add(1, Ordering::Relaxed);
                        results.push(part);
                    }
                    Ok(results)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap_or_else(|_| Err("scan worker panicked".to_string())))
            .collect()
    });

    let mut shapes: HashMap<Txid, (usize, usize)> = HashMap::new();
    let mut again: HashMap<Txid, Vec<Again>> = HashMap::new();
    for outcome in outcomes {
        for part in outcome? {
            shapes.extend(part.shapes);
            for (outpoint, time, txid, n_in, n_out) in part.children {
                again.entry(outpoint.txid).or_default().push(Again {
                    vout: outpoint.vout,
                    time,
                    txid,
                    n_in,
                    n_out,
                });
            }
        }
    }
    let found = seen.lock().expect("lock").len();
    if found != expected {
        return Err(format!(
            "found {found} of {expected} blocks in the block files; try --rpc, or run again once the node has flushed its latest blocks"
        )
        .into());
    }
    for spend in spends.iter_mut() {
        let &(n_in, n_out) = shapes
            .get(&spend.txid)
            .ok_or_else(|| format!("spending transaction {} not found in block {}", spend.txid, spend.height))?;
        spend.n_in = n_in;
        spend.n_out = n_out;
    }
    println!(
        "read {} block files in {:.0}s",
        files_read.load(Ordering::Relaxed),
        started.elapsed().as_secs_f64()
    );
    Ok(again)
}

fn btc(sats: u64) -> String {
    let text = format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000);
    let trimmed = text.trim_end_matches('0');
    if trimmed.ends_with('.') { format!("{trimmed}0") } else { trimmed.to_string() }
}

/// "2026-12-03 14:02 UTC" for a Unix time.
fn utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // civil-from-days (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", rem / 3_600, rem % 3_600 / 60)
}

/// "42m", "3h05m" or "2d 4h".
fn span(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h{:02}m", secs / 3_600, secs % 3_600 / 60)
    } else {
        format!("{}d {}h", secs / 86_400, secs % 86_400 / 3_600)
    }
}

/// Percentage of `part` in `whole`, as text.
fn pct(part: usize, whole: usize) -> String {
    if whole == 0 { "-".to_string() } else { format!("{:.0}%", part as f64 * 100.0 / whole as f64) }
}

/// The report. `again` maps a spending transaction to later spends of its outputs.
fn render(
    spends: &[Spend],
    again: &HashMap<Txid, Vec<Again>>,
    now: i64,
    days: u64,
    limit: usize,
) -> String {
    let mut out = String::new();
    let total_value: u64 = spends.iter().map(|s| s.value).sum();
    let moved: Vec<&Spend> = spends.iter().filter(|s| again.contains_key(&s.txid)).collect();
    let moved_value: u64 = moved.iter().map(|s| s.value).sum();

    out += &format!("Coinbase outputs first spent in the last {days} days\n");
    out += &format!(
        "  {} spending transactions carrying {} BTC of coinbase rewards\n",
        spends.len(),
        btc(total_value)
    );
    out += &format!(
        "  moved again: {} transactions ({}), {} BTC\n",
        moved.len(),
        pct(moved.len(), spends.len()),
        btc(moved_value)
    );
    out += &format!(
        "  all outputs still unspent: {} transactions ({})\n",
        spends.len() - moved.len(),
        pct(spends.len() - moved.len(), spends.len())
    );

    // how quickly the first child output moved
    let delay_of = |s: &Spend| again[&s.txid].iter().map(|a| a.time).min().unwrap_or(s.time) - s.time;
    let within = |limit_secs: i64| moved.iter().filter(|s| delay_of(s) <= limit_secs).count();
    out += "\nTime from first spend to second move (of those that moved again)\n";
    out += &format!(
        "  within 1 hour: {}   within 24 hours: {}   within 7 days: {}   longer: {}\n",
        within(3_600),
        within(86_400),
        within(7 * 86_400),
        moved.len() - within(7 * 86_400)
    );

    // recent first spends have had less time to move again
    out += "\nMoved again, by how long ago the coinbase output was first spent\n";
    let buckets: [(&str, i64, i64); 3] = [
        ("under 1 day", 0, 86_400),
        ("1 to 7 days", 86_400, 7 * 86_400),
        ("over 7 days", 7 * 86_400, i64::MAX),
    ];
    for (label, low, high) in buckets {
        let total = spends.iter().filter(|s| (low..high).contains(&(now - s.time))).count();
        let again_count = spends
            .iter()
            .filter(|s| (low..high).contains(&(now - s.time)) && again.contains_key(&s.txid))
            .count();
        out += &format!(
            "  first spent {label:<12} {again_count:>5} of {total:>5} ({})\n",
            pct(again_count, total)
        );
    }

    // the individual cases, fastest second move first
    let mut listed = moved.clone();
    listed.sort_by_key(|s| delay_of(s));
    out += &format!(
        "\nTransactions that moved again, fastest first (showing {} of {})\n",
        limit.min(listed.len()),
        listed.len()
    );
    for (i, spend) in listed.iter().take(limit).enumerate() {
        let mut moves = again[&spend.txid].iter().collect::<Vec<_>>();
        moves.sort_by_key(|a| (a.time, a.vout));
        out += &format!(
            "\n{:>3}. first spent {} - {} coinbase output{} ({} BTC, mined in blocks {}-{}); tx {} in -> {} out\n     {}\n",
            i + 1,
            utc(spend.time),
            spend.coinbase_inputs,
            if spend.coinbase_inputs == 1 { "" } else { "s" },
            btc(spend.value),
            spend.min_mined,
            spend.max_mined,
            spend.n_in,
            spend.n_out,
            spend.txid
        );
        for a in moves {
            out += &format!(
                "     output {} moved {} ({} later) by tx {} in -> {} out\n       {}\n",
                a.vout,
                utc(a.time),
                span(a.time - spend.time),
                a.n_in,
                a.n_out,
                a.txid
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn spend(byte: u8, time: i64, coinbase_inputs: u32, value: u64) -> Spend {
        Spend {
            txid: txid(byte),
            height: 1000 + byte as u64,
            time,
            coinbase_inputs,
            value,
            min_mined: 100,
            max_mined: 200,
            n_in: 3,
            n_out: 2,
        }
    }

    fn plain_tx(inputs: Vec<OutPoint>, outputs: usize) -> Transaction {
        use bitcoin::absolute::LockTime;
        use bitcoin::{transaction, Amount, ScriptBuf, Sequence, TxIn, TxOut, Witness};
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
            output: (0..outputs)
                .map(|_| TxOut { value: Amount::from_sat(1), script_pubkey: ScriptBuf::new() })
                .collect(),
        }
    }

    fn make_block(nonce: u32, txdata: Vec<Transaction>) -> Block {
        use bitcoin::block::Version;
        use bitcoin::{CompactTarget, TxMerkleNode};
        Block {
            header: Header {
                version: Version::ONE,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: 1_700_000_000 + nonce,
                bits: CompactTarget::from_consensus(0x1d00ffff),
                nonce,
            },
            txdata,
        }
    }

    #[test]
    fn range_file_finds_second_moves_and_shapes() {
        let coinbase_out = OutPoint::new(Txid::from_byte_array([5u8; 32]), 0);
        let coinbase = plain_tx(vec![OutPoint::null()], 1);
        let first = plain_tx(vec![coinbase_out], 2); // spends a coinbase output
        let first_id = first.compute_txid();
        let second = plain_tx(vec![OutPoint::new(first_id, 1)], 3); // moves its output 1
        let unrelated = plain_tx(vec![OutPoint::new(Txid::from_byte_array([8u8; 32]), 0)], 1);

        let block_a = make_block(1, vec![coinbase.clone(), first.clone()]);
        let block_b = make_block(2, vec![coinbase.clone(), unrelated, second.clone()]);
        let stale = make_block(3, vec![coinbase, plain_tx(vec![OutPoint::new(first_id, 0)], 1)]);

        let heights = HashMap::from([(block_a.block_hash(), 100u64), (block_b.block_hash(), 101u64)]);
        let spend_txids = HashSet::from([first_id]);
        let shape_heights = HashSet::from([100u64]);

        for key in [[0u8; 8], [9, 8, 7, 6, 5, 4, 3, 2]] {
            let mut bytes = Vec::new();
            for b in [&stale, &block_a, &block_b] {
                let raw = bitcoin::consensus::serialize(b);
                bytes.extend_from_slice(&MAINNET_MAGIC);
                bytes.extend_from_slice(&(raw.len() as u32).to_le_bytes());
                bytes.extend_from_slice(&raw);
            }
            bytes.extend_from_slice(&[0u8; 24]);
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte ^= key[i % 8];
            }
            let path = std::env::temp_dir()
                .join(format!("btcdb-test-moves-{}-{}.dat", std::process::id(), key[0]));
            std::fs::write(&path, &bytes).unwrap();
            let scan = scan_range_file(&path, &key, &heights, &spend_txids, &shape_heights).unwrap();
            std::fs::remove_file(&path).unwrap();

            let mut seen = scan.seen.clone();
            seen.sort();
            assert_eq!(seen, vec![100, 101]); // the stale fork block is ignored
            assert_eq!(scan.shapes.get(&first_id), Some(&(1, 2)));
            assert_eq!(scan.children.len(), 1);
            let (outpoint, _time, txid, n_in, n_out) = &scan.children[0];
            assert_eq!(*outpoint, OutPoint::new(first_id, 1));
            assert_eq!(*txid, second.compute_txid());
            assert_eq!((*n_in, *n_out), (1, 3));
        }
    }

    #[test]
    fn utc_formats_known_times() {
        assert_eq!(utc(1_231_006_505), "2009-01-03 18:15 UTC"); // genesis block
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(1_709_164_800), "2024-02-29 00:00 UTC"); // leap day
    }

    #[test]
    fn span_and_btc_format() {
        assert_eq!(span(59), "0m");
        assert_eq!(span(4_080), "1h08m");
        assert_eq!(span(2 * 86_400 + 4 * 3_600 + 30), "2d 4h");
        assert_eq!(btc(5_000_000_000), "50.0");
        assert_eq!(btc(12_345_678), "0.12345678");
        assert_eq!(btc(150_000_000_000), "1500.0");
    }

    #[test]
    fn report_counts_moved_and_unspent() {
        let now = 10_000_000;
        // a: spent 2h ago and its output moved again 1h later
        // b: spent 3 days ago and untouched
        // c: spent 10 days ago and moved again 5 days after
        let spends = vec![
            spend(1, now - 7_200, 2, 100_000_000),
            spend(2, now - 3 * 86_400, 1, 5_000_000_000),
            spend(3, now - 10 * 86_400, 1, 5_000_000_000),
        ];
        let mut again = HashMap::new();
        again.insert(
            txid(1),
            vec![Again { vout: 0, time: now - 3_600, txid: txid(11), n_in: 1, n_out: 2 }],
        );
        again.insert(
            txid(3),
            vec![Again { vout: 1, time: now - 5 * 86_400, txid: txid(13), n_in: 1, n_out: 1 }],
        );

        let report = render(&spends, &again, now, 30, 10);
        assert!(report.contains("3 spending transactions carrying 101.0 BTC"), "{report}");
        assert!(report.contains("moved again: 2 transactions (67%), 51.0 BTC"), "{report}");
        assert!(report.contains("all outputs still unspent: 1 transactions (33%)"), "{report}");
        assert!(report.contains("within 1 hour: 1   within 24 hours: 1   within 7 days: 2   longer: 0"), "{report}");
        assert!(report.contains("first spent under 1 day"), "{report}");
        assert!(report.contains("1 of     1 (100%)"), "{report}");
        assert!(report.contains("(showing 2 of 2)"), "{report}");
        // fastest second move (1 hour) is listed first
        let first = report.find("2 coinbase outputs").unwrap();
        let second = report.find("1 coinbase output (50.0 BTC").unwrap();
        assert!(first < second, "{report}");
        assert!(report.contains("(1h00m later)"), "{report}");
    }

    #[test]
    fn limit_caps_the_listing() {
        let now = 10_000_000;
        let spends = vec![spend(1, now - 7_200, 1, 1), spend(2, now - 7_200, 1, 1)];
        let mut again = HashMap::new();
        for b in [1u8, 2] {
            again.insert(
                txid(b),
                vec![Again { vout: 0, time: now - 3_600, txid: txid(b + 10), n_in: 1, n_out: 1 }],
            );
        }
        let report = render(&spends, &again, now, 30, 1);
        assert!(report.contains("(showing 1 of 2)"));
        assert_eq!(report.matches("first spent 1970").count(), 1);
    }
}
