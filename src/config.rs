//! Return the current application configuration to stdout,
//!

use figment::{
    Figment,
    Provider,
    Error,
    Metadata,
    Profile,
    providers::{Format, Toml},
    value::{Map, Dict}
};
use serde::{Serialize, Deserialize};
use std::io::Write;
use std::path::PathBuf;
use core::fmt::Display;
extern crate dirs;

// Public functions

/// Returns a config file Path
pub fn get_config_file() -> PathBuf {
    let config_dir = dirs::config_local_dir().unwrap();
    config_dir.join("btcdb").join("config.toml")
}

/// Returns the complete configuration Figment
#[allow(dead_code)]
pub fn get_config() -> Config {
    Config::default()
}

/// Returns the sql configuration
pub fn get_sqlconfig() -> SQLConfig {
    SQLConfig::figment().extract().unwrap()
}

/// Returns the Bitcoin RCP server configuration Figment
pub fn get_rpcconfig() -> RPCConfig {
    RPCConfig::figment().extract().unwrap()
}

/// Returns the coinbase tracking configuration
pub fn get_coinbaseconfig() -> CoinbaseConfig {
    CoinbaseConfig::figment().extract().unwrap()
}

/// Create the configuration file, with explanatory comments, if it does not exist yet.
/// Returns true when the file was just created. On Unix the file is private to the user
/// (mode 0600) because it holds passwords.
pub fn ensure_config_file() -> std::io::Result<bool> {
    let path = get_config_file();
    if path.exists() {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(default_config_toml().as_bytes())?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// The text of a freshly created configuration file, built from the built-in defaults.
pub fn default_config_toml() -> String {
    let sql = SQLConfig::default();
    let rpc = RPCConfig::default();
    let coinbase = CoinbaseConfig::default();
    format!(
        r#"# btcdb configuration
#
# Location: {path}
#   btcdb config show   display the settings in effect
#   btcdb config test   check the database, Bitcoin RPC and blocks directory
#   btcdb config edit   open this file in $EDITOR
#
# Any setting you leave out falls back to the default shown here.

[sql]
# The PostgreSQL database that holds the blockstats and coinbase tables.
host = {sql_host}
dbname = {sql_dbname}
schema = {sql_schema}
username = {sql_username}
password = {sql_password}

[rpc]
# Bitcoin Core JSON-RPC. Match rpcuser/rpcpassword (or an rpcauth entry) in bitcoin.conf.
url = {rpc_url}
username = {rpc_username}
password = {rpc_password}

[coinbase]
# The node's blocks directory (the folder holding blk*.dat files), read by
# `btcdb coinbase scan`. Override once with --blocks-dir, or use --rpc to skip it.
blocks_dir = {blocks_dir}
"#,
        path = get_config_file().display(),
        sql_host = toml_string(&sql.host),
        sql_dbname = toml_string(&sql.dbname),
        sql_schema = toml_string(&sql.schema),
        sql_username = toml_string(&sql.username),
        sql_password = toml_string(&sql.password),
        rpc_url = toml_string(&rpc.url),
        rpc_username = toml_string(&rpc.username),
        rpc_password = toml_string(&rpc.password),
        blocks_dir = toml_string(&coinbase.blocks_dir),
    )
}

/// A TOML basic string.
fn toml_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// structs
///
#[derive(Debug)]
pub struct Config {
    /// the SQL configuration
    pub sql: SQLConfig,
    /// The Bitcoin RPC server configuration
    pub rpc: RPCConfig,
    /// The coinbase tracking configuration
    pub coinbase: CoinbaseConfig,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            sql: get_sqlconfig(),
            rpc: get_rpcconfig(),
            coinbase: get_coinbaseconfig(),
        }
    }
}

/// Configuration items for the local SQL data store.  All are required.
#[derive(Debug, Deserialize, Serialize)]
pub struct SQLConfig {
    /// The hostname of the SQL server
    pub host: String,
    /// The name of the database
    pub dbname: String,
    /// The name of the schema
    pub schema: String,
    /// The user account for the SQL server
    pub username: String,
    /// The password for the SQL server
    pub password: String,
}

impl Default for SQLConfig {
    fn default() -> Self {
        SQLConfig {
            host: "localhost".to_string(),
            dbname: "bitcoin".to_string(),
            schema: "public".to_string(),
            username: "rpc".to_string(),
            password: "YOURPASSWORD".to_string(),
        }
    }
}

impl SQLConfig {
    /// The libpq-style connection string for this configuration.
    pub fn connection_string(&self) -> String {
        format!(
            "host={} user={} password={} dbname={}",
            self.host, self.username, self.password, self.dbname
        )
    }

    pub fn figment() -> Figment {
        let defaultfig = Figment::from(SQLConfig::default());
        let filefig = Figment::from(Toml::file(get_config_file()))
                .focus("sql");
        defaultfig.merge(filefig)
    }
}

impl Provider for SQLConfig {
    fn metadata(&self) -> Metadata {
        Metadata::named("btcdb SQL Config")
    }

    fn data(&self) -> Result<Map<Profile, Dict>, Error>  {
        figment::providers::Serialized::defaults(SQLConfig::default())
        .data()
    }

    fn profile(&self) -> Option<Profile> {
        // Optionally, a profile that's selected by default.
        Some("sql".into())
    }
}

/// Display the SQL configuration
impl Display for SQLConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(f, "SQL Configuration:")?;
        write!(f, "  host: {}\n  dbname: {}\n  schema: {}\n  username: {}\n  password: {}", self.host, self.dbname, self.schema, self.username, self.password)
    }
}

/// Configuration items for Bitcoin RPC.
#[derive(Debug, Deserialize, Serialize)]
pub struct RPCConfig {
    /// The hostname URL of the RPC server
    pub url: String,
    /// The user account for the RPC server
    pub username: String,
    /// The password for the RPC server
    pub password: String,
}

impl Default for RPCConfig {
    fn default() -> Self {
        RPCConfig {
            url: "http://localhost:8332".to_string(),
            username: "YOURUSERNAME".to_string(),
            password: "YOURPASSWORD".to_string(),
        }
    }
}

impl RPCConfig {
    pub fn figment() -> Figment {
        let defaultfig = Figment::from(RPCConfig::default());
        let filefig = Figment::from(Toml::file(get_config_file()))
            .focus("rpc");
        defaultfig.merge(filefig)
    }
}

impl Provider for RPCConfig {
    fn metadata(&self) -> Metadata {
        Metadata::named("btcdb RPC Config")
    }

    fn data(&self) -> Result<Map<Profile, Dict>, Error>  {
        figment::providers::Serialized::defaults(RPCConfig::default())
        .data()
    }

    fn profile(&self) -> Option<Profile> {
        // Optionally, a profile that's selected by default.
        Some("rpc".into())
    }
}

/// Display the RPC configuration
impl Display for RPCConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(f, "RPC Configuration:")?;
        write!(f, "  url: {}\n  username: {}\n  password: {}", self.url, self.username, self.password)
    }
}

/// Configuration items for coinbase output tracking.
#[derive(Debug, Deserialize, Serialize)]
pub struct CoinbaseConfig {
    /// The Bitcoin Core blocks directory (holds the blk*.dat files)
    pub blocks_dir: String,
}

/// Bitcoin Core's usual blocks directory on this platform.
fn default_blocks_dir() -> String {
    let base = if cfg!(any(target_os = "macos", target_os = "windows")) {
        // ~/Library/Application Support/Bitcoin, or %APPDATA%\Bitcoin
        dirs::data_dir().map(|dir| dir.join("Bitcoin"))
    } else {
        // ~/.bitcoin
        dirs::home_dir().map(|dir| dir.join(".bitcoin"))
    };
    base.unwrap_or_else(|| PathBuf::from("."))
        .join("blocks")
        .to_string_lossy()
        .into_owned()
}

impl Default for CoinbaseConfig {
    fn default() -> Self {
        CoinbaseConfig {
            blocks_dir: default_blocks_dir(),
        }
    }
}

impl CoinbaseConfig {
    pub fn figment() -> Figment {
        let defaultfig = Figment::from(CoinbaseConfig::default());
        let filefig = Figment::from(Toml::file(get_config_file()))
            .focus("coinbase");
        defaultfig.merge(filefig)
    }
}

impl Provider for CoinbaseConfig {
    fn metadata(&self) -> Metadata {
        Metadata::named("btcdb coinbase Config")
    }

    fn data(&self) -> Result<Map<Profile, Dict>, Error> {
        figment::providers::Serialized::defaults(CoinbaseConfig::default())
        .data()
    }

    fn profile(&self) -> Option<Profile> {
        // Optionally, a profile that's selected by default.
        Some("coinbase".into())
    }
}

/// Display the coinbase tracking configuration
impl Display for CoinbaseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(f, "Coinbase Configuration:")?;
        write!(f, "  blocks_dir: {}", self.blocks_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config() {
        let config = get_config();
        println!("{:?}", config);
        assert_eq!(config.sql.host, "localhost");
        assert_eq!(config.rpc.url, "http://localhost:8332");
    }

    #[test]
    fn test_config_file() {
        let config_file = get_config_file();
        println!("{:?}", config_file);
        assert!(config_file.ends_with("config.toml"));
        assert!(config_file.exists());
        assert!(config_file.is_file());
    }

    #[test]
    fn test_sqlconfig_default() {
        let sql_config = SQLConfig::default();
        assert_eq!(sql_config.host, "localhost");
        assert_eq!(sql_config.dbname, "bitcoin");
        assert_eq!(sql_config.schema, "public");
        assert_eq!(sql_config.username, "rpc");
        assert_eq!(sql_config.password, "YOURPASSWORD");
    }

    #[test]
    fn test_rpcconfig_default() {
        let rpc_config = RPCConfig::default();
        assert_eq!(rpc_config.url, "http://localhost:8332");
        assert_eq!(rpc_config.username, "YOURUSERNAME");
        assert_eq!(rpc_config.password, "YOURPASSWORD");
    }

    #[test]
    fn test_sqlconfig_figment() {
        let sql_config: SQLConfig = SQLConfig::figment().extract().unwrap();
        assert_eq!(sql_config.host, "localhost");
        assert_eq!(sql_config.dbname, "bitcoin");
        assert_eq!(sql_config.schema, "public");
        assert_eq!(sql_config.username, "rpc");
        assert_eq!(sql_config.password, "YOURPASSWORD");
    }

    #[test]
    fn test_default_config_toml_parses() {
        let figment = Figment::from(Toml::string(&default_config_toml()));
        assert_eq!(figment.extract_inner::<String>("sql.host").unwrap(), "localhost");
        assert_eq!(figment.extract_inner::<String>("rpc.url").unwrap(), "http://localhost:8332");
        assert_eq!(
            figment.extract_inner::<String>("coinbase.blocks_dir").unwrap(),
            CoinbaseConfig::default().blocks_dir
        );
    }

    #[test]
    fn test_toml_string_escapes() {
        assert_eq!(toml_string(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn test_default_blocks_dir_ends_in_blocks() {
        assert!(CoinbaseConfig::default().blocks_dir.ends_with("blocks"));
    }

    #[test]
    fn test_connection_string() {
        assert_eq!(
            SQLConfig::default().connection_string(),
            "host=localhost user=rpc password=YOURPASSWORD dbname=bitcoin"
        );
    }
}
