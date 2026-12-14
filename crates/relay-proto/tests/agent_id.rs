#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_relay_proto::AgentId;

fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[test]
fn generate_makes_agt_and_32_lowercase_hex() {
    let id = AgentId::generate();
    let hex = id.0.strip_prefix("agt_").expect("prefix agt_");
    assert_eq!(hex.len(), 32);
    assert!(is_lower_hex(hex), "{id}");
}

#[test]
fn generate_makes_different_ids() {
    assert_ne!(AgentId::generate(), AgentId::generate());
}

#[test]
fn display_and_serde_use_the_plain_string() {
    let id = AgentId("agt_0123".to_string());
    assert_eq!(id.to_string(), "agt_0123");
    assert_eq!(serde_json::to_string(&id).unwrap(), "\"agt_0123\"");
    let back: AgentId = serde_json::from_str("\"agt_0123\"").unwrap();
    assert_eq!(back, id);
}
