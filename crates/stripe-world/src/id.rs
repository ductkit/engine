//! Stripe-style IDs.

use crate::rng::SimRng;

const ALNUM: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// `prefix` followed by `len` characters from `[A-Za-z0-9]`.
pub fn new_id(rng: &mut SimRng, prefix: &str, len: usize) -> String {
    let mut s = String::with_capacity(prefix.len() + len);
    s.push_str(prefix);
    for _ in 0..len {
        s.push(ALNUM[rng.below(62) as usize] as char);
    }
    s
}

/// A Stripe account ID: `acct_` plus 16 alphanumerics.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct AccountId(String);

impl AccountId {
    const PREFIX: &'static str = "acct_";
    const SUFFIX_LEN: usize = 16;

    pub fn parse(s: &str) -> Option<AccountId> {
        let rest = s.strip_prefix(Self::PREFIX)?;
        (rest.len() == Self::SUFFIX_LEN && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
            .then(|| AccountId(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// In config files, the ID string; a malformed one is refused.
impl<'de> serde::Deserialize<'de> for AccountId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<AccountId, D::Error> {
        let s = String::deserialize(d)?;
        AccountId::parse(&s).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "`{s}` is no account ID: expected acct_ and 16 letters or digits"
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;
    use crate::rng::RngStreams;

    #[test]
    fn account_id_rejects_bad_shapes() {
        assert_eq!(AccountId::parse("acct_short"), None);
        assert_eq!(AccountId::parse("cus_1234567890abcdef"), None);
        assert_eq!(AccountId::parse("acct_1234567890abcde!"), None);
        assert_eq!(AccountId::parse("acct_1234567890abcdefg"), None);
        let ok = AccountId::parse("acct_1234567890abcdef").unwrap();
        assert_eq!(ok.as_str(), "acct_1234567890abcdef");
    }

    #[test]
    fn new_id_has_prefix_and_alphanumerics() {
        let mut rng = RngStreams::new(1).stream("id");
        let id = new_id(&mut rng, "acct_", 16);
        assert!(AccountId::parse(&id).is_some());
        assert_eq!(new_id(&mut rng, "cus_", 14).len(), 18);
    }
}
