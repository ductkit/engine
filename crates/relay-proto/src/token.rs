//! The token and the keys that HKDF-SHA256 makes from it (section 7.1 of the design).

use std::fmt;
use std::str::FromStr;

use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// The prefix of the text form of a token.
const PREFIX: &str = "dkr_";
/// The `info` string of the agent auth key.
const AGENT_AUTH_INFO: &[u8] = b"ductkit-relay/1 agent-auth";
/// The `info` string of the engine auth key.
const ENGINE_AUTH_INFO: &[u8] = b"ductkit-relay/1 engine-auth";
/// The `info` string of the channel key.
const CHANNEL_INFO: &[u8] = b"ductkit-relay/1 channel";

/// A relay token: a public ID and a 32-byte random secret.
///
/// The text form is `dkr_<token_id>_<secret>`. `Display` writes it.
/// `Debug` shows the ID but not the secret.
#[derive(Clone)]
pub struct Token {
    id: String,
    secret: [u8; 32],
}

/// The error for a token text that is not correct.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// The text does not start with `dkr_`.
    #[error("the token does not start with `dkr_`")]
    MissingPrefix,
    /// The text has no `_` between the token ID and the secret.
    #[error("the token has no `_` after the token ID")]
    MissingSeparator,
    /// The token ID is not 16 lowercase hexadecimal characters.
    #[error("the token ID is not 16 lowercase hexadecimal characters")]
    BadId,
    /// The secret is not 64 lowercase hexadecimal characters.
    #[error("the token secret is not 64 lowercase hexadecimal characters")]
    BadSecret,
}

/// The error for an auth key text that is not 64 lowercase hexadecimal characters.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the auth key is not 64 lowercase hexadecimal characters")]
pub struct KeyError;

impl Token {
    /// Makes a new token with a random ID and a random secret.
    pub fn generate() -> Self {
        Token {
            id: hex::encode(crate::random_bytes::<8>()),
            secret: crate::random_bytes::<32>(),
        }
    }

    /// Reads a token from its text form `dkr_<token_id>_<secret>`.
    pub fn parse(text: &str) -> Result<Self, TokenError> {
        let rest = text.strip_prefix(PREFIX).ok_or(TokenError::MissingPrefix)?;
        let (id, secret) = rest.split_once('_').ok_or(TokenError::MissingSeparator)?;
        decode_lower_hex::<8>(id).ok_or(TokenError::BadId)?;
        let secret = decode_lower_hex::<32>(secret).ok_or(TokenError::BadSecret)?;
        Ok(Token {
            id: id.to_string(),
            secret,
        })
    }

    /// Returns the public token ID: 16 lowercase hexadecimal characters.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Makes the key that the agent uses to authenticate with the relay.
    pub fn agent_auth_key(&self) -> AgentAuthKey {
        AgentAuthKey(self.derive(AGENT_AUTH_INFO))
    }

    /// Makes the key that the relay client uses to authenticate with the relay service.
    pub fn engine_auth_key(&self) -> EngineAuthKey {
        EngineAuthKey(self.derive(ENGINE_AUTH_INFO))
    }

    /// Makes the key of the secure channel between the engine and the agent.
    pub fn channel_key(&self) -> ChannelKey {
        ChannelKey(self.derive(CHANNEL_INFO))
    }

    /// Makes one 32-byte key from the secret with HKDF-SHA256 and no salt.
    fn derive(&self, info: &[u8]) -> [u8; 32] {
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(None, &self.secret)
            .expand(info, &mut key)
            .expect("32 bytes is a correct HKDF-SHA256 output length");
        key
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PREFIX}{}_{}", self.id, hex::encode(self.secret))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Token")
            .field("id", &self.id)
            .field("secret", &HIDDEN)
            .finish()
    }
}

impl FromStr for Token {
    type Err = TokenError;

    fn from_str(text: &str) -> Result<Self, TokenError> {
        Token::parse(text)
    }
}

macro_rules! auth_key {
    ($name:ident, $what:literal) => {
        #[doc = concat!("The key that ", $what, " uses to authenticate with the relay.")]
        ///
        /// `Debug` does not show the value.
        #[derive(Clone)]
        pub struct $name([u8; 32]);

        impl $name {
            /// Makes the key from its 32 bytes.
            pub fn from_bytes(bytes: [u8; 32]) -> Self {
                $name(bytes)
            }

            /// Reads the key from 64 lowercase hexadecimal characters.
            pub fn from_hex(text: &str) -> Result<Self, KeyError> {
                decode_lower_hex::<32>(text).map($name).ok_or(KeyError)
            }

            /// Returns the key as 64 lowercase hexadecimal characters, for the hello frame.
            pub fn to_hex(&self) -> String {
                hex::encode(self.0)
            }

            /// Returns the SHA-256 hash of the 32 bytes of the key, for a token record.
            pub fn hash(&self) -> [u8; 32] {
                Sha256::digest(self.0).into()
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($name)).field(&HIDDEN).finish()
            }
        }
    };
}

auth_key!(AgentAuthKey, "the agent");
auth_key!(EngineAuthKey, "the relay client");

/// The key of the secure channel between the engine and the agent.
///
/// `Debug` does not show the value.
#[derive(Clone)]
pub struct ChannelKey([u8; 32]);

impl ChannelKey {
    /// Makes the key from its 32 bytes, for example from storage of the host.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        ChannelKey(bytes)
    }

    /// Returns the 32 bytes of the key, for example for storage of the host.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for ChannelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ChannelKey").field(&HIDDEN).finish()
    }
}

/// Checks the `auth_key` of a hello frame against the hash in a token record.
///
/// The text must be 64 lowercase hexadecimal characters. The comparison of the
/// hashes takes constant time.
pub fn verify_auth_key(auth_key_hex: &str, expected_hash: &[u8; 32]) -> bool {
    let Some(key) = decode_lower_hex::<32>(auth_key_hex) else {
        return false;
    };
    let hash: [u8; 32] = Sha256::digest(key).into();
    hash.ct_eq(expected_hash).into()
}

/// The `Debug` text for a hidden value.
struct Hidden;

/// The one `Hidden` value.
const HIDDEN: Hidden = Hidden;

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<hidden>")
    }
}

/// Reads exactly `N` bytes from `2 * N` lowercase hexadecimal characters.
fn decode_lower_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let lower = text
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if text.len() != 2 * N || !lower {
        return None;
    }
    let mut bytes = [0u8; N];
    hex::decode_to_slice(text, &mut bytes).ok()?;
    Some(bytes)
}
