//! The config of the agent (section 8.2 of the design).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use ductkit_relay_proto::{Token, TokenError};
use serde::Deserialize;

/// The largest value of `max_sessions` in the config file.
const MAX_SESSIONS: usize = 1_000_000;

/// The config of an agent. It holds resolved values, not the names of environment variables.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// The relay token.
    pub token: Token,
    /// The number of connections to the relay.
    pub connections: usize,
    /// How the agent connects to Postgres.
    pub postgres: PostgresConfig,
    /// What the engine can do.
    pub rules: Rules,
}

/// How the agent connects to Postgres.
#[derive(Clone)]
pub struct PostgresConfig {
    /// The host name or IP address of the Postgres server.
    pub host: String,
    /// The port of the Postgres server.
    pub port: u16,
    /// The user that the agent logs in as.
    pub user: String,
    /// The password of the user.
    pub password: String,
    /// The TLS mode for the connection to Postgres.
    pub sslmode: SslMode,
    /// A PEM file of root certificates for `verify-full`. If it is not set, the agent uses the web roots.
    pub sslrootcert: Option<PathBuf>,
}

impl fmt::Debug for PostgresConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &"<hidden>")
            .field("sslmode", &self.sslmode)
            .field("sslrootcert", &self.sslrootcert)
            .finish()
    }
}

/// The TLS mode for the connection to Postgres.
///
/// The config file has no default for it: the operator must choose the mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    /// No TLS.
    Disable,
    /// TLS if the server supports it, with no certificate check. Else plain text.
    Prefer,
    /// TLS with no certificate check.
    Require,
    /// TLS with a check of the certificate chain and the host name.
    VerifyFull,
}

/// The rules that the agent enforces.
///
/// [`Default`] gives no database, the `max_sessions` of the config file (10), and no
/// run-time parameters.
#[derive(Debug, Clone)]
pub struct Rules {
    /// The databases that the engine can open.
    pub databases: Vec<String>,
    /// The largest number of sessions at the same time, for the agent process.
    pub max_sessions: usize,
    /// The run-time parameters of Postgres that the agent sets at each login. Each value
    /// overrides a value from the engine for the same parameter. The names are not case
    /// sensitive.
    pub parameters: BTreeMap<String, String>,
    /// The run-time parameters that the engine can set. The agent refuses a login that sets
    /// another parameter, except `application_name`, `client_encoding` and the parameters
    /// in `parameters`. The names are not case sensitive.
    ///
    /// `AgentConfig::from_toml` checks both lists and puts each name in lowercase. The agent
    /// checks them again at each login, for rules that a host gives in code: if they are not
    /// valid, it refuses each login with SQLSTATE `F0000`.
    pub allowed_parameters: BTreeSet<String>,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            databases: Vec::new(),
            max_sessions: default_max_sessions(),
            parameters: BTreeMap::new(),
            allowed_parameters: BTreeSet::new(),
        }
    }
}

/// The error for a config that the agent cannot use.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The TOML text is not correct.
    #[error("the config is not correct: {0}")]
    Toml(TomlError),
    /// The environment variable that a field names is not set. The value is the field
    /// (`token_env` or `password_env`). The error does not show the name of the variable,
    /// because an operator can write the secret itself into the field.
    #[error("the environment variable that `{0}` names is not set")]
    MissingEnv(&'static str),
    /// The token is not correct.
    #[error("the token is not correct: {0}")]
    Token(#[from] TokenError),
    /// A value is not permitted.
    #[error("the config is not correct: {0}")]
    Invalid(String),
}

/// A TOML error with its place in the file.
///
/// It does not hold the text of the file, because a line of the file can hold a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TomlError {
    message: String,
    /// The line and the column, both from 1.
    place: Option<(usize, usize)>,
}

impl TomlError {
    /// Makes the error from a `toml` error and the text that `toml` read.
    pub(crate) fn new(error: &toml::de::Error, text: &str) -> TomlError {
        let place = error.span().and_then(|span| {
            let before = text.get(..span.start)?;
            let line = before.matches('\n').count() + 1;
            let line_start = before.rfind('\n').map_or(0, |i| i + 1);
            let column = before[line_start..].chars().count() + 1;
            Some((line, column))
        });
        TomlError {
            message: without_value(error.message().trim_end()),
            place,
        }
    }
}

/// Removes the value from a `serde` message about a value of the wrong type or a value
/// that is not permitted. An operator can write a secret into the wrong field, so the
/// error must not show the value. It keeps the kind of the value and what was expected:
/// `invalid type: string "x", expected u16` becomes `invalid type: string, expected u16`.
fn without_value(message: &str) -> String {
    for prefix in ["invalid type: ", "invalid value: ", "unknown variant "] {
        let Some(rest) = message.strip_prefix(prefix) else {
            continue;
        };
        // The value can hold ", expected" too, so split at the last one.
        let (found, expected) = match rest.rfind(", expected") {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        // The kind is the text before the value, for example `string` or `integer`.
        let kind = found.split(['"', '`']).next().unwrap_or_default().trim();
        let prefix = prefix.trim_end_matches([':', ' ']);
        return if kind.is_empty() {
            format!("{prefix}{expected}")
        } else {
            format!("{prefix}: {kind}{expected}")
        };
    }
    message.to_string()
}

impl fmt::Display for TomlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.place {
            Some((line, column)) => write!(f, "line {line}, column {column}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for TomlError {}

/// Reads TOML text. The error does not hold the text.
pub(crate) fn parse_toml<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, ConfigError> {
    toml::from_str(text).map_err(|error| ConfigError::Toml(TomlError::new(&error, text)))
}

impl AgentConfig {
    /// Reads the TOML text of the config file.
    ///
    /// `env` gives the value of an environment variable, for `token_env` and `password_env`.
    pub fn from_toml(
        text: &str,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<AgentConfig, ConfigError> {
        let file: FileConfig = parse_toml(text)?;
        let lookup = |field: &'static str, name: &str| {
            // An operator can write the secret itself into the field. Then the error must not show it.
            if !is_env_name(name) {
                return Err(ConfigError::Invalid(format!(
                    "the value of `{field}` is not a valid environment variable name"
                )));
            }
            env(name).ok_or(ConfigError::MissingEnv(field))
        };
        let token = Token::parse(lookup("token_env", &file.token_env)?.trim())?;
        let password = lookup("password_env", &file.postgres.password_env)?;
        if file.rules.max_sessions == 0 {
            return Err(ConfigError::Invalid(
                "`max_sessions` must be at least 1".into(),
            ));
        }
        if file.rules.max_sessions > MAX_SESSIONS {
            return Err(ConfigError::Invalid(format!(
                "`max_sessions` must be at most {MAX_SESSIONS}"
            )));
        }
        let ParameterRules {
            parameters,
            allowed: allowed_parameters,
        } = parameter_rules(&file.rules.parameters, &file.rules.allowed_parameters)?;
        if file.connections == 0 {
            return Err(ConfigError::Invalid(
                "`connections` must be at least 1".into(),
            ));
        }
        Ok(AgentConfig {
            token,
            connections: file.connections,
            postgres: PostgresConfig {
                host: file.postgres.host,
                port: file.postgres.port,
                user: file.postgres.user,
                password,
                sslmode: file.postgres.sslmode,
                sslrootcert: file.postgres.sslrootcert,
            },
            rules: Rules {
                databases: file.rules.databases,
                max_sessions: file.rules.max_sessions,
                parameters,
                allowed_parameters,
            },
        })
    }
}

/// The TOML form of the config file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    token_env: String,
    #[serde(default = "default_connections")]
    connections: usize,
    postgres: FilePostgres,
    rules: FileRules,
    /// The `[relay]` table. Only the agent binary reads it, with `RelaySettings::from_toml`.
    #[serde(default, rename = "relay")]
    _relay: Option<serde::de::IgnoredAny>,
}

/// The `[postgres]` table of the config file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePostgres {
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    user: String,
    password_env: String,
    /// No default: the operator must choose, so that no TLS is a conscious choice.
    sslmode: SslMode,
    #[serde(default)]
    sslrootcert: Option<PathBuf>,
}

/// The `[rules]` table of the config file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRules {
    databases: Vec<String>,
    #[serde(default = "default_max_sessions")]
    max_sessions: usize,
    #[serde(default)]
    parameters: BTreeMap<String, String>,
    #[serde(default)]
    allowed_parameters: Vec<String>,
}

/// The names of the startup message that are not run-time parameters. The agent handles
/// them itself, so the rules cannot name them. Postgres compares them with their case.
pub(crate) const LOGIN_NAMES: [&str; 4] = ["user", "database", "options", "replication"];

/// Returns true if `name` is a valid parameter name: one or more parts with a `.` between
/// them. Each part starts with an ASCII letter or `_`, and has only ASCII letters, digits
/// and `_`.
pub(crate) fn is_parameter_name(name: &str) -> bool {
    name.split('.').all(|part| {
        part.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// The rules of the run-time parameters, checked, with each name in lowercase.
#[derive(Debug)]
pub(crate) struct ParameterRules {
    /// The parameters that the agent sets.
    pub(crate) parameters: BTreeMap<String, String>,
    /// The parameters that the engine can set.
    pub(crate) allowed: BTreeSet<String>,
}

/// Checks the `parameters` and the `allowed_parameters` of the rules, and returns them
/// with each name in lowercase.
///
/// The agent calls it for the config file, and at each login for the rules that a host
/// gives in code. The error does not show a value, because an operator can write a secret
/// into the wrong field.
pub(crate) fn parameter_rules<'a>(
    parameters: impl IntoIterator<Item = (&'a String, &'a String)>,
    allowed: impl IntoIterator<Item = &'a String>,
) -> Result<ParameterRules, ConfigError> {
    let mut checked = BTreeMap::new();
    for (name, value) in parameters {
        let name = parameter_name(name, "parameters")?;
        if name == "client_encoding" {
            return Err(ConfigError::Invalid(
                "`parameters` cannot set `client_encoding`: the engine needs UTF8".into(),
            ));
        }
        if value.contains('\0') {
            return Err(ConfigError::Invalid(format!(
                "the value of {name:?} in `parameters` contains a zero byte"
            )));
        }
        if checked.insert(name.clone(), value.clone()).is_some() {
            return Err(ConfigError::Invalid(format!(
                "`parameters` has {name:?} more than one time"
            )));
        }
    }
    let allowed = allowed
        .into_iter()
        .map(|name| parameter_name(name, "allowed_parameters"))
        .collect::<Result<_, _>>()?;
    Ok(ParameterRules {
        parameters: checked,
        allowed,
    })
}

/// Checks a parameter name of the rules, and returns it in lowercase.
fn parameter_name(name: &str, field: &str) -> Result<String, ConfigError> {
    if !is_parameter_name(name) {
        return Err(ConfigError::Invalid(format!(
            "`{field}` has {name:?}, which is not a valid parameter name"
        )));
    }
    let name = name.to_ascii_lowercase();
    if LOGIN_NAMES.contains(&name.as_str()) || name.starts_with("_pq_") {
        return Err(ConfigError::Invalid(format!(
            "`{field}` has {name:?}, which the agent handles itself"
        )));
    }
    Ok(name)
}

/// Returns true if `name` looks like an environment variable name.
///
/// The name has 1 to 64 ASCII letters, digits and `_`. It does not start with a digit or with `dkr_`.
fn is_env_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
        && !name.starts_with("dkr_")
}

fn default_connections() -> usize {
    1
}

fn default_port() -> u16 {
    5432
}

fn default_max_sessions() -> usize {
    10
}
