//! Tests of `SessionConfig`: the Postgres settings of the sessions through the relay.

use ductkit_relay_pool::{SessionConfig, SessionConfigError};

#[test]
fn a_new_config_has_only_the_database() {
    let config = SessionConfig::new("app").unwrap();
    assert_eq!(config.database(), "app");
    assert_eq!(config.application_name(), None);
    assert_eq!(config.parameters().count(), 0);
}

#[test]
fn the_config_keeps_the_application_name_and_the_parameters() {
    let config = SessionConfig::new("app")
        .unwrap()
        .with_application_name("ductkit sync")
        .unwrap()
        .with_parameter("statement_timeout", "5s")
        .unwrap()
        .with_parameter("search_path", "sync, public")
        .unwrap();
    assert_eq!(config.application_name(), Some("ductkit sync"));
    assert_eq!(
        config.parameters().collect::<Vec<_>>(),
        [("search_path", "sync, public"), ("statement_timeout", "5s")]
    );
}

#[test]
fn a_parameter_name_is_not_case_sensitive_and_the_last_value_wins() {
    let config = SessionConfig::new("app")
        .unwrap()
        .with_parameter("Statement_Timeout", "5s")
        .unwrap()
        .with_parameter("statement_timeout", "10s")
        .unwrap();
    assert_eq!(
        config.parameters().collect::<Vec<_>>(),
        [("statement_timeout", "10s")]
    );
    let other = SessionConfig::new("app")
        .unwrap()
        .with_parameter("STATEMENT_TIMEOUT", "10s")
        .unwrap();
    assert_eq!(config, other);
}

#[test]
fn a_custom_parameter_name_with_a_dot_is_valid() {
    let config = SessionConfig::new("app")
        .unwrap()
        .with_parameter("ductkit.run_id", "42")
        .unwrap();
    assert_eq!(
        config.parameters().collect::<Vec<_>>(),
        [("ductkit.run_id", "42")]
    );
}

#[test]
fn an_empty_database_is_not_valid() {
    assert_eq!(
        SessionConfig::new(""),
        Err(SessionConfigError::EmptyDatabase)
    );
}

#[test]
fn a_zero_byte_is_not_valid_in_any_setting() {
    assert_eq!(
        SessionConfig::new("a\0b"),
        Err(SessionConfigError::ZeroByte("database name"))
    );
    let config = SessionConfig::new("app").unwrap();
    assert_eq!(
        config.clone().with_application_name("a\0b"),
        Err(SessionConfigError::ZeroByte("application name"))
    );
    assert_eq!(
        config.with_parameter("search_path", "a\0b"),
        Err(SessionConfigError::ZeroByte("parameter value"))
    );
}

#[test]
fn a_parameter_name_with_other_characters_is_not_valid() {
    for name in [
        "",
        "statement timeout",
        "a=b",
        "a-b",
        "a\\b",
        "a\0b",
        "\u{e9}",
        "1a",
        ".a",
        "a.",
        "a..b",
        "a.1b",
    ] {
        let result = SessionConfig::new("app").unwrap().with_parameter(name, "1");
        assert_eq!(
            result,
            Err(SessionConfigError::ParameterName(name.to_string())),
            "{name:?}"
        );
    }
}

#[test]
fn the_errors_name_the_problem() {
    assert_eq!(
        SessionConfigError::ParameterName("a=b".into()).to_string(),
        "the parameter name \"a=b\" is not valid: use parts of ASCII letters, digits and '_' \
         that start with a letter or '_', with a '.' between the parts"
    );
    assert_eq!(
        SessionConfigError::ZeroByte("database name").to_string(),
        "the database name contains a zero byte"
    );
}

/// These names are not run-time parameters that the engine can set: the agent handles the
/// names of the login, `tokio-postgres` sets `client_encoding`, and
/// `with_application_name` sets the application name.
#[test]
fn a_name_that_the_engine_cannot_set_is_not_valid() {
    for name in [
        "user",
        "Database",
        "options",
        "replication",
        "_pq_.x",
        "client_encoding",
        "Application_Name",
    ] {
        let result = SessionConfig::new("app").unwrap().with_parameter(name, "1");
        assert_eq!(
            result,
            Err(SessionConfigError::Reserved(name.to_string())),
            "{name:?}"
        );
    }
    assert_eq!(
        SessionConfigError::Reserved("user".into()).to_string(),
        "the parameter \"user\" is not a run-time parameter that the engine can set"
    );
}
