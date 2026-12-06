-- drop table blockstats;
create table if not exists public.blockstats
(
    height         bigint         not null,
    blockhash      text           not null,
    avgfee         bigint         not null,
    avgfeerate     bigint         not null,
    avgtxsize      bigint         not null,
    ins            bigint         not null,
    outs           bigint         not null,
    subsidy        float          not null,
    swtotal_size   bigint         not null,
    swtotal_weight bigint         not null,
    swtxs          bigint         not null,
    time           bigint         not null,
    total_out      bigint         not null,
    total_size     bigint         not null,
    total_weight   bigint         not null,
    totalfee       float          not null,
    txs            bigint         not null,
    utxo_increase  bigint         not null,
    utxo_size_inc  bigint         not null,
    maxfee         bigint         not null,
    maxfeerate     bigint         not null,
    maxtxsize      bigint         not null,
    medianfee      bigint         not null,
    mediantime     bigint         not null,
    mediantxsize   bigint         not null,
    minfee         bigint         not null,
    minfeerate     bigint         not null,
    mintxsize      bigint         not null
);

alter table public.blockstats
    owner to steve;

grant delete, insert, update, select on public.blockstats to rpc;


-- Coinbase (block reward) outputs from the first N blocks, with first-spend tracking.
-- N is the highest `height` present in this table; raise it with `btcdb coinbase ingest --through <N>`.
-- spend_checked_height: this output has been checked for a spend in every block up to and including
-- this height. The genesis block's output is unspendable and is not tracked (ingest starts at height 1).
create table if not exists public.coinbase_outputs
(
    txid                 text    not null,
    vout                 integer not null,
    height               bigint  not null,
    block_time           bigint  not null,
    value                bigint  not null,
    script_type          text    not null,
    unspendable          boolean not null,
    script_pubkey        bytea   not null,
    spent_height         bigint,
    spent_time           bigint,
    spending_txid        text,
    spend_checked_height bigint  not null,
    primary key (txid, vout)
);

create index if not exists coinbase_outputs_height_idx on public.coinbase_outputs (height);
create index if not exists coinbase_outputs_spent_height_idx on public.coinbase_outputs (spent_height)
    where spent_height is not null;

alter table public.coinbase_outputs
    owner to steve;

grant delete, insert, select, update on public.coinbase_outputs to rpc;

-- Spendable coinbase outputs with human-friendly times and age at first spend.
create or replace view public.coinbase_output_ages as
select txid,
       vout,
       height,
       to_timestamp(block_time)                        as mined_at,
       value,
       script_type,
       spent_height,
       to_timestamp(spent_time)                        as spent_at,
       spending_txid,
       (spent_time - block_time) / 86400.0             as age_days_at_spend
from public.coinbase_outputs
where not unspendable;

alter view public.coinbase_output_ages
    owner to steve;

grant select on public.coinbase_output_ages to rpc;
