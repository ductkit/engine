//! The Postgres settings of the sessions through the relay.

use std::collections::BTreeMap;

/// The names that are not run-time parameters that the engine can set: the names of the
/// login, which the agent handles, `client_encoding`, which `tokio-postgres` sets, and
/// `application_name`, which [`SessionConfig::with_application_name`] sets.
const RESERVED: [&str; 6] = [
    "user",
    "database",
    "options",
    "replication",
    "client_encoding",
    "application_name",
];

/// The Postgres settings of the sessions that [`RelayExt::connect`](crate::RelayExt::connect)
/// and the pool open.
///
/// The agent does the real login to Postgres, with its own host, port, user and password.
/// So the engine gives only the settings that it can change: the database, the application
/// name, and run-time parameters such as `statement_timeout` or `search_path`.
/// The agent sends these settings on to Postgres.
///
/// Each setting is checked when you set it, so a `SessionConfig` is always valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig {
    database: String,
    application_name: Option<String>,
    /// The run-time parameters, by their name in lowercase.
    parameters: BTreeMap<String, String>,
}

impl SessionConfig {
    /// Makes a config for `database`, with no application name and no parameters.
    pub fn new(database: impl Into<String>) -> Result<Self, SessionConfigError> {
        let database = database.into();
        if database.is_empty() {
            return Err(SessionConfigError::EmptyDatabase);
        }
        no_zero_byte(&database, "database name")?;
        Ok(SessionConfig {
            database,
            application_name: None,
            parameters: BTreeMap::new(),
        })
    }

    /// Sets the application name that Postgres shows, for example in `pg_stat_activity`.
    pub fn with_application_name(
        mut self,
        name: impl Into<String>,
    ) -> Result<Self, SessionConfigError> {
        let name = name.into();
        no_zero_byte(&name, "application name")?;
        self.application_name = Some(name);
        Ok(self)
    }

    /// Sets a run-time parameter of Postgres for each session, as `SET name = value` does.
    ///
    /// The name is not case sensitive, as in Postgres. If the config already has the
    /// parameter, the new value replaces the old value. The name has one or more parts with a
    /// `.` between them (for a custom parameter such as `ductkit.run_id`). Each part starts
    /// with an ASCII letter or `_`, and has only ASCII letters, digits and `_`.
    /// The name cannot be a name of the login (`user`, `database`, `options`, `replication`,
    /// `_pq_…`), `client_encoding` or `application_name`. The value can have any character
    /// except a zero byte. If Postgres does not know the
    /// parameter, or does not let the user of the agent set it, the login fails.
    pub fn with_parameter(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, SessionConfigError> {
        let name = name.into();
        let value = value.into();
        let valid = name.split('.').all(|part| {
            part.bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        if !valid {
            return Err(SessionConfigError::ParameterName(name));
        }
        let lowercase = name.to_ascii_lowercase();
        if RESERVED.contains(&lowercase.as_str()) || lowercase.starts_with("_pq_") {
            return Err(SessionConfigError::Reserved(name));
        }
        no_zero_byte(&value, "parameter value")?;
        self.parameters.insert(lowercase, value);
        Ok(self)
    }

    /// The database.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// The application name, if it is set.
    pub fn application_name(&self) -> Option<&str> {
        self.application_name.as_deref()
    }

    /// The run-time parameters, by name in lowercase, in the order of the names.
    pub fn parameters(&self) -> impl Iterator<Item = (&str, &str)> {
        self.parameters
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Returns the Postgres `options` text for the parameters, or `None` if there are none.
    ///
    /// Postgres splits the text at each space, and a backslash keeps the next character.
    /// So each space and each backslash in a value gets a backslash before it.
    pub(crate) fn options(&self) -> Option<String> {
        if self.parameters.is_empty() {
            return None;
        }
        let mut options = String::new();
        for (name, value) in &self.parameters {
            if !options.is_empty() {
                options.push(' ');
            }
            options.push_str("-c ");
            options.push_str(name);
            options.push('=');
            for c in value.chars() {
                // The characters for which C's `isspace` is true, and the backslash.
                if matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r' | '\\') {
                    options.push('\\');
                }
                options.push(c);
            }
        }
        Some(options)
    }
}

fn no_zero_byte(text: &str, what: &'static str) -> Result<(), SessionConfigError> {
    if text.contains('\0') {
        return Err(SessionConfigError::ZeroByte(what));
    }
    Ok(())
}

/// A setting of a [`SessionConfig`] that is not valid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionConfigError {
    /// The database name is empty.
    #[error("the database name is empty")]
    EmptyDatabase,
    /// A setting contains a zero byte, which the Postgres protocol cannot send.
    #[error("the {0} contains a zero byte")]
    ZeroByte(&'static str),
    /// A parameter name is not valid. It must have one or more parts with a `.` between
    /// them. Each part starts with an ASCII letter or `_`, and has only ASCII letters,
    /// digits and `_`.
    #[error(
        "the parameter name {0:?} is not valid: use parts of ASCII letters, digits and '_' that \
         start with a letter or '_', with a '.' between the parts"
    )]
    ParameterName(String),
    /// The name is not a run-time parameter that the engine can set: a name of the login
    /// (`user`, `database`, `options`, `replication`, `_pq_…`), `client_encoding` (which
    /// `tokio-postgres` sets), or `application_name` (use
    /// [`SessionConfig::with_application_name`]).
    #[error("the parameter {0:?} is not a run-time parameter that the engine can set")]
    Reserved(String),
}
