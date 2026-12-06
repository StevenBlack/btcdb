# 🧰 btcdb

This repository is a syncronizing bridge between a local Bitcoin blockchain, and a PostgreSQL 
data store.

## Motivation

A Bitcoin blockhain is a [LevelDB](https://en.wikipedia.org/wiki/LevelDB) database wich offers 
very limited querying capability. [Bitcoin Core](https://bitcoin.org/en/bitcoin-core/) maintains 
the local blockchain, and provides an [extensive API named BitcoinRPC](https://developer.bitcoin.org/reference/rpc/), 
but offers no way to query and aggregate the blockchain directly.

I really want a way to explore the Bitcoin blockchain as a SQL database. PostgreSQL is used here 
because I use it all the time, it's awesome, and it's free.

## Current Capabilities

Get help with by using the `-h` or `--help` flag.

**Take note**: You'll need a copy of Bitcoin Core running and addressable, and Rust 1.100 or newer
(edition 2024). Create the tables with `psql -d bitcoin -f setup.sql`.

```
Usage: btcdb [OPTIONS] [COMMAND]

Commands:
  config    show, test or edit the btcdb configuration
  coinbase  track the block reward (coinbase) outputs of the blockchain
  help      Print this message or the help of the given subcommand(s)

Options:
  -r, --raise <RAISE>  raise the datastore height by an arbitrary nummber of blocks
  -s, --status         display the status of the datastore and the local blockchain
  -u, --update         update the local datastore level with the local Bitcoin blockchain
  -h, --help           Print help
  -V, --version        Print version
```

Presently this repo offers:

* Configuring the Bitcoin blockchain data source, and the PostgreSQL database data store.
* Bridging between the Bitcoin blockchain and a PostgreSQL database of block header data.
* Insight into the coinbase reward outputs of the blockchain: when these rewards were paid out, and when they were spent.

### Configuration

Use the `btcdb config` command to show and configure the Bitcoin blockchain data source, and the PostgreSQL database data store.

On first run btcdb writes a commented `config.toml` (mode 0600) with `[sql]`, `[rpc]` and
`[coinbase]` sections, then asks you to set your credentials.

```
btcdb config         # same as `config show`: display the configuration in effect
btcdb config test    # check the database, Bitcoin RPC and blocks directory
btcdb config edit    # open the config file in $EDITOR (falls back to $VISUAL, then vi)
```

The file lives in the platform's local config directory, for example
`~/Library/Application Support/btcdb/config.toml` on macOS. `blocks_dir` defaults to Bitcoin
Core's usual location for your OS. Settings you omit fall back to their defaults.

You can get configuration help with `btcdb config -h` or `$ btcdb config --help`.

```
$ btcdb config -h

show, test or edit the btcdb configuration (default: show)

Usage: btcdb config [COMMAND]

Commands:
  show  display the configuration in effect
  test  check that the database, Bitcoin RPC and blocks directory settings work
  edit  open the configuration file in $EDITOR
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
```


### Block header data in PostgreSQL

The mapping between the [getblockstats api endpoint](https://developer.bitcoin.org/reference/rpc/getblockstats.html)
and a PostgreSQL table named `blockstats` which contains a column for (almost) each field returned
by the `getblockstats` api call.
  * We can **raise** the PostgreSQL `blockstats` table by an arbitrary number of blocks:

        # raise the local PostgreSQL table by 100 blocks    
        $ btcdb -r 100

  * We can **update** the PostgreSQL `blockstats` to level with the height of the local blockchain
      
        # update the local PostgreSQL table to the tip of the local blockchain.  
        $ btcdb -u 


We can display the **status** of the local `blockstats` table and the local copy of the blockchain.

        # display the status of the PostgreSQL table to the tip of the local blockchain.  
        $ btcdb -s
        blockchain height: 844006
        store height: 844003
        store is 3 blocks behind the local blockchain

Presently calling `btcdb` without flags or options returns the status of the store and the
local blockchain.

        $ btcdb
        blockchain height: 844006
        store height: 844003
        store is 3 blocks behind the local blockchain 

### Coinbase output tracking

Tracks every block reward (coinbase) output from block 1 up to a height **N**, and records when
each was mined and when it was first spent. Use it to see when block rewards move.

Issue `btcdb coinbase -h` to get help.

```
$ btcdb coinbase -h

track the block reward (coinbase) outputs of the blockchain

Usage: btcdb coinbase <COMMAND>

Commands:
  status  show how far the coinbase tables have been ingested and scanned
  ingest  record the coinbase outputs of every block up to a height (N)
  scan    find the first spend of every tracked, still-unspent coinbase output
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
```

```
btcdb coinbase status                                   # N, output counts, scan position
btcdb coinbase ingest --through 210000                  # raise N (default 15000)
btcdb coinbase scan                                     # find first spends
```

* `ingest --through` is an absolute height. N is the highest height already stored, so raise it
  whenever you like; the next `scan` catches up only the new outputs.
* `scan` reads the node's `blk*.dat` files directly (handles `xor.dat` obfuscation), with
  `--workers` parallel readers. The directory is `blocks_dir` in the config file; override it with
  `--blocks-dir`, or use `--rpc` to fetch blocks over RPC instead (slow; also `--confirmations`).
  It uses `blockstats` for the main chain and skips blocks with no inputs. It records nothing
  unless every main-chain block in range was found.
* Run `btcdb -u` first so `blockstats` reaches the tip; the scan stops at its last block.
* The genesis output is not tracked (it is unspendable).

Tables (see `setup.sql`): `coinbase_outputs` (mined and spent columns per output) and the view
`coinbase_output_ages` (adds age at first spend).

```sql
-- the oldest coinbase outputs that have moved
select * from coinbase_output_ages
where spent_height is not null
order by age_days_at_spend desc limit 20;
```

----

## How fast is the block header bridge to PostgreSQL?

### Loading the `blockstats` table

TL;DR: the `blockstats` table updates at a rate of about 50 blocks per second on this hardware.

Let's try an test and see.  Let's add 1,000 blocks to the `blockstats` table.

**Hardware:**

OS: Fedora Linux 40  
Host: ThinkPad X1 Carbon Gen 11
CPU: 13th Gen Intel i7-1370P @ 5.20 GHz
Memory: 32 GiB

```
$ btcdb
blockchain height: 844175
store height: 843173
store is 1002 blocks behind the local blockchain


$ time btcdb -u

real    0m22.798s
user    0m0.308s
sys     0m0.361s
```

Which is about 50 blocks per second.

### Querying the `blockstats` table

How many records do we have?  Presently the `blockstats` table has no indexes.

```swl
> select max(height) from blockstats;
```
```
+--------+
| max    |
|--------|
| 844184 |
+--------+
SELECT 1
Time: 0.126s
```

How many blocks have been mined for each calendar year?

```sql
> select extract(year from to_timestamp(time)) as year,
 count(*)
 from blockstats
 group by 1
 order by 1 desc
 ```
```
+------+-------+
| year | count |
|------+-------|
| 2024 | 20363 |
| 2023 | 53999 |
| 2022 | 53188 |
| 2021 | 52690 |
| 2020 | 53227 |
| 2019 | 54232 |
| 2018 | 54491 |
| 2017 | 55931 |
| 2016 | 54854 |
| 2015 | 54308 |
| 2014 | 58862 |
| 2013 | 63439 |
| 2012 | 54540 |
| 2011 | 59615 |
| 2010 | 67928 |
| 2009 | 32518 |
+------+-------+
SELECT 16
Time: 0.628s
```
So this aggregate query over the whole `blockstats` table happens in subsecond time.

### See 
* [Bitcoin Core RPC documentation](https://developer.bitcoin.org/reference/rpc/index.html)
* [Storing and Querying Bitcoin Blockchain Using SQL Databases](https://files.eric.ed.gov/fulltext/EJ1219543.pdf)
