#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_relay_proto::{
    AgentAuthKey, ChannelKey, EngineAuthKey, Token, TokenError, verify_auth_key,
};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};

const ID: &str = "0123456789abcdef";
const SECRET: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

fn fixed() -> Token {
    Token::parse(&format!("dkr_{ID}_{SECRET}")).unwrap()
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn expected(info: &[u8]) -> [u8; 32] {
    let secret = hex::decode(SECRET).unwrap();
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(None, &secret)
        .expand(info, &mut out)
        .unwrap();
    out
}

#[test]
fn generate_makes_the_text_form() {
    let token = Token::generate();
    let text = token.to_string();
    let rest = text.strip_prefix("dkr_").unwrap();
    let (id, secret) = rest.split_once('_').unwrap();
    assert_eq!(id, token.id());
    assert_eq!(id.len(), 16);
    assert!(is_lower_hex(id));
    assert_eq!(secret.len(), 64);
    assert!(is_lower_hex(secret));
}

#[test]
fn generate_makes_different_tokens() {
    assert_ne!(Token::generate().to_string(), Token::generate().to_string());
}

#[test]
fn parse_and_display_round_trip() {
    let token = Token::generate();
    let again = Token::parse(&token.to_string()).unwrap();
    assert_eq!(again.to_string(), token.to_string());
    assert_eq!(again.id(), token.id());
    assert_eq!(
        again.channel_key().as_bytes(),
        token.channel_key().as_bytes()
    );
    let fixed = fixed();
    assert_eq!(fixed.id(), ID);
    assert_eq!(fixed.to_string(), format!("dkr_{ID}_{SECRET}"));
    assert_eq!(
        format!("dkr_{ID}_{SECRET}").parse::<Token>().unwrap().id(),
        ID
    );
}

#[test]
fn parse_refuses_bad_text() {
    let cases = [
        (format!("dkx_{ID}_{SECRET}"), TokenError::MissingPrefix),
        (format!("{ID}_{SECRET}"), TokenError::MissingPrefix),
        (format!("dkr_{ID}{SECRET}"), TokenError::MissingSeparator),
        (format!("dkr_0123456789abcde_{SECRET}"), TokenError::BadId),
        (format!("dkr_0123456789abcdef0_{SECRET}"), TokenError::BadId),
        (format!("dkr_0123456789ABCDEF_{SECRET}"), TokenError::BadId),
        (format!("dkr_0123456789abcdeg_{SECRET}"), TokenError::BadId),
        (format!("dkr_{ID}_{}", &SECRET[1..]), TokenError::BadSecret),
        (format!("dkr_{ID}_{SECRET}0"), TokenError::BadSecret),
        (
            format!("dkr_{ID}_{}", SECRET.to_uppercase()),
            TokenError::BadSecret,
        ),
        (format!("dkr_{ID}_{SECRET}_x"), TokenError::BadSecret),
        (format!(" dkr_{ID}_{SECRET}"), TokenError::MissingPrefix),
        (format!("dkr_{ID}_{SECRET} "), TokenError::BadSecret),
    ];
    for (text, error) in cases {
        assert_eq!(Token::parse(&text).unwrap_err(), error, "{text}");
    }
}

#[test]
fn keys_are_the_exact_hkdf_outputs() {
    let token = fixed();
    let agent = expected(b"ductkit-relay/1 agent-auth");
    let engine = expected(b"ductkit-relay/1 engine-auth");
    let channel = expected(b"ductkit-relay/1 channel");
    assert_eq!(token.agent_auth_key().to_hex(), hex::encode(agent));
    assert_eq!(token.engine_auth_key().to_hex(), hex::encode(engine));
    assert_eq!(token.channel_key().as_bytes(), &channel);
    assert_ne!(agent, engine);
    assert_ne!(agent, channel);
}

#[test]
fn auth_key_hash_is_sha256_of_the_32_bytes() {
    let token = fixed();
    let agent = expected(b"ductkit-relay/1 agent-auth");
    let hash: [u8; 32] = Sha256::digest(agent).into();
    assert_eq!(token.agent_auth_key().hash(), hash);
    let engine = expected(b"ductkit-relay/1 engine-auth");
    let hash: [u8; 32] = Sha256::digest(engine).into();
    assert_eq!(token.engine_auth_key().hash(), hash);
}

#[test]
fn auth_key_hex_round_trip_and_errors() {
    let key = fixed().agent_auth_key();
    let hex = key.to_hex();
    assert_eq!(hex.len(), 64);
    assert!(is_lower_hex(&hex));
    assert_eq!(AgentAuthKey::from_hex(&hex).unwrap().to_hex(), hex);
    assert_eq!(EngineAuthKey::from_hex(&hex).unwrap().to_hex(), hex);
    assert!(AgentAuthKey::from_hex(&hex.to_uppercase()).is_err());
    assert!(AgentAuthKey::from_hex(&hex[2..]).is_err());
    assert!(AgentAuthKey::from_hex(&format!("{hex}00")).is_err());
    assert_eq!(
        AgentAuthKey::from_bytes(expected(b"ductkit-relay/1 agent-auth")).to_hex(),
        hex
    );
}

#[test]
fn verify_auth_key_accepts_the_right_key_and_refuses_others() {
    let token = fixed();
    let hash = token.agent_auth_key().hash();
    assert!(verify_auth_key(&token.agent_auth_key().to_hex(), &hash));
    assert!(!verify_auth_key(&token.engine_auth_key().to_hex(), &hash));
    assert!(!verify_auth_key(
        &Token::generate().agent_auth_key().to_hex(),
        &hash
    ));
    let good = token.agent_auth_key().to_hex();
    assert!(!verify_auth_key(&good.to_uppercase(), &hash));
    assert!(!verify_auth_key(&good[..62], &hash));
    assert!(!verify_auth_key("", &hash));
    assert!(!verify_auth_key("not hex", &hash));
}

#[test]
fn channel_key_from_bytes_keeps_the_bytes() {
    let bytes = [7u8; 32];
    assert_eq!(ChannelKey::from_bytes(bytes).as_bytes(), &bytes);
}

#[test]
fn debug_does_not_show_values() {
    let token = fixed();
    let secret_parts = [
        SECRET.to_string(),
        token.agent_auth_key().to_hex(),
        token.engine_auth_key().to_hex(),
        hex::encode(token.channel_key().as_bytes()),
    ];
    let outputs = [
        format!("{token:?}"),
        format!("{:?}", token.agent_auth_key()),
        format!("{:?}", token.engine_auth_key()),
        format!("{:?}", token.channel_key()),
        format!("{token:#?}"),
    ];
    for output in &outputs {
        for part in &secret_parts {
            // No 8 characters of a value appear in the output.
            for window in part.as_bytes().windows(8) {
                let window = std::str::from_utf8(window).unwrap();
                assert!(!output.contains(window), "{output} shows {window}");
            }
        }
    }
}
