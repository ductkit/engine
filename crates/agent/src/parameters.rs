//! The run-time parameters of a login: the parameters of the engine, checked against the
//! rules, and the parameters of the rules (section 8.3 of the design).

use std::collections::BTreeMap;

use crate::Rules;
use crate::config::{LOGIN_NAMES, is_parameter_name, parameter_rules};

/// The parameters that the engine can always set. `tokio-postgres` sends both.
const ALWAYS_ALLOWED: [&str; 2] = ["application_name", "client_encoding"];

/// The longest parameter name that a refusal shows.
const MAX_SHOWN_NAME: usize = 64;

/// Why the agent refuses the parameters of a login.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The rules do not permit a parameter or a switch. SQLSTATE `42501`.
    NotPermitted(String),
    /// The `options` text is not correct. SQLSTATE `22023`.
    Bad(String),
    /// The rules that the host gave are not valid. SQLSTATE `F0000`. The text is for the
    /// log of the agent, not for the engine.
    Rules(String),
}

impl Refusal {
    /// The SQLSTATE of the `ErrorResponse`.
    pub(crate) fn sqlstate(&self) -> &'static str {
        match self {
            Refusal::NotPermitted(_) => "42501",
            Refusal::Bad(_) => "22023",
            Refusal::Rules(_) => "F0000",
        }
    }

    /// The text of the `ErrorResponse`. It shows no value.
    pub(crate) fn message(&self) -> &str {
        match self {
            Refusal::NotPermitted(message) | Refusal::Bad(message) => message,
            Refusal::Rules(_) => "the rules of the agent are not valid",
        }
    }

    /// The text for the log of the agent. It shows no value.
    pub(crate) fn reason(&self) -> &str {
        match self {
            Refusal::NotPermitted(text) | Refusal::Bad(text) | Refusal::Rules(text) => text,
        }
    }
}

/// Returns the run-time parameters that the agent sends to Postgres, in their order.
///
/// The agent reads the parameters of the engine from `options` (`-c name=value`,
/// `-cname=value` and `--name=value`) and from the other parameters of the startup
/// message, in the order that Postgres uses: `options` first. It refuses a parameter that is
/// not in `rules.allowed_parameters`, in `rules.parameters` or in [`ALWAYS_ALLOWED`].
///
/// The list has the parameters of the engine first, without those of the rules, and then
/// the parameters of the rules. Postgres applies them in this order, so a value of the rules
/// comes last, also when the engine uses another name for the same parameter. The agent
/// sends each parameter as a separate parameter of the startup message, not in `options`.
/// So no text of the engine can change how Postgres reads the values of the rules.
pub(crate) fn login_parameters(
    params: &[(String, String)],
    rules: &Rules,
) -> Result<Vec<(String, String)>, Refusal> {
    let rules = parameter_rules(&rules.parameters, &rules.allowed_parameters)
        .map_err(|error| Refusal::Rules(error.to_string()))?;
    let mut engine = BTreeMap::new();
    let mut options = params.iter().filter(|(name, _)| name == "options");
    let first = options.next();
    if options.next().is_some() {
        return Err(Refusal::Bad(
            "the startup message has `options` more than one time".into(),
        ));
    }
    if let Some((_, options)) = first {
        engine.extend(parse_options(options)?);
    }
    for (name, value) in params {
        if !LOGIN_NAMES.contains(&name.as_str()) {
            engine.insert(name.to_ascii_lowercase(), value.clone());
        }
    }
    if let Some(name) = engine.keys().find(|name| {
        !ALWAYS_ALLOWED.contains(&name.as_str())
            && !rules.allowed.contains(*name)
            && !rules.parameters.contains_key(*name)
    }) {
        return Err(Refusal::NotPermitted(not_permitted(name)));
    }
    let mut list: Vec<_> = engine
        .into_iter()
        .filter(|(name, _)| !rules.parameters.contains_key(name))
        .collect();
    list.extend(rules.parameters);
    Ok(list)
}

/// Returns the text of a refusal for a parameter. The name comes from the engine, so the
/// text shows it only if it is a valid name that is not too long.
fn not_permitted(name: &str) -> String {
    if name.len() <= MAX_SHOWN_NAME && is_parameter_name(name) {
        format!("the agent does not permit the parameter \"{name}\"")
    } else {
        "the agent does not permit a parameter with a name that is not valid".into()
    }
}

/// Reads the run-time parameters of an `options` text.
///
/// Postgres splits the text at each space (the characters of C's `isspace` in the C
/// locale), and a backslash keeps the next character. The agent permits only the switches
/// `-c name=value`, `-cname=value` and `--name=value`. In these switches, Postgres reads
/// a name with no case, and `-` in a name as `_`.
fn parse_options(options: &str) -> Result<Vec<(String, String)>, Refusal> {
    let mut words = split_options(options).into_iter();
    let mut parameters = Vec::new();
    while let Some(word) = words.next() {
        let setting = if word == "-c" {
            words
                .next()
                .ok_or_else(|| Refusal::Bad("`-c` in `options` has no setting".into()))?
        } else if let Some(setting) = word.strip_prefix("--") {
            setting.to_string()
        } else if let Some(setting) = word.strip_prefix("-c") {
            setting.to_string()
        } else {
            return Err(Refusal::NotPermitted(
                "the agent permits only `-c name=value` and `--name=value` in `options`".into(),
            ));
        };
        let Some((name, value)) = setting.split_once('=') else {
            return Err(Refusal::Bad(
                "a setting in `options` has no `=` and no value".into(),
            ));
        };
        if name.is_empty() {
            return Err(Refusal::Bad("a setting in `options` has no name".into()));
        }
        parameters.push((
            name.to_ascii_lowercase().replace('-', "_"),
            value.to_string(),
        ));
    }
    Ok(parameters)
}

/// Splits an `options` text into words, as Postgres does (`pg_split_opts`).
fn split_options(options: &str) -> Vec<String> {
    let is_space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r');
    let mut words = Vec::new();
    let mut chars = options.chars().peekable();
    loop {
        while chars.next_if(|c| is_space(*c)).is_some() {}
        if chars.peek().is_none() {
            return words;
        }
        let mut word = String::new();
        while let Some(c) = chars.next() {
            if c == '\\' {
                // A backslash at the end keeps nothing.
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            } else if is_space(c) {
                break;
            } else {
                word.push(c);
            }
        }
        words.push(word);
    }
}
