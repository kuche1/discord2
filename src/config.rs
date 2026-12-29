//! Server settings, read from `<server_data>/config.toml`.
//!
//! - If the file does not exist, it is created with every setting at its
//!   default value.
//! - Settings missing from the file are added to it with their default
//!   values. Everything else in the file (comments, order, formatting) is
//!   kept as it is.
//! - Settings the server does not know about are all reported, and the
//!   server refuses to start (the file is left untouched).
//!
//! Every setting `x` has a companion `x_info` string explaining it. The
//! `_info` items are how the server talks to the person editing the file:
//! they belong to the server and are overwritten whenever their text changes
//! in a new version. Comments belong to the user and are never touched.

use std::{
    fmt, io,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use toml_edit::{DocumentMut, Item, Table};

pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Suffix of the explanation that accompanies every setting.
const INFO_SUFFIX: &str = "_info";

/// Every setting with its default value and its `_info` explanation. This
/// is what a new config file looks like and the list of known settings.
/// No comments here: comments in the file belong to the user.
const DEFAULT_CONFIG: &str = r#"[server]
bind = "0.0.0.0:8080"
bind_info = """
Address and port to listen on.
"0.0.0.0:8080" accepts connections on every network interface;
"127.0.0.1:8080" only from this machine (e.g. when a reverse proxy
runs on the same machine)."""

[uploads]
max_file_size_mb = 100
max_file_size_mb_info = """
Largest file a user may upload, in MiB (1 MiB = 1024 * 1024 bytes).
Must be at least 1."""

[log]
level = "discord2=debug,tower_http=info"
level_info = """
Which messages the server prints: "error", "warn", "info", "debug",
"trace", or a level per module, e.g. "discord2=debug,tower_http=info"."""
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
    /// `_info` items that were missing or out of date and have been rewritten.
    pub info_updated: Vec<String>,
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

    if !report.added.is_empty() || !report.info_updated.is_empty() {
        std::fs::write(&path, doc.to_string()).map_err(|e| ConfigError::Io(path.clone(), e))?;
    }

    Ok(Loaded {
        config,
        path,
        created,
        added: report.added,
        info_updated: report.info_updated,
    })
}

#[derive(Default, Debug)]
struct MergeReport {
    added: Vec<String>,
    info_updated: Vec<String>,
    unknown: Vec<String>,
    wrong_shape: Vec<String>,
}

/// Adds every default setting missing from `doc`, brings every `_info`
/// item up to date, and lists settings in `doc` that have no default
/// (unknown) or are a section where a value is expected (or the other way
/// round).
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

    let mut changed = false;
    for (key, default_item) in defaults.iter() {
        let name = full(key);
        let is_info = key.ends_with(INFO_SUFFIX) && default_item.is_value();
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
                changed = true;
                if is_info {
                    report.info_updated.push(name);
                } else {
                    report.added.push(name);
                }
            }
            Some(user_item) if is_info => {
                // The server owns `_info` items: replace the text if it differs,
                // but keep the user's formatting around it (e.g. a trailing comment).
                if user_item.as_str() != default_item.as_str() {
                    let mut value = default_item.as_value().expect("is_info").clone();
                    if let Some(old) = user_item.as_value() {
                        *value.decor_mut() = old.decor().clone();
                    }
                    *user_item = Item::Value(value);
                    changed = true;
                    report.info_updated.push(name);
                }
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

    // Keys added above went to the end of the section, and `_info` items
    // written by older versions may be elsewhere; move each `_info` right
    // below its setting. (Not at the top level, where sections live.)
    if changed && !prefix.is_empty() {
        place_info_after_settings(user);
    }
}

/// Reorders a section so every `x_info` comes right after `x`. Everything
/// else keeps its order, and comments stay attached to their keys.
fn place_info_after_settings(table: &mut Table) {
    let order: Vec<String> = table.iter().map(|(key, _)| key.to_owned()).collect();
    let position = |key: &str| order.iter().position(|k| k == key);
    let rank = |key: &str| -> (usize, u8) {
        if let Some(setting) = key.strip_suffix(INFO_SUFFIX)
            && let Some(p) = position(setting)
        {
            return (p, 1);
        }
        (position(key).unwrap_or(usize::MAX), 0)
    };
    table.sort_values_by(|k1, _, k2, _| rank(k1.get()).cmp(&rank(k2.get())));
}

/// A copy of `doc` without the `_info` items, for reading the settings.
fn without_info(doc: &DocumentMut) -> DocumentMut {
    fn strip(table: &mut Table) {
        table.retain(|key, item| !(key.ends_with(INFO_SUFFIX) && item.is_value()));
        for (_, item) in table.iter_mut() {
            if let Item::Table(sub) = item {
                strip(sub);
            }
        }
    }
    let mut doc = doc.clone();
    strip(doc.as_table_mut());
    doc
}

fn parse_and_validate(doc: &DocumentMut) -> Result<Config, String> {
    let config: Config =
        toml_edit::de::from_document(without_info(doc)).map_err(|e| e.to_string())?;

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
    fn every_setting_has_info() {
        fn check(table: &Table, prefix: &str) {
            for (key, item) in table.iter() {
                match item {
                    Item::Table(sub) => check(sub, key),
                    _ if key.ends_with(INFO_SUFFIX) => {
                        let setting = key.strip_suffix(INFO_SUFFIX).unwrap();
                        assert!(table.contains_key(setting), "{prefix}.{key} has no setting");
                        assert!(item.is_str(), "{prefix}.{key} must be a string");
                    }
                    _ => assert!(
                        table.contains_key(&format!("{key}{INFO_SUFFIX}")),
                        "{prefix}.{key} has no {key}{INFO_SUFFIX}"
                    ),
                }
            }
        }
        let defaults: DocumentMut = DEFAULT_CONFIG.parse().unwrap();
        check(defaults.as_table(), "");
    }

    #[test]
    fn info_is_added_after_its_setting_and_user_comments_stay() {
        let user = "[server]\n# my comment\nbind = \"127.0.0.1:9000\"\n";
        let (text, report) = merged(user);
        assert_eq!(report.info_updated, ["server.bind_info"]);
        assert_eq!(report.added, ["uploads", "log"]); // whole sections, _info included
        let server = text.split("[uploads]").next().unwrap();
        let info_at = server.find("bind_info").unwrap();
        let comment_at = server.find("# my comment").unwrap();
        let bind_at = server.find("bind =").unwrap();
        assert!(
            comment_at < bind_at && bind_at < info_at,
            "unexpected order:\n{server}"
        );
    }

    #[test]
    fn outdated_info_is_replaced_keeping_trailing_comment() {
        let (text, report) = merged(
            &DEFAULT_CONFIG
                .replace("Largest file a user may upload", "OLD TEXT")
                .replace("max_file_size_mb = 100", "max_file_size_mb = 7 # mine"),
        );
        assert_eq!(report.info_updated, ["uploads.max_file_size_mb_info"]);
        assert!(!text.contains("OLD TEXT"));
        assert!(text.contains("max_file_size_mb = 7 # mine"));

        let start = DEFAULT_CONFIG.find("bind_info").unwrap();
        let end = start + 3 + DEFAULT_CONFIG[start..].find("\"\"\"\n\n").unwrap();
        let bind_info = &DEFAULT_CONFIG[start..end];
        let (text, report) =
            merged(&DEFAULT_CONFIG.replace(bind_info, "bind_info = \"old\" # note"));
        assert_eq!(report.info_updated, ["server.bind_info"]);
        assert!(text.contains("accepts connections on every network interface"));
        assert!(
            text.contains("# note"),
            "trailing comment on _info lost:\n{text}"
        );
    }

    #[test]
    fn info_without_a_setting_is_unknown() {
        let (_, report) = merged("[server]\nfoo_info = \"x\"\n");
        assert_eq!(report.unknown, ["server.foo_info"]);
    }

    #[test]
    fn missing_settings_are_added_and_user_text_is_kept() {
        let user = "# my comment\n[server]\nbind = \"127.0.0.1:9000\" # local only\n";
        let (text, report) = merged(user);
        assert_eq!(report.added, ["uploads", "log"]);
        assert!(
            text.starts_with("# my comment\n[server]\n"),
            "user text changed:\n{text}"
        );
        assert!(
            text.contains("bind = \"127.0.0.1:9000\" # local only\n"),
            "user text changed:\n{text}"
        );
        assert!(text.contains("Largest file a user may upload"));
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
