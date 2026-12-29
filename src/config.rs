//! Server settings, read from `<server_data>/config.toml`.
//!
//! - If the file does not exist, it is created with every setting at its
//!   default value.
//! - Settings missing from the file are added to it with their default
//!   values. Everything else in the file (comments, order, formatting) is
//!   kept as it is.
//! - Settings the server does not know about are all reported, and the
//!   server refuses to start (the file is left untouched).

use std::{
    fmt, io,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use toml_edit::{DocumentMut, Item, Table};

pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Every setting with its default value and an explanation. This is both
/// what a new config file looks like and the list of known settings.
const DEFAULT_CONFIG: &str = r#"# discord2 server settings.
#
# Settings missing from this file are added automatically with their
# default values. Unknown settings stop the server with an error.
# Changes take effect when the server is restarted.

[server]
# Address and port to listen on.
bind = "0.0.0.0:8080"

[uploads]
# Largest file a user may upload, in MiB.
max_file_size_mb = 100

[log]
# Which messages to print: "error", "warn", "info", "debug", "trace",
# or per module, e.g. "discord2=debug,tower_http=info".
level = "discord2=debug,tower_http=info"
"#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub uploads: UploadsConfig,
    pub log: LogConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub bind: SocketAddr,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadsConfig {
    pub max_file_size_mb: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    pub level: String,
}

/// What happened while loading, for logging once logging is set up.
pub struct Loaded {
    pub config: Config,
    pub path: PathBuf,
    pub created: bool,
    /// Settings that were missing and have been added, e.g. `uploads.max_file_size_mb`.
    pub added: Vec<String>,
}

#[derive(Debug)]
pub enum ConfigError {
    Io(PathBuf, io::Error),
    Syntax(PathBuf, String),
    Unknown(PathBuf, Vec<String>),
    WrongShape(PathBuf, Vec<String>),
    Invalid(PathBuf, String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(path, e) => write!(f, "{}: {e}", path.display()),
            ConfigError::Syntax(path, e) => write!(f, "{} is not valid TOML:\n{e}", path.display()),
            ConfigError::Unknown(path, keys) => {
                writeln!(f, "{} contains unknown settings:", path.display())?;
                for key in keys {
                    writeln!(f, "  - {key}")?;
                }
                write!(f, "Remove or rename them, then start the server again.")
            }
            ConfigError::WrongShape(path, problems) => {
                writeln!(f, "{} has settings in the wrong form:", path.display())?;
                for problem in problems {
                    writeln!(f, "  - {problem}")?;
                }
                write!(f, "Fix them, then start the server again.")
            }
            ConfigError::Invalid(path, e) => {
                write!(f, "{} has an invalid value: {e}", path.display())
            }
        }
    }
}

/// Loads `<data_dir>/config.toml`, creating it or adding missing settings
/// as needed.
pub fn load(data_dir: &Path) -> Result<Loaded, ConfigError> {
    let path = data_dir.join(CONFIG_FILE_NAME);

    let (text, created) = match std::fs::read_to_string(&path) {
        Ok(text) => (text, false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::write(&path, DEFAULT_CONFIG).map_err(|e| ConfigError::Io(path.clone(), e))?;
            (DEFAULT_CONFIG.to_owned(), true)
        }
        Err(e) => return Err(ConfigError::Io(path, e)),
    };

    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| ConfigError::Syntax(path.clone(), e.to_string()))?;

    let report = fill_in_defaults(&mut doc);
    if !report.unknown.is_empty() {
        return Err(ConfigError::Unknown(path, report.unknown));
    }
    if !report.wrong_shape.is_empty() {
        return Err(ConfigError::WrongShape(path, report.wrong_shape));
    }

    // Check the values before saving anything, so a broken file is never rewritten.
    let config = parse_and_validate(&doc).map_err(|e| ConfigError::Invalid(path.clone(), e))?;

    if !report.added.is_empty() {
        std::fs::write(&path, doc.to_string()).map_err(|e| ConfigError::Io(path.clone(), e))?;
    }

    Ok(Loaded {
        config,
        path,
        created,
        added: report.added,
    })
}

#[derive(Default, Debug)]
struct MergeReport {
    added: Vec<String>,
    unknown: Vec<String>,
    wrong_shape: Vec<String>,
}

/// Adds every default setting missing from `doc`, and lists settings in
/// `doc` that have no default (unknown) or are a section where a value is
/// expected (or the other way round).
fn fill_in_defaults(doc: &mut DocumentMut) -> MergeReport {
    let defaults: DocumentMut = DEFAULT_CONFIG
        .parse()
        .expect("DEFAULT_CONFIG is valid TOML");
    let mut report = MergeReport::default();
    merge_table(defaults.as_table(), doc.as_table_mut(), "", &mut report);
    report
}

fn merge_table(defaults: &Table, user: &mut Table, prefix: &str, report: &mut MergeReport) {
    let full = |key: &str| {
        if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        }
    };

    for (key, default_item) in defaults.iter() {
        let name = full(key);
        match user.get_mut(key) {
            None => {
                let (formatted_key, _) = defaults
                    .get_key_value(key)
                    .expect("key comes from defaults");
                let mut item = default_item.clone();
                if let Item::Table(table) = &mut item {
                    // Place the new section after the existing ones.
                    table.set_position(None);
                }
                user.insert_formatted(formatted_key, item);
                report.added.push(name);
            }
            Some(user_item) => match (default_item, user_item) {
                (Item::Table(default_table), Item::Table(user_table)) => {
                    merge_table(default_table, user_table, &name, report);
                }
                (Item::Table(_), _) => {
                    report
                        .wrong_shape
                        .push(format!("{name} should be a section: [{name}]"));
                }
                (_, Item::Table(_)) => {
                    report
                        .wrong_shape
                        .push(format!("{name} should be a value, not a section"));
                }
                _ => {} // both are values; their types are checked when parsing
            },
        }
    }

    for (key, _) in user.iter() {
        if !defaults.contains_key(key) {
            report.unknown.push(full(key));
        }
    }
}

fn parse_and_validate(doc: &DocumentMut) -> Result<Config, String> {
    let config: Config = toml_edit::de::from_document(doc.clone()).map_err(|e| e.to_string())?;

    if config.uploads.max_file_size_mb == 0 {
        return Err("uploads.max_file_size_mb must be at least 1".into());
    }
    if let Err(e) = tracing_subscriber::EnvFilter::try_new(&config.log.level) {
        return Err(format!(
            "log.level {:?} is not a valid filter: {e}",
            config.log.level
        ));
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(text: &str) -> (String, MergeReport) {
        let mut doc: DocumentMut = text.parse().unwrap();
        let report = fill_in_defaults(&mut doc);
        (doc.to_string(), report)
    }

    #[test]
    fn defaults_are_valid_and_complete() {
        let (text, report) = merged(DEFAULT_CONFIG);
        assert_eq!(text, DEFAULT_CONFIG);
        assert!(report.added.is_empty() && report.unknown.is_empty());
        let config = parse_and_validate(&DEFAULT_CONFIG.parse().unwrap()).unwrap();
        assert_eq!(config.uploads.max_file_size_mb, 100);
    }

    #[test]
    fn missing_settings_are_added_and_user_text_is_kept() {
        let user = "# my comment\n[server]\nbind = \"127.0.0.1:9000\" # local only\n";
        let (text, report) = merged(user);
        assert_eq!(report.added, ["uploads", "log"]);
        assert!(text.starts_with(user), "user text changed:\n{text}");
        assert!(text.contains("# Largest file a user may upload, in MiB."));
        let config = parse_and_validate(&text.parse().unwrap()).unwrap();
        assert_eq!(config.server.bind.port(), 9000);
        assert_eq!(config.uploads.max_file_size_mb, 100);
    }

    #[test]
    fn missing_key_inside_existing_section_is_added() {
        let (text, report) = merged("[server]\n[uploads]\n[log]\nlevel = \"info\"\n");
        assert_eq!(report.added, ["server.bind", "uploads.max_file_size_mb"]);
        let config = parse_and_validate(&text.parse().unwrap()).unwrap();
        assert_eq!(config.log.level, "info");
        assert_eq!(config.server.bind.port(), 8080);
    }

    #[test]
    fn unknown_settings_are_all_reported() {
        let (_, report) = merged("typo = 1\n[server]\nbnid = \"x\"\n[extra]\na = 1\n");
        assert_eq!(report.unknown, ["server.bnid", "typo", "extra"]);
    }

    #[test]
    fn wrong_shape_is_reported() {
        let (_, report) = merged("server = 5\n[log.level]\n");
        assert_eq!(report.wrong_shape.len(), 2);
    }

    #[test]
    fn bad_values_are_rejected() {
        let check = |text: &str| parse_and_validate(&merged(text).0.parse().unwrap()).unwrap_err();
        assert!(check("[server]\nbind = \"not an address\"").contains("bind"));
        assert!(check("[uploads]\nmax_file_size_mb = 0").contains("max_file_size_mb"));
        assert!(check("[uploads]\nmax_file_size_mb = -5").contains("max_file_size_mb"));
        assert!(check("[uploads]\nmax_file_size_mb = \"big\"").contains("max_file_size_mb"));
    }
}
