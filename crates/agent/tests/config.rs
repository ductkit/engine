//! Tests for the TOML config of the agent (section 8.2 of the design).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::HashMap;
use std::path::PathBuf;

use ductkit_agent::{AgentConfig, ConfigError, SslMode};
use ductkit_relay_proto::Token;

/// Returns a lookup function that reads from a fixed map.
fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| map.get(name).cloned()
}

const FULL: &str = r#"
token_env = "DUCTKIT_AGENT_TOKEN"
connections = 3

[postgres]
host = "db.internal"
port = 6543
user = "ductkit_sync"
password_env = "DUCTKIT_PG_PASSWORD"
sslmode = "verify-full"
sslrootcert = "/etc/ductkit/ca.pem"

[rules]
databases = ["app", "reports"]
max_sessions = 4
"#;

#[test]
fn reads_each_field_and_resolves_the_secrets() {
    let token = Token::generate();
    let text = token.to_string();
    let config = AgentConfig::from_toml(
        FULL,
        env(&[
            ("DUCTKIT_AGENT_TOKEN", &text),
            ("DUCTKIT_PG_PASSWORD", "pw"),
        ]),
    )
    .unwrap();
    assert_eq!(config.token.id(), token.id());
    assert_eq!(
        config.token.channel_key().as_bytes(),
        token.channel_key().as_bytes()
    );
    assert_eq!(config.connections, 3);
    assert_eq!(config.postgres.host, "db.internal");
    assert_eq!(config.postgres.port, 6543);
    assert_eq!(config.postgres.user, "ductkit_sync");
    assert_eq!(config.postgres.password, "pw");
    assert_eq!(config.postgres.sslmode, SslMode::VerifyFull);
    assert_eq!(
        config.postgres.sslrootcert,
        Some(PathBuf::from("/etc/ductkit/ca.pem"))
    );
    assert_eq!(config.rules.databases, vec!["app", "reports"]);
    assert_eq!(config.rules.max_sessions, 4);
}

#[test]
fn uses_the_defaults() {
    let token = Token::generate().to_string();
    let text = r#"
token_env = "T"
[postgres]
host = "db"
user = "u"
password_env = "P"
sslmode = "disable"
[rules]
databases = ["app"]
"#;
    let config = AgentConfig::from_toml(text, env(&[("T", &token), ("P", "pw")])).unwrap();
    assert_eq!(config.connections, 1);
    assert_eq!(config.postgres.port, 5432);
    assert_eq!(config.postgres.sslrootcert, None);
    assert_eq!(config.rules.max_sessions, 10);
}

/// The operator must choose the TLS mode. So a connection with no TLS is never a default.
#[test]
fn refuses_a_config_with_no_sslmode() {
    let token = Token::generate().to_string();
    let text = r#"
token_env = "T"
[postgres]
host = "db"
user = "u"
password_env = "P"
[rules]
databases = ["app"]
"#;
    let error = AgentConfig::from_toml(text, env(&[("T", &token), ("P", "pw")])).unwrap_err();
    assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
    assert!(
        error.to_string().contains("missing field `sslmode`"),
        "{error}"
    );
}

#[test]
fn reads_each_sslmode() {
    let token = Token::generate().to_string();
    for (name, mode) in [
        ("disable", SslMode::Disable),
        ("prefer", SslMode::Prefer),
        ("require", SslMode::Require),
        ("verify-full", SslMode::VerifyFull),
    ] {
        let text = format!(
            "token_env = \"T\"\n[postgres]\nhost = \"db\"\nuser = \"u\"\npassword_env = \"P\"\nsslmode = \"{name}\"\n[rules]\ndatabases = []\n"
        );
        let config = AgentConfig::from_toml(&text, env(&[("T", &token), ("P", "pw")])).unwrap();
        assert_eq!(config.postgres.sslmode, mode, "{name}");
    }
}

#[test]
fn refuses_an_unknown_sslmode() {
    let token = Token::generate().to_string();
    let text = "token_env = \"T\"\n[postgres]\nhost = \"db\"\nuser = \"u\"\npassword_env = \"P\"\nsslmode = \"allow\"\n[rules]\ndatabases = []\n";
    let error = AgentConfig::from_toml(text, env(&[("T", &token), ("P", "pw")])).unwrap_err();
    assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
}

#[test]
fn refuses_a_missing_environment_variable() {
    let token = Token::generate().to_string();
    let error = AgentConfig::from_toml(FULL, env(&[("DUCTKIT_AGENT_TOKEN", &token)])).unwrap_err();
    match error {
        ConfigError::MissingEnv(field) => assert_eq!(field, "password_env"),
        other => panic!("unexpected error: {other:?}"),
    }
    let error = AgentConfig::from_toml(FULL, env(&[("DUCTKIT_PG_PASSWORD", "pw")])).unwrap_err();
    match error {
        ConfigError::MissingEnv(field) => assert_eq!(field, "token_env"),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn refuses_a_bad_token() {
    let error = AgentConfig::from_toml(
        FULL,
        env(&[
            ("DUCTKIT_AGENT_TOKEN", "not-a-token"),
            ("DUCTKIT_PG_PASSWORD", "pw"),
        ]),
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Token(_)), "{error:?}");
}

#[test]
fn refuses_zero_connections() {
    let token = Token::generate().to_string();
    let text = FULL.replace("connections = 3", "connections = 0");
    let error = AgentConfig::from_toml(
        &text,
        env(&[
            ("DUCTKIT_AGENT_TOKEN", &token),
            ("DUCTKIT_PG_PASSWORD", "pw"),
        ]),
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Invalid(_)), "{error:?}");
}

#[test]
fn refuses_an_unknown_field() {
    let token = Token::generate().to_string();
    let text = FULL.replace("max_sessions = 4", "max_session = 4");
    let error = AgentConfig::from_toml(
        &text,
        env(&[
            ("DUCTKIT_AGENT_TOKEN", &token),
            ("DUCTKIT_PG_PASSWORD", "pw"),
        ]),
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
}

#[test]
fn debug_output_hides_the_secrets() {
    let token = Token::generate();
    let text = token.to_string();
    let config = AgentConfig::from_toml(
        FULL,
        env(&[
            ("DUCTKIT_AGENT_TOKEN", &text),
            ("DUCTKIT_PG_PASSWORD", "very-secret-password"),
        ]),
    )
    .unwrap();
    let debug = format!("{config:?}");
    assert!(!debug.contains("very-secret-password"), "{debug}");
    let secret = text.rsplit('_').next().unwrap();
    assert!(!debug.contains(secret), "{debug}");
}

#[test]
fn refuses_a_max_sessions_that_is_too_large() {
    let token = Token::generate().to_string();
    let text = FULL.replace(
        "max_sessions = 4",
        &format!("max_sessions = {}", u64::MAX >> 3),
    );
    let error = AgentConfig::from_toml(
        &text,
        env(&[
            ("DUCTKIT_AGENT_TOKEN", &token),
            ("DUCTKIT_PG_PASSWORD", "pw"),
        ]),
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Invalid(_)), "{error:?}");
}

#[test]
fn refuses_zero_max_sessions() {
    let token = Token::generate().to_string();
    let text = FULL.replace("max_sessions = 4", "max_sessions = 0");
    let error = AgentConfig::from_toml(
        &text,
        env(&[
            ("DUCTKIT_AGENT_TOKEN", &token),
            ("DUCTKIT_PG_PASSWORD", "pw"),
        ]),
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Invalid(_)), "{error:?}");
}

#[test]
fn a_token_written_into_token_env_is_not_shown_in_the_error() {
    let token = Token::generate().to_string();
    let text = FULL.replace("\"DUCTKIT_AGENT_TOKEN\"", &format!("\"{token}\""));
    let error = AgentConfig::from_toml(&text, env(&[("DUCTKIT_PG_PASSWORD", "pw")])).unwrap_err();
    let message = error.to_string();
    assert!(!message.contains(&token), "{message}");
    assert!(!message.contains("dkr_"), "{message}");
    assert!(message.contains("token_env"), "{message}");
    assert!(message.contains("not a valid"), "{message}");
}

#[test]
fn a_password_written_into_password_env_is_not_shown_in_the_error() {
    let token = Token::generate().to_string();
    for password in ["hunter2 with spaces", "p@ss!", "1password", &"x".repeat(65)] {
        let text = FULL.replace("\"DUCTKIT_PG_PASSWORD\"", &format!("\"{password}\""));
        let error =
            AgentConfig::from_toml(&text, env(&[("DUCTKIT_AGENT_TOKEN", &token)])).unwrap_err();
        let message = error.to_string();
        assert!(!message.contains(password), "{message}");
        assert!(message.contains("password_env"), "{message}");
    }
}

#[test]
fn a_password_that_is_a_valid_variable_name_is_not_shown_in_the_error() {
    // The agent cannot tell a password from a variable name, so the error names only the field.
    let token = Token::generate().to_string();
    let text = FULL.replace("\"DUCTKIT_PG_PASSWORD\"", "\"hunter2\"");
    let error = AgentConfig::from_toml(&text, env(&[("DUCTKIT_AGENT_TOKEN", &token)])).unwrap_err();
    let message = texts(&error);
    assert!(!message.contains("hunter2"), "{message}");
    assert!(message.contains("password_env"), "{message}");
}

#[test]
fn a_missing_variable_is_reported_by_its_field() {
    let text = FULL.replace("\"DUCTKIT_AGENT_TOKEN\"", "\"_Token_2\"");
    let error = AgentConfig::from_toml(&text, env(&[("DUCTKIT_PG_PASSWORD", "pw")])).unwrap_err();
    assert!(
        matches!(&error, ConfigError::MissingEnv(field) if *field == "token_env"),
        "{error:?}"
    );
    assert!(error.to_string().contains("token_env"), "{error}");
}

/// Returns the `Display` and the `Debug` text of the error.
fn texts(error: &ConfigError) -> String {
    format!("{error} {error:?}")
}

#[test]
fn a_toml_error_does_not_show_the_line_of_the_file() {
    let token = Token::generate().to_string();
    let vars = [
        ("DUCTKIT_AGENT_TOKEN", token.as_str()),
        ("DUCTKIT_PG_PASSWORD", "pw"),
    ];
    let secrets = env(&vars);
    // An unknown field, and a syntax error.
    for line in ["password = \"hunter2\"", "password = \"hunter2"] {
        let text = FULL.replace("[postgres]\n", &format!("[postgres]\n{line}\n"));
        let error = AgentConfig::from_toml(&text, &secrets).unwrap_err();
        assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
        let texts = texts(&error);
        assert!(!texts.contains("hunter2"), "{texts}");
        // The `[postgres]` table starts on line 5, so the new line is line 6.
        assert!(texts.contains("line 6"), "{texts}");
        assert!(texts.contains("column"), "{texts}");
    }
}

#[test]
fn a_value_of_the_wrong_type_is_not_in_the_error() {
    let token = Token::generate().to_string();
    let vars = [
        ("DUCTKIT_AGENT_TOKEN", token.as_str()),
        ("DUCTKIT_PG_PASSWORD", "pw"),
    ];
    let secrets = env(&vars);
    // An operator writes a secret into a field of a different type.
    for (from, to, secret) in [
        ("port = 6543", "port = \"hunter2-secret\"", "hunter2-secret"),
        (
            "password_env = \"DUCTKIT_PG_PASSWORD\"",
            "password_env = 918273645",
            "918273645",
        ),
        ("connections = 3", "connections = 99.125", "99.125"),
        // The value holds the text that follows the value in the message.
        (
            "port = 6543",
            "port = \"pw, expected hunter4-secret\"",
            "hunter4-secret",
        ),
        (
            "sslmode = \"verify-full\"",
            "sslmode = \"hunter3-secret\"",
            "hunter3-secret",
        ),
    ] {
        let text = FULL.replacen(from, to, 1);
        let error = AgentConfig::from_toml(&text, &secrets).unwrap_err();
        assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
        let texts = texts(&error);
        assert!(!texts.contains(secret), "{texts}");
        // The error still tells the place and what is wrong.
        assert!(texts.contains("line"), "{texts}");
        assert!(texts.contains("expected"), "{texts}");
    }
}

/// Returns the config text with `rules` as the `[rules]` table.
fn with_rules(rules: &str) -> String {
    format!(
        "token_env = \"T\"\n[postgres]\nhost = \"db\"\nuser = \"u\"\npassword_env = \"P\"\nsslmode = \"disable\"\n[rules]\ndatabases = [\"app\"]\n{rules}"
    )
}

fn read_rules(rules: &str) -> Result<AgentConfig, ConfigError> {
    let token = Token::generate().to_string();
    AgentConfig::from_toml(&with_rules(rules), env(&[("T", &token), ("P", "pw")]))
}

#[test]
fn reads_the_parameters_and_the_allowed_parameters() {
    let config = read_rules(
        r#"allowed_parameters = ["statement_timeout", "Search_Path", "ductkit.run_id"]
[rules.parameters]
Default_Transaction_Read_Only = "on"
lock_timeout = "5s"
"#,
    )
    .unwrap();
    assert_eq!(
        config.rules.parameters.iter().collect::<Vec<_>>(),
        [
            (
                &"default_transaction_read_only".to_string(),
                &"on".to_string()
            ),
            (&"lock_timeout".to_string(), &"5s".to_string()),
        ]
    );
    assert_eq!(
        config.rules.allowed_parameters.iter().collect::<Vec<_>>(),
        ["ductkit.run_id", "search_path", "statement_timeout"]
    );
}

#[test]
fn the_parameters_and_the_allowed_parameters_are_empty_by_default() {
    let config = read_rules("").unwrap();
    assert!(config.rules.parameters.is_empty());
    assert!(config.rules.allowed_parameters.is_empty());
}

#[test]
fn refuses_a_parameter_name_that_is_not_valid() {
    for rules in [
        "allowed_parameters = [\"statement timeout\"]",
        "allowed_parameters = [\"\"]",
        "allowed_parameters = [\"a=b\"]",
        "allowed_parameters = [\"1a\"]",
        "allowed_parameters = [\"a..b\"]",
        "allowed_parameters = [\"a.\"]",
        "allowed_parameters = [\".a\"]",
        "[rules.parameters]\n\"a-b\" = \"1\"",
        "[rules.parameters]\n\"\" = \"1\"",
    ] {
        let error = read_rules(rules).unwrap_err();
        assert!(
            matches!(error, ConfigError::Invalid(_)),
            "{rules}: {error:?}"
        );
        assert!(
            error.to_string().contains("is not a valid parameter name"),
            "{error}"
        );
    }
}

/// These names are not run-time parameters of Postgres: the agent handles them itself.
#[test]
fn refuses_the_names_of_the_login() {
    for name in [
        "user",
        "database",
        "options",
        "replication",
        "_pq_.anything",
    ] {
        for rules in [
            format!("allowed_parameters = [\"{name}\"]"),
            format!("[rules.parameters]\n\"{name}\" = \"x\""),
        ] {
            let error = read_rules(&rules).unwrap_err();
            assert!(
                matches!(error, ConfigError::Invalid(_)),
                "{rules}: {error:?}"
            );
            assert!(error.to_string().contains("the agent handles"), "{error}");
        }
    }
}

/// The engine needs UTF-8, so the rules cannot change `client_encoding`.
#[test]
fn refuses_client_encoding_in_the_parameters() {
    let error = read_rules("[rules.parameters]\nclient_encoding = \"LATIN1\"").unwrap_err();
    assert!(matches!(error, ConfigError::Invalid(_)), "{error:?}");
    assert!(error.to_string().contains("client_encoding"), "{error}");
}

#[test]
fn refuses_a_parameter_value_with_a_zero_byte_and_does_not_show_it() {
    let error = read_rules("[rules.parameters]\nsearch_path = \"secret\\u0000value\"").unwrap_err();
    assert!(matches!(error, ConfigError::Invalid(_)), "{error:?}");
    assert!(error.to_string().contains("search_path"), "{error}");
    assert!(!error.to_string().contains("secret"), "{error}");
}

#[test]
fn refuses_a_parameter_that_is_in_the_parameters_two_times() {
    let error =
        read_rules("[rules.parameters]\nLock_Timeout = \"1s\"\nlock_timeout = \"2s\"").unwrap_err();
    assert!(matches!(error, ConfigError::Invalid(_)), "{error:?}");
    assert!(error.to_string().contains("more than one time"), "{error}");
    assert!(!error.to_string().contains("1s"), "{error}");
}

#[test]
fn the_default_rules_are_the_defaults_of_the_config_file() {
    let rules = ductkit_agent::Rules::default();
    let file = read_rules("").unwrap().rules;
    assert!(rules.databases.is_empty());
    assert_eq!(rules.max_sessions, file.max_sessions);
    assert_eq!(rules.parameters, file.parameters);
    assert_eq!(rules.allowed_parameters, file.allowed_parameters);
}
