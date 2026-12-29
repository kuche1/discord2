//! Server settings.
//!
//! Two files in the server_data folder:
//!
//! - `config.toml` belongs to the user. It holds only the settings they
//!   chose; the server never writes to it, except to create it (with a short
//!   comment pointing to the defaults file) when it does not exist.
//!   A setting that is not in it uses the current default, so the file does
//!   not fill up with old defaults: when a new version changes a default,
//!   everyone who never set it gets the new one. Unknown settings are all
//!   reported and the server refuses to start.
//! - `config.defaults.toml` belongs to the server. It is rewritten on every
//!   start with every setting at its default value, each explained by a
//!   comment above it. To change a setting, copy it into `config.toml`. The
//!   server never reads this file.
//!
//! Settings are written with their full dotted name, e.g.
//! `uploads.max_file_size_mb = 100`, and `[section]` lines are not allowed,
//! so a copied line means the same thing wherever it is pasted.

use std::{
    fmt, io,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use toml_edit::{DocumentMut, Item, Value};

pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const DEFAULTS_FILE_NAME: &str = "config.defaults.toml";

const DEFAULTS_HEADER: &str = "\
# Every available setting, with its default value.
#
# This file is rewritten by the server on every start: changes made here
# are lost. To change a setting, copy it into config.toml and edit it there.
";

/// What a new `config.toml` contains. After that the file is the user's.
const NEW_CONFIG: &str = "# Copy any setting you wish to change from the defaults file in here\n";

/// One known setting, named `section.key`. This list is the single source
/// of truth: the defaults file, the defaults and the set of known keys all
/// come from it.
struct Setting {
    section: &'static str,
    key: &'static str,
    /// The default, written as a TOML value.
    default: &'static str,
    /// What the setting does.
    about: &'static str,
}

const SETTINGS: &[Setting] = &[
    Setting {
        section: "server",
        key: "bind",
        default: r#""0.0.0.0:8080""#,
        about: r#"Address and port to listen on.
"0.0.0.0:8080" accepts connections on every network interface;
"127.0.0.1:8080" only from this machine (e.g. when a reverse proxy
runs on the same machine)."#,
    },
    Setting {
        section: "server",
        key: "trusted_proxies",
        default: "[]",
        about: r#"Addresses of reverse proxies in front of this server, e.g.
["127.0.0.1"]. Connections from them are counted (for speed limits) by
the client address the proxy reports in server.client_ip_header.
From anyone else that header is ignored, since it is easy to fake."#,
    },
    Setting {
        section: "server",
        key: "client_ip_header",
        default: r#""X-Forwarded-For""#,
        about: r#"The header in which the trusted proxies report the client's address:
a comma-separated list of addresses where the proxy adds the client's
at the end (X-Forwarded-For, used by most proxies), or a single address
(e.g. "X-Real-IP", or "CF-Connecting-IP" for Cloudflare)."#,
    },
    Setting {
        section: "network",
        key: "client_upload_kib_s",
        default: "5120",
        about: "Speed limits for all traffic through the server (pages, chat, uploads,
downloads, TURN relays), in KiB per second (1 KiB = 1024 bytes);
0 = no limit. Voice and screen sharing usually go directly between
browsers and are not limited; only calls relayed through the built-in
TURN server (see turn.enabled) are.

Most each client (IP address) may send to the server.",
    },
    Setting {
        section: "network",
        key: "client_download_kib_s",
        default: "5120",
        about: "Most the server sends to each client (IP address).",
    },
    Setting {
        section: "network",
        key: "server_upload_kib_s",
        default: "51200",
        about: "Most all clients together may send to the server.",
    },
    Setting {
        section: "network",
        key: "server_download_kib_s",
        default: "51200",
        about: "Most the server sends to all clients together.",
    },
    Setting {
        section: "rooms",
        key: "default",
        default: r#""general""#,
        about: r#"The room people are sent to when they open the site without a room
in the address. Letters, digits, "-" and "_", up to 64 characters."#,
    },
    Setting {
        section: "chat",
        key: "max_message_chars",
        default: "2000",
        about: "Longest chat message, in characters. Must be between 1 and 100000.",
    },
    Setting {
        section: "chat",
        key: "rate_limit_messages",
        default: "20",
        about: "Spam limit: most messages one client (IP address) may send in a row,
after which it may send one per rate_limit_seconds / rate_limit_messages
seconds on average; faster messages are refused and given back to the
sender. Shared by everyone on the same IP address. 0 = no limit.",
    },
    Setting {
        section: "chat",
        key: "rate_limit_seconds",
        default: "10",
        about: "See rate_limit_messages. Must be at least 1.",
    },
    Setting {
        section: "chat",
        key: "keep_days",
        default: "365",
        about: "Messages older than this many days are deleted, together with the
files they shared. 0 = no age limit.",
    },
    Setting {
        section: "chat",
        key: "max_total_size_mb",
        default: "512",
        about: "Most disk space all messages together may use, in MiB, for the whole
server (this is the size of data.db). When it is reached, the oldest
messages are deleted to make room. Must be at least 16.",
    },
    Setting {
        section: "uploads",
        key: "max_file_size_mb",
        default: "100",
        about: "Largest file a user may upload, in MiB (1 MiB = 1024 * 1024 bytes).
Must be at least 1.",
    },
    Setting {
        section: "uploads",
        key: "keep_days",
        default: "30",
        about: "Uploaded files older than this many days are deleted; their chat
messages stay and show that the file was deleted. 0 = no age limit.",
    },
    Setting {
        section: "uploads",
        key: "max_total_size_mb",
        default: "5120",
        about: "Most disk space all uploaded files together may use, in MiB, for the
whole server. It is never exceeded: when it is reached, new uploads are
refused until the oldest files have been deleted. Must be at least
uploads.max_file_size_mb.",
    },
    Setting {
        section: "storage",
        key: "cleanup_start_percent",
        default: "80",
        about: "When chat or uploads reach this percentage of their max_total_size_mb,
the oldest messages or files start being deleted...",
    },
    Setting {
        section: "storage",
        key: "cleanup_target_percent",
        default: "70",
        about: "...until usage is back down to this percentage. Must be lower than
storage.cleanup_start_percent.",
    },
    Setting {
        section: "challenge",
        key: "enabled",
        default: "true",
        about: "Make browsers pay for joining a room and for each message, upload
and download with quota, which they earn by solving puzzles (proof of
work) in the background. Automating any of these then takes real
computing power, while people rarely wait: their quota is ready
before they need it. Quota is counted in attempts at the puzzle.",
    },
    Setting {
        section: "challenge",
        key: "memory_kib",
        default: "4096",
        about: "Memory per attempt at the puzzle, in KiB. More takes away more of a
graphics card's advantage over a laptop, but makes each attempt (and
the server's check) slower: about 2 ms in a browser and 1 ms on the
server per 4096. Between 64 and 262144.",
    },
    Setting {
        section: "challenge",
        key: "max_quota",
        default: "20000",
        about: "Most quota a browser can have saved up, so nobody can save up for a
flood. Must be at least the cost of joining, a message and a relay. A file
costing more can still be sent and downloaded: for it, the browser
saves up past the maximum, for that file only. Browsers solve about 250
(Firefox) to 450 (Chrome) attempts a second per processor core, using
up to 8 cores.",
    },
    Setting {
        section: "challenge",
        key: "quota_decay_percent_per_hour",
        default: "10",
        about: "Saved up quota slowly fades: this share of it is lost every hour
(gradually), so they can't be piled up over a long time either.
Between 0 and 100.",
    },
    Setting {
        section: "challenge",
        key: "join_cost",
        default: "4000",
        about: "Quota to join a room: 2 to 4 seconds on a 4 core laptop when no
quota is saved up, instant when it is.",
    },
    Setting {
        section: "challenge",
        key: "message_cost",
        default: "500",
        about: "Quota per chat message.",
    },
    Setting {
        section: "challenge",
        key: "upload_cost",
        default: "1000",
        about: "Quota per upload, plus upload_cost_per_mb for each MiB of the file.",
    },
    Setting {
        section: "challenge",
        key: "upload_cost_per_mb",
        default: "100",
        about: "See upload_cost.",
    },
    Setting {
        section: "challenge",
        key: "download_cost",
        default: "200",
        about: "Quota per download, plus download_cost_per_mb for each MiB of the
file. A paid download works for an hour from the same address (videos
are fetched in many parts).",
    },
    Setting {
        section: "challenge",
        key: "download_cost_per_mb",
        default: "50",
        about: "See download_cost.",
    },
    Setting {
        section: "challenge",
        key: "relay_cost",
        default: "200",
        about: "Quota per TURN relay (voice or screen sharing when browsers can't
connect directly: one per person connected to that way), plus
relay_cost_per_mb for each MiB relayed. When a browser runs out of
quota, its relay pauses until it has more.",
    },
    Setting {
        section: "challenge",
        key: "relay_cost_per_mb",
        default: "20",
        about: "See relay_cost. Lower than for files, which are kept: a relayed
hour of screen sharing (about 900 MiB) costs about 18,000.",
    },
    Setting {
        section: "webrtc",
        key: "stun_servers",
        default: "[]",
        about: r#"Extra STUN servers for screen sharing and voice chat, used besides
the built-in one (see stun.enabled), e.g.
["stun:stun.l.google.com:19302"] for a free public server run by Google
(browsers in a room would then contact it)."#,
    },
    Setting {
        section: "stun",
        key: "enabled",
        default: "true",
        about: r#"Run the built-in STUN server. It tells each browser its public
address, so browsers can connect to each other directly for screen
sharing and voice chat; no video or sound passes through it. Browsers
reach it at the same host name as the website, on the port of
stun.bind. It uses UDP, which reverse proxies don't pass on: that port
must be reachable directly (open it in your firewall or router).
Without any STUN server, direct connections only work when everyone is
on the same local network."#,
    },
    Setting {
        section: "stun",
        key: "bind",
        default: r#""0.0.0.0:3478""#,
        about: r#"UDP address and port for the built-in STUN server. 3478 is the
standard STUN port."#,
    },
    Setting {
        section: "turn",
        key: "enabled",
        default: "true",
        about: r#"Run the built-in TURN server, on the STUN port (it needs
stun.enabled). When two browsers can't connect directly (strict
firewalls, some mobile networks), their screen sharing and voice go
through it instead, counting against the speed limits. Only people in a
room can use it. Besides the STUN port, the relay ports
(turn.relay_port_min to turn.relay_port_max, UDP) must be reachable."#,
    },
    Setting {
        section: "turn",
        key: "public_ip",
        default: r#""""#,
        about: r#"The IPv4 address relays are reachable at from the internet. "" =
the address of the host name people use to open the website (from DNS),
which is right unless that name points somewhere else (e.g. a CDN)."#,
    },
    Setting {
        section: "turn",
        key: "relay_port_min",
        default: "49160",
        about: "First of the UDP ports used for relays: one per connection being
relayed.",
    },
    Setting {
        section: "turn",
        key: "relay_port_max",
        default: "49259",
        about: "Last of the UDP ports used for relays.",
    },
    Setting {
        section: "turn",
        key: "max_allocations_per_client",
        default: "10",
        about: "Most relays one client (IP address) may have at once. Relays are only
used for connections that fail without one; each screen being watched
and each person in voice chat with them can then take one.",
    },
    Setting {
        section: "log",
        key: "level",
        default: r#""discord2=debug,tower_http=info""#,
        about: r#"Which messages the server prints: "error", "warn", "info", "debug",
"trace", or a level per module, e.g. "discord2=debug,tower_http=info"."#,
    },
];

impl Setting {
    fn name(&self) -> String {
        format!("{}.{}", self.section, self.key)
    }

    fn default_value(&self) -> Value {
        self.default
            .parse()
            .expect("setting defaults are valid TOML values")
    }
}

fn is_section(name: &str) -> bool {
    SETTINGS.iter().any(|s| s.section == name)
}

fn is_setting(section: &str, key: &str) -> bool {
    SETTINGS
        .iter()
        .any(|s| s.section == section && s.key == key)
}

/// For a name written without its section, e.g. `bind`: the full names it
/// may have been meant as, e.g. `server.bind`.
fn full_names_for(key: &str) -> Vec<String> {
    SETTINGS
        .iter()
        .filter(|s| s.key == key)
        .map(Setting::name)
        .collect()
}

/// The contents of `config.defaults.toml`.
fn defaults_file() -> String {
    let mut text = String::from(DEFAULTS_HEADER);
    for s in SETTINGS {
        text.push('\n');
        for line in s.about.lines() {
            text += &format!("# {line}\n");
        }
        text += &format!("{} = {}\n", s.name(), s.default);
    }
    text
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub network: NetworkConfig,
    pub rooms: RoomsConfig,
    pub chat: ChatConfig,
    pub uploads: UploadsConfig,
    pub storage: StorageConfig,
    pub challenge: ChallengeConfig,
    pub webrtc: WebrtcConfig,
    pub stun: StunConfig,
    pub turn: TurnConfig,
    pub log: LogConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChallengeConfig {
    pub enabled: bool,
    pub memory_kib: u32,
    pub max_quota: u64,
    pub quota_decay_percent_per_hour: f64,
    pub join_cost: u64,
    pub message_cost: u64,
    pub upload_cost: u64,
    pub upload_cost_per_mb: u64,
    pub download_cost: u64,
    pub download_cost_per_mb: u64,
    pub relay_cost: u64,
    pub relay_cost_per_mb: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebrtcConfig {
    pub stun_servers: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StunConfig {
    pub enabled: bool,
    pub bind: SocketAddr,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnConfig {
    pub enabled: bool,
    #[serde(deserialize_with = "optional_ipv4")]
    pub public_ip: Option<std::net::Ipv4Addr>,
    pub relay_port_min: u16,
    pub relay_port_max: u16,
    pub max_allocations_per_client: usize,
}

/// "" or an IPv4 address.
fn optional_ipv4<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<std::net::Ipv4Addr>, D::Error> {
    let text = String::deserialize(deserializer)?;
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| serde::de::Error::custom(format!("{text:?} is not an IPv4 address")))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub trusted_proxies: Vec<std::net::IpAddr>,
    pub client_ip_header: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    pub client_upload_kib_s: u64,
    pub client_download_kib_s: u64,
    pub server_upload_kib_s: u64,
    pub server_download_kib_s: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomsConfig {
    pub default: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatConfig {
    pub max_message_chars: usize,
    pub rate_limit_messages: u32,
    pub rate_limit_seconds: u32,
    pub keep_days: u64,
    pub max_total_size_mb: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadsConfig {
    pub max_file_size_mb: u64,
    pub keep_days: u64,
    pub max_total_size_mb: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    pub cleanup_start_percent: u64,
    pub cleanup_target_percent: u64,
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
    /// `config.toml` did not exist and has been created.
    pub created: bool,
    pub defaults_path: PathBuf,
    /// `config.defaults.toml` was missing or out of date and has been rewritten.
    pub defaults_written: bool,
    /// The value in use for every setting, e.g. `server.bind = "0.0.0.0:8080" (default)`.
    pub effective: Vec<String>,
}

#[derive(Debug)]
pub enum ConfigError {
    Io(PathBuf, io::Error),
    Syntax(PathBuf, String),
    /// Unknown settings and settings written in a form we do not accept.
    Keys {
        path: PathBuf,
        unknown: Vec<String>,
        wrong_shape: Vec<String>,
    },
    Invalid(PathBuf, String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(path, e) => write!(f, "{}: {e}", path.display()),
            ConfigError::Syntax(path, e) => {
                write!(f, "{} is not valid TOML:\n{e}", path.display())
            }
            ConfigError::Keys {
                path,
                unknown,
                wrong_shape,
            } => {
                writeln!(f, "{} has problems:", path.display())?;
                if !unknown.is_empty() {
                    writeln!(f, "unknown settings:")?;
                    for key in unknown {
                        writeln!(f, "  - {key}")?;
                    }
                }
                if !wrong_shape.is_empty() {
                    writeln!(f, "written in the wrong form:")?;
                    for problem in wrong_shape {
                        writeln!(f, "  - {problem}")?;
                    }
                }
                write!(
                    f,
                    "Fix them, then start the server again. {DEFAULTS_FILE_NAME} lists every setting."
                )
            }
            ConfigError::Invalid(path, e) => {
                write!(f, "{} has an invalid value: {e}", path.display())
            }
        }
    }
}

/// Reads `<data_dir>/config.toml` (creating it if missing) and
/// rewrites `<data_dir>/config.defaults.toml`.
pub fn load(data_dir: &Path) -> Result<Loaded, ConfigError> {
    let path = data_dir.join(CONFIG_FILE_NAME);
    let defaults_path = data_dir.join(DEFAULTS_FILE_NAME);

    // Written first, so the list of settings is there even if config.toml is broken.
    let defaults = defaults_file();
    let defaults_written = match std::fs::read_to_string(&defaults_path) {
        Ok(existing) if existing == defaults => false,
        _ => {
            std::fs::write(&defaults_path, &defaults)
                .map_err(|e| ConfigError::Io(defaults_path.clone(), e))?;
            true
        }
    };

    let (text, created) = match std::fs::read_to_string(&path) {
        Ok(text) => (text, false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::write(&path, NEW_CONFIG).map_err(|e| ConfigError::Io(path.clone(), e))?;
            (NEW_CONFIG.to_owned(), true)
        }
        Err(e) => return Err(ConfigError::Io(path, e)),
    };

    let doc: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| ConfigError::Syntax(path.clone(), e.to_string()))?;

    let problems = check_keys(&doc);
    if !problems.unknown.is_empty() || !problems.wrong_shape.is_empty() {
        return Err(ConfigError::Keys {
            path,
            unknown: problems.unknown,
            wrong_shape: problems.wrong_shape,
        });
    }

    let (config, effective) = resolve(&doc).map_err(|e| ConfigError::Invalid(path.clone(), e))?;

    Ok(Loaded {
        config,
        path,
        created,
        defaults_path,
        defaults_written,
        effective,
    })
}

#[derive(Default, Debug)]
struct KeyProblems {
    unknown: Vec<String>,
    wrong_shape: Vec<String>,
}

/// Lists items in the user's file that are not known settings, and things
/// written in a form we do not accept (`[section]` lines, inline tables).
fn check_keys(doc: &DocumentMut) -> KeyProblems {
    let mut problems = KeyProblems::default();
    for (first, item) in doc.iter() {
        match item {
            // `first.second = value`: a dotted key.
            Item::Table(table) if table.is_dotted() => {
                for (second, item) in table.iter() {
                    let name = format!("{first}.{second}");
                    if !is_setting(first, second) {
                        problems.unknown.push(name);
                    } else if !item.is_value() {
                        problems.unknown.push(format!("{name}.…"));
                    }
                }
            }
            // `[first]` followed by settings.
            Item::Table(table) => {
                let example = table
                    .iter()
                    .next()
                    .map(|(key, _)| format!(", e.g. {first}.{key} = ..."))
                    .unwrap_or_default();
                problems.wrong_shape.push(format!(
                    "[{first}]: [section] lines are not used; remove it and write each \
                     setting with its full name{example}"
                ));
            }
            // `first = { ... }`
            Item::Value(value) if value.is_inline_table() && is_section(first) => {
                problems.wrong_shape.push(format!(
                    "{first} = {{ ... }}: write each setting on its own line, e.g. {first}.name = ..."
                ));
            }
            // `first = value`: a name without its section.
            _ => {
                let guesses = full_names_for(first);
                if guesses.is_empty() {
                    problems.unknown.push(first.to_owned());
                } else {
                    problems
                        .unknown
                        .push(format!("{first} (did you mean {}?)", guesses.join(" or ")));
                }
            }
        }
    }
    problems
}

/// Works out the value of every setting (the user's, or the default) and
/// checks them.
fn resolve(doc: &DocumentMut) -> Result<(Config, Vec<String>), String> {
    let mut values = DocumentMut::new();
    let mut effective = Vec::new();

    for s in SETTINGS {
        let user_value = doc
            .get(s.section)
            .and_then(|section| section.get(s.key))
            .and_then(Item::as_value);
        let (mut value, is_default) = match user_value {
            Some(value) => (value.clone(), false),
            None => (s.default_value(), true),
        };
        value.decor_mut().clear();

        let suffix = if is_default { " (default)" } else { "" };
        effective.push(format!("{} = {value}{suffix}", s.name()));

        if !values.contains_key(s.section) {
            values.insert(s.section, toml_edit::table());
        }
        values[s.section][s.key] = Item::Value(value);
    }

    let config: Config = toml_edit::de::from_document(values).map_err(|e| e.to_string())?;

    if axum::http::HeaderName::try_from(&config.server.client_ip_header).is_err() {
        return Err(format!(
            "server.client_ip_header {:?} is not a valid header name",
            config.server.client_ip_header
        ));
    }
    let turn = &config.turn;
    if turn.enabled && !config.stun.enabled {
        return Err("turn.enabled needs stun.enabled (TURN runs on the STUN port)".into());
    }
    if turn.relay_port_min == 0 || turn.relay_port_min > turn.relay_port_max {
        return Err(format!(
            "turn.relay_port_min ({}) must be at least 1 and not above turn.relay_port_max ({})",
            turn.relay_port_min, turn.relay_port_max
        ));
    }
    if turn.max_allocations_per_client == 0 {
        return Err("turn.max_allocations_per_client must be at least 1".into());
    }
    let challenge = &config.challenge;
    if !(64..=262_144).contains(&challenge.memory_kib) {
        return Err("challenge.memory_kib must be between 64 and 262144".into());
    }
    if !(0.0..=100.0).contains(&challenge.quota_decay_percent_per_hour) {
        return Err("challenge.quota_decay_percent_per_hour must be between 0 and 100".into());
    }
    // Files may cost more than the maximum (browsers save up past it for
    // them), but joining and messages can't.
    let needed = challenge
        .join_cost
        .max(challenge.message_cost)
        .max(challenge.relay_cost + challenge.relay_cost_per_mb);
    if challenge.enabled && challenge.max_quota < needed {
        return Err(format!(
            "challenge.max_quota ({}) must be at least challenge.join_cost, challenge.message_cost \
             and challenge.relay_cost + relay_cost_per_mb ({needed})",
            challenge.max_quota
        ));
    }
    if !crate::is_valid_room_name(&config.rooms.default) {
        return Err(format!(
            "rooms.default {:?} is not a valid room name: use letters, digits, \"-\" and \"_\" (1-64)",
            config.rooms.default
        ));
    }
    if !(1..=100_000).contains(&config.chat.max_message_chars) {
        return Err("chat.max_message_chars must be between 1 and 100000".into());
    }
    if config.chat.rate_limit_seconds < 1 {
        return Err("chat.rate_limit_seconds must be at least 1".into());
    }
    if config.uploads.max_file_size_mb == 0 {
        return Err("uploads.max_file_size_mb must be at least 1".into());
    }
    if config.chat.max_total_size_mb < 16 {
        return Err("chat.max_total_size_mb must be at least 16".into());
    }
    if config.uploads.max_total_size_mb < config.uploads.max_file_size_mb {
        return Err(format!(
            "uploads.max_total_size_mb ({}) must be at least uploads.max_file_size_mb ({})",
            config.uploads.max_total_size_mb, config.uploads.max_file_size_mb
        ));
    }
    let storage = &config.storage;
    if !(1..=100).contains(&storage.cleanup_start_percent) {
        return Err("storage.cleanup_start_percent must be between 1 and 100".into());
    }
    if storage.cleanup_target_percent >= storage.cleanup_start_percent {
        return Err(format!(
            "storage.cleanup_target_percent ({}) must be lower than storage.cleanup_start_percent ({})",
            storage.cleanup_target_percent, storage.cleanup_start_percent
        ));
    }
    if let Some(bad) = config
        .webrtc
        .stun_servers
        .iter()
        .find(|url| !(url.starts_with("stun:") || url.starts_with("stuns:")))
    {
        return Err(format!(
            "webrtc.stun_servers: {bad:?} must start with \"stun:\" or \"stuns:\""
        ));
    }
    if let Err(e) = tracing_subscriber::EnvFilter::try_new(&config.log.level) {
        return Err(format!(
            "log.level {:?} is not a valid filter: {e}",
            config.log.level
        ));
    }
    Ok((config, effective))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> DocumentMut {
        text.parse().unwrap()
    }

    #[test]
    fn settings_table_is_well_formed() {
        for (i, s) in SETTINGS.iter().enumerate() {
            s.default_value(); // panics if not valid TOML
            assert!(
                SETTINGS[..i].iter().all(|other| other.name() != s.name()),
                "{} is listed twice",
                s.name()
            );
        }
    }

    #[test]
    fn defaults_file_is_valid_and_matches_the_defaults() {
        let text = defaults_file();
        assert!(
            !text.lines().any(|line| line.starts_with('[')),
            "defaults file must not have [sections]:\n{text}"
        );
        assert!(
            text.contains("# runs on the same machine).\nserver.bind = \"0.0.0.0:8080\"\n"),
            "{text}"
        );
        let parsed = doc(&text);
        for s in SETTINGS {
            let value = parsed[s.section][s.key].as_value().unwrap();
            assert_eq!(value.to_string().trim(), s.default);
            for line in s.about.lines() {
                assert!(text.contains(&format!("# {line}\n")));
            }
        }
        // Copying the whole defaults file as config.toml must be accepted.
        let problems = check_keys(&parsed);
        assert!(
            problems.unknown.is_empty() && problems.wrong_shape.is_empty(),
            "{problems:?}"
        );
        resolve(&parsed).unwrap();
    }

    #[test]
    fn new_config_file_uses_all_defaults() {
        let new = doc(NEW_CONFIG);
        assert!(check_keys(&new).unknown.is_empty());
        let (config, effective) = resolve(&new).unwrap();
        assert_eq!(config.server.bind.port(), 8080);
        assert_eq!(config.uploads.max_file_size_mb, 100);
        assert!(effective.iter().all(|line| line.ends_with(" (default)")));
    }

    #[test]
    fn user_settings_override_defaults() {
        let user = doc("# mine\nserver.bind = \"127.0.0.1:9000\" # local only\n");
        let problems = check_keys(&user);
        assert!(
            problems.unknown.is_empty() && problems.wrong_shape.is_empty(),
            "{problems:?}"
        );
        let (config, effective) = resolve(&user).unwrap();
        assert_eq!(config.server.bind.port(), 9000);
        assert_eq!(config.uploads.max_file_size_mb, 100);
        assert!(effective.contains(&"server.bind = \"127.0.0.1:9000\"".to_owned()));
        assert!(effective.contains(&"uploads.max_file_size_mb = 100 (default)".to_owned()));
    }

    #[test]
    fn unknown_items_are_all_reported() {
        let problems = check_keys(&doc(
            "typo = 1\nserver.bnid = \"x\"\nsrever.bind = \"x\"\nbind = \"x\"\nserver.bind.x = 1\n",
        ));
        assert_eq!(
            problems.unknown,
            [
                "typo",
                "server.bnid",
                "server.bind.…",
                "srever.bind",
                "bind (did you mean server.bind or stun.bind?)"
            ]
        );
    }

    #[test]
    fn sections_and_inline_tables_are_reported() {
        let problems = check_keys(&doc("[server]\nbind = \"x\"\n"));
        assert_eq!(problems.wrong_shape.len(), 1, "{:?}", problems.wrong_shape);
        assert!(problems.wrong_shape[0].starts_with("[server]: [section] lines are not used"));
        assert!(problems.wrong_shape[0].contains("e.g. server.bind = ..."));

        let problems = check_keys(&doc("server = { bind = \"x\" }\n"));
        assert_eq!(problems.wrong_shape.len(), 1, "{:?}", problems.wrong_shape);
    }

    #[test]
    fn bad_values_are_rejected() {
        let check = |text: &str| resolve(&doc(text)).unwrap_err();
        assert!(check("server.bind = \"not an address\"").contains("bind"));
        assert!(check("uploads.max_file_size_mb = 0").contains("max_file_size_mb"));
        assert!(check("uploads.max_file_size_mb = -5").contains("max_file_size_mb"));
        assert!(check("uploads.max_file_size_mb = \"big\"").contains("max_file_size_mb"));
        assert!(check("log.level = \"discord2=loud\"").contains("log.level"));
        assert!(check("chat.max_message_chars = 0").contains("max_message_chars"));
        assert!(check("chat.max_message_chars = 100001").contains("max_message_chars"));
        assert!(check("webrtc.stun_servers = [\"http://x\"]").contains("stun_servers"));
        assert!(check("webrtc.stun_servers = \"stun:x\"").contains("stun_servers"));
        assert!(check("chat.max_total_size_mb = 15").contains("max_total_size_mb"));
        assert!(check("uploads.max_total_size_mb = 99").contains("max_file_size_mb (100)"));
        assert!(check("storage.cleanup_start_percent = 101").contains("cleanup_start_percent"));
        assert!(check("storage.cleanup_target_percent = 80").contains("lower than"));
        assert!(check("chat.keep_days = -1").contains("keep_days"));
        assert!(check("rooms.default = \"has space\"").contains("rooms.default"));
        assert!(check("rooms.default = \"\"").contains("rooms.default"));
        assert!(check("server.trusted_proxies = [\"localhost\"]").contains("trusted_proxies"));
        assert!(check("network.client_upload_kib_s = -1").contains("client_upload_kib_s"));
        resolve(&doc("server.trusted_proxies = [\"127.0.0.1\", \"::1\"]")).unwrap();
        assert!(check("server.client_ip_header = \"has space\"").contains("client_ip_header"));
        assert!(check("server.client_ip_header = \"\"").contains("client_ip_header"));
        resolve(&doc("server.client_ip_header = \"X-Real-IP\"")).unwrap();
        resolve(&doc("network.server_download_kib_s = 0")).unwrap();
        assert!(check("turn.public_ip = \"::1\"").contains("IPv4"));
        assert!(
            check("turn.relay_port_min = 50000\nturn.relay_port_max = 49999")
                .contains("relay_port_min")
        );
        assert!(check("stun.enabled = false").contains("needs stun.enabled"));
        resolve(&doc("stun.enabled = false\nturn.enabled = false")).unwrap();
        resolve(&doc("turn.public_ip = \"203.0.113.5\"")).unwrap();
        resolve(&doc("webrtc.stun_servers = []")).unwrap();
        resolve(&doc("chat.keep_days = 0\nuploads.keep_days = 0")).unwrap();
    }
}
