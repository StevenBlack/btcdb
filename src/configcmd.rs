//! The `btcdb config` command: show, test and edit the configuration.

use std::path::Path;
use std::process::Command;

use bitcoincore_rpc::{Auth, RpcApi};
use tokio_postgres::NoTls;

use crate::config::{self, CoinbaseConfig, RPCConfig, SQLConfig};

type BoxErr = Box<dyn std::error::Error>;

/// `btcdb config show`: display the configuration in effect.
pub fn show() {
    let config = config::get_config();
    println!();
    println!("================================");
    println!("btcdb Configuration information:");
    println!("================================");
    println!();
    println!("btcdb configuration file location:");
    println!("  {}", config::get_config_file().display());
    println!();
    println!("{}", config.sql);
    println!();
    println!("{}", config.rpc);
    println!();
    println!("{}", config.coinbase);
    println!();
}

/// `btcdb config edit`: open the configuration file in `$EDITOR`.
///
/// On Unix btcdb replaces itself with the editor, so it ends as soon as the editor starts.
pub fn edit() -> Result<(), BoxErr> {
    let path = config::get_config_file();
    let editor = ["EDITOR", "VISUAL"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.trim().is_empty())
        .unwrap_or_else(|| if cfg!(windows) { "notepad" } else { "vi" }.to_string());

    let mut words = editor.split_whitespace();
    let program = words.next().ok_or("$EDITOR is empty")?;
    let mut command = Command::new(program);
    command.args(words).arg(&path);
    run_editor(command, program)
}

#[cfg(unix)]
fn run_editor(mut command: Command, program: &str) -> Result<(), BoxErr> {
    use std::os::unix::process::CommandExt;
    // exec only returns when the editor could not be started
    let error = command.exec();
    Err(format!("could not start editor `{program}`: {error}").into())
}

#[cfg(not(unix))]
fn run_editor(mut command: Command, program: &str) -> Result<(), BoxErr> {
    let status = command
        .status()
        .map_err(|e| format!("could not start editor `{program}`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("editor `{program}` exited with {status}").into())
    }
}

/// Print one line of a test report.
fn report(label: &str, message: impl std::fmt::Display) {
    println!("  [{label}] {message}");
}

/// `btcdb config test`: check that each part of the configuration works.
/// Returns false when something that btcdb needs is not working.
pub async fn test() -> bool {
    let mut all_ok = true;
    let mut fail = |message: String| {
        all_ok = false;
        report("FAIL", message);
    };

    println!();
    println!("==========================");
    println!("configuration test results");
    println!("==========================");

    let path = config::get_config_file();
    println!();
    println!("configuration file");
    if path.is_file() {
        report(" ok ", path.display());
    } else {
        fail(format!("{} does not exist", path.display()));
    }

    // PostgreSQL
    println!();
    println!("PostgreSQL");
    match SQLConfig::figment().extract::<SQLConfig>() {
        Err(e) => fail(format!("[sql] settings are not valid: {e}")),
        Ok(sql) => match tokio_postgres::connect(&sql.connection_string(), NoTls).await {
            Err(e) => fail(format!("cannot connect to {} on {}: {e}", sql.dbname, sql.host)),
            Ok((client, connection)) => {
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                match client
                    .query_one("SELECT current_user::text, current_database()::text", &[])
                    .await
                {
                    Ok(row) => report(
                        " ok ",
                        format!(
                            "connected to {} on {} as {}",
                            row.get::<_, String>(1),
                            sql.host,
                            row.get::<_, String>(0)
                        ),
                    ),
                    Err(e) => fail(format!("connected, but a query failed: {e}")),
                }
                let tables = [
                    ("public.blockstats", vec!["SELECT", "INSERT"]),
                    ("public.coinbase_outputs", vec!["SELECT", "INSERT", "UPDATE"]),
                ];
                for (table, privileges) in tables {
                    let exists = client
                        .query_one("SELECT to_regclass($1::text) IS NOT NULL", &[&table])
                        .await
                        .map(|row| row.get::<_, bool>(0))
                        .unwrap_or(false);
                    if !exists {
                        fail(format!("table {table} is missing (run setup.sql)"));
                        continue;
                    }
                    let mut missing = Vec::new();
                    for privilege in &privileges {
                        let granted = client
                            .query_one(
                                "SELECT has_table_privilege(current_user, $1::text, $2::text)",
                                &[&table, privilege],
                            )
                            .await
                            .map(|row| row.get::<_, bool>(0))
                            .unwrap_or(false);
                        if !granted {
                            missing.push(*privilege);
                        }
                    }
                    if missing.is_empty() {
                        report(" ok ", format!("table {table} ({})", privileges.join(", ")));
                    } else {
                        fail(format!("table {table} lacks {} for this user", missing.join(", ")));
                    }
                }
            }
        },
    }

    // Bitcoin Core RPC
    println!();
    println!("Bitcoin Core RPC");
    match RPCConfig::figment().extract::<RPCConfig>() {
        Err(e) => fail(format!("[rpc] settings are not valid: {e}")),
        Ok(rpc) => {
            let client =
                bitcoincore_rpc::Client::new(&rpc.url, Auth::UserPass(rpc.username, rpc.password));
            match client.and_then(|client| client.get_blockchain_info()) {
                Ok(info) => {
                    report(
                        " ok ",
                        format!("{}: {} blocks, {} headers", rpc.url, info.blocks, info.headers),
                    );
                    if info.pruned {
                        report(
                            "warn",
                            "the node is pruned; scanning block files cannot reach pruned blocks",
                        );
                    }
                }
                Err(e) => fail(format!("cannot query {}: {e}", rpc.url)),
            }
        }
    }

    // Blocks directory
    println!();
    println!("coinbase blocks directory");
    match CoinbaseConfig::figment().extract::<CoinbaseConfig>() {
        Err(e) => fail(format!("[coinbase] settings are not valid: {e}")),
        Ok(coinbase) => {
            let dir = Path::new(&coinbase.blocks_dir);
            match std::fs::read_dir(dir) {
                Err(e) => fail(format!(
                    "cannot read {}: {e} (set blocks_dir with `btcdb config edit`)",
                    dir.display()
                )),
                Ok(entries) => {
                    let files = entries
                        .filter_map(|entry| entry.ok())
                        .filter(|entry| {
                            let name = entry.file_name();
                            let name = name.to_string_lossy();
                            name.starts_with("blk") && name.ends_with(".dat")
                        })
                        .count();
                    if files == 0 {
                        fail(format!("no blk*.dat files in {}", dir.display()));
                    } else {
                        report(" ok ", format!("{}: {files} block files", dir.display()));
                    }
                }
            }
        }
    }

    println!();
    if all_ok {
        println!("all checks passed");
    } else {
        println!("some checks failed");
    }
    all_ok
}
