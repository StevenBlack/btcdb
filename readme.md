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
$ btcdb -h

Defines our command line flags and options

Usage: btcdb [OPTIONS] [COMMAND]

Commands:
  config    show, test or edit the btcdb configuration (default: show)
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
$  btcdb coinbase -h
track the block reward (coinbase) outputs of the blockchain

Usage: btcdb coinbase <COMMAND>

Commands:
  status  show how far the coinbase tables have been ingested and scanned
  ingest  record the coinbase outputs of every block up to a height (N)
  moves   report which recently spent coinbase outputs moved again (nothing is stored)
  scan    find the first spend of every tracked, still-unspent coinbase output
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
```

```
btcdb coinbase status                                   # N, output counts, scan position
btcdb coinbase ingest --through 210000                  # raise N (default 15000)
btcdb coinbase scan                                     # find first spends
btcdb coinbase moves --days 30                          # which recent first spends moved again?
```

* `ingest --through` is an absolute height. N is the highest height already stored, so raise it
  whenever you like; the next `scan` catches up only the new outputs.
* `scan` reads the node's `blk*.dat` files directly (handles `xor.dat` obfuscation), with
  `--workers` parallel readers. The directory is `blocks_dir` in the config file; override it with
  `--blocks-dir`, or use `--rpc` to fetch blocks over RPC instead (slow; also `--confirmations`).
  It uses `blockstats` for the main chain and skips blocks with no inputs. It records nothing
  unless every main-chain block in range was found.
* Run `btcdb -u` first so `blockstats` reaches the tip; the scan stops at its last block.
* `moves` is a one-off report (nothing is stored): it takes coinbase outputs first spent in the last
  `--days`, follows the outputs of those spending transactions to the tip, and lists which moved
  again and how fast. A second move is a clue, not proof: it may be a sale, or a hop between
  wallets. Run `scan` first so the first spends are up to date. Like `scan` it reads the newest
  block files (newest first, stopping once the range is covered); `--rpc` fetches over RPC (slow).
* The genesis output is not tracked (it is unspendable).

Tables (see `setup.sql`): `coinbase_outputs` (mined and spent columns per output) and the view
`coinbase_output_ages` (adds age at first spend).

#### Coinbase UTXO spend exaples

#### Prelude
```
$ btcdb -u # update the blockstats table
$ btcdb coinbase scan # update the coinbase_outputs table
```
**Oldest coinbase outputs that have ever moved**

Then in your PostgreSQL client:

```sql
-- the oldest coinbase outputs that have ever moved
select * from coinbase_output_ages
where spent_height is not null
order by age_days_at_spend desc limit 10;
```
```
+----------------------------------------------------------------+----+------+---------------------------------+----------+-----------+------------+---------------------------------+----------------------------------------------------------------+---------------------+
|txid                                                            |vout|height|mined_at                         |value     |script_type|spent_height|spent_at                         |spending_txid                                                   |age_days_at_spend    |
+----------------------------------------------------------------+----+------+---------------------------------+----------+-----------+------------+---------------------------------+----------------------------------------------------------------+---------------------+
|445faa5b0f9b7ace9a0f12919557aee1a1e047a9b49a6b59140b7b8930b3b3a9|0   |28704 |2009-12-04 05:53:45.000000 +00:00|5000000000|p2pk       |978690      |2026-12-04 01:55:27.000000 +00:00|e1122274772b824612f26dc05519b61b2eed4b7cb018de3ac98487731d522d79|6208.8345138888888889|
|1776868ec4168166b0d23b6e2fb55dfabbb32ec80768381082467529cb2062ac|0   |29790 |2009-12-15 06:46:12.000000 +00:00|5000000000|p2pk       |979009      |2026-12-06 12:24:17.000000 +00:00|0bfd23720f8b81d52e3dc5bad3af364837d44f9b883d4ef4213cc51dd71fe12a|6200.2347800925925926|
|73f0e230413a5cb62d9155b92beaf49f24f3e68b22e07f7c889be6dcf7732403|0   |29893 |2009-12-16 05:29:32.000000 +00:00|5000000000|p2pk       |979065      |2026-12-06 20:57:42.000000 +00:00|bbcd3c2e18d5378b5e62114f61f520725440cc37b49c57bcf8aff64a7d0f3572|6199.6445601851851852|
|570d85b80a846792ef7058fb80eaf6727e631d15821d6b3052cf98147d46660e|0   |29965 |2009-12-16 19:07:35.000000 +00:00|5000000000|p2pk       |979075      |2026-12-06 23:07:12.000000 +00:00|b957e4de4901bb033e7b404e0cfa9bc01f0b893784756898488fe13374045023|6199.166400462962963 |
|940fc5e5e7971310639792c21dfb607ce09bd2dbc7eb34a09735c4662e032e1d|0   |29930 |2009-12-16 13:28:41.000000 +00:00|5000000000|p2pk       |978990      |2026-12-06 08:21:10.000000 +00:00|896a42d9c0e8f0cbbe135ced4faa9a7c9ae70975d21775a5943bf4791fc1846b|6198.7864467592592593|
|bdf35334f9457d08c7f52a3f949f38334ba2baaa38fa931424810641ec58dca9|0   |29817 |2009-12-15 12:49:20.000000 +00:00|5000000000|p2pk       |978844      |2026-12-05 06:40:48.000000 +00:00|633fecf494a6bc07bb7660b3098c2ca631691d688c9f8ee0585b662cf10ddb3f|6198.7440740740740741|
|2fb44743263335951d65e203c04b6a3281eeaec96fd0962db4d5244e5faa6954|0   |29778 |2009-12-15 04:55:39.000000 +00:00|5000000000|p2pk       |978713      |2026-12-04 05:52:43.000000 +00:00|9ca75257aab5312b9b38117c3870c2da6b4cb73ae738a3e56ca07bf19cd08cb6|6198.0396296296296296|
|9b6b21bba9dc1504e1a5567838eeceed755cb505a541241946008dcc0f79186e|0   |30169 |2009-12-17 23:58:14.000000 +00:00|5000000000|p2pk       |979072      |2026-12-06 22:48:31.000000 +00:00|efabbe7eb604a7b7510962be7f18f525b8674aa27609684165e74b533e5deabd|6197.9515856481481481|
|a056d1e4565dda2dc433622b957cb632f0e170d38ecbac8e0f09028260071632|0   |29822 |2009-12-15 14:39:38.000000 +00:00|5000000000|p2pk       |978752      |2026-12-04 13:06:17.000000 +00:00|cb7f290a927a9bb06a4f1d0db934197d5e01038d0d5c90c6a123a839c0d39d28|6197.9351736111111111|
|1625fdaa2b43b70e9030a55fac164e9927ed1f3b902f14f67012dda307d20a04|0   |30199 |2009-12-18 03:59:47.000000 +00:00|5000000000|p2pk       |979071      |2026-12-06 22:36:58.000000 +00:00|31e71fe9a11f097f31b3b2f624732b05008fcbed2315bf8f313108679aed018d|6197.7758217592592593|
+----------------------------------------------------------------+----+------+---------------------------------+----------+-----------+------------+---------------------------------+----------------------------------------------------------------+---------------------+
```
**First-year block rewards spent in the past 2 years**

```sql
-- First-year block rewards spent in the past year
select spent_at::date as spend_date,
    count(*) as count,
       sum(value)/10^8 as value,
       min(height) as minheight,
       max(height) as maxheight,
       min(mined_at)::date as min_mined,
       max(mined_at)::date as max_mined
from coinbase_output_ages
where age_days_at_spend is not null
  and height <= 210000 /4
  and spent_at::date > now()::date -(365 * 2)
group by 1
order by 1 desc
```
```
+----------+-----+-----+---------+---------+----------+----------+
|spend_date|count|value|minheight|maxheight|min_mined |max_mined |
+----------+-----+-----+---------+---------+----------+----------+
|2026-12-07|70   |3500 |29961    |33915    |2009-12-16|2010-01-09|
|2026-12-06|85   |4250 |29790    |33924    |2009-12-15|2010-01-09|
|2026-12-05|90   |4500 |29817    |33929    |2009-12-15|2010-01-09|
|2026-12-04|100  |5000 |28704    |33945    |2009-12-04|2010-01-10|
|2026-12-03|27   |1350 |29989    |33935    |2009-12-16|2010-01-10|
|2026-09-05|12   |600  |43361    |43928    |2010-03-02|2010-03-05|
|2025-12-02|1    |50   |45711    |45711    |2010-03-18|2010-03-18|
|2025-07-31|1    |50   |51604    |51604    |2010-04-18|2010-04-18|
+----------+-----+-----+---------+---------+----------+----------+

Updated December 8, 2026 11:20 AM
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
+----+-----+
|year|count|
+----+-----+
|2026|48959|
|2025|53082|
|2024|53473|
|2023|53999|
|2022|53188|
|2021|52686|
|2020|53222|
|2019|54232|
|2018|54498|
|2017|55928|
|2016|54851|
|2015|54321|
|2014|58865|
|2013|63433|
|2012|54526|
|2011|59627|
|2010|67920|
|2009|32490|
+----+-----+
```
So this aggregate query over the whole `blockstats` table happens in subsecond time.

### See 
* [Bitcoin Core RPC documentation](https://developer.bitcoin.org/reference/rpc/index.html)
* [Storing and Querying Bitcoin Blockchain Using SQL Databases](https://files.eric.ed.gov/fulltext/EJ1219543.pdf)
