//! The `Stripe-Signature` header (F.10): `t=<unix seconds>,v1=<hex HMAC-SHA256 of
//! "{t}.{body}">`, one `v1` per secret that signs.

use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

fn mac(secret: &str, t: i64, body: &[u8]) -> HmacSha256 {
    let mut m = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    m.update(t.to_string().as_bytes());
    m.update(b".");
    m.update(body);
    m
}

/// The header value for `body` signed at `t` by each of `secrets`, in their order.
pub(crate) fn sign(t: i64, body: &[u8], secrets: &[String]) -> String {
    let mut header = format!("t={t}");
    for secret in secrets {
        header.push_str(",v1=");
        header.push_str(&hex::encode(mac(secret, t, body).finalize().into_bytes()));
    }
    header
}

/// Verifies a `Stripe-Signature` header as Stripe's libraries do: some `v1` is the HMAC of
/// `body` under `secret` (compared in constant time), and `t` is within `tolerance` of
/// `now_unix`. Other keys, such as `v0`, are ignored.
pub fn verify_signature(
    secret: &str,
    header: &str,
    body: &[u8],
    tolerance: Duration,
    now_unix: i64,
) -> bool {
    let mut t = None;
    let mut signatures = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => t = v.parse::<i64>().ok(),
            Some(("v1", v)) => signatures.push(v),
            _ => {}
        }
    }
    let Some(t) = t else { return false };
    let tolerance = i64::try_from(tolerance.as_secs()).unwrap_or(i64::MAX);
    if now_unix.abs_diff(t) > tolerance.unsigned_abs() {
        return false;
    }
    signatures.iter().any(|sig| {
        hex::decode(sig).is_ok_and(|bytes| mac(secret, t, body).verify_slice(&bytes).is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIVE_MINUTES: Duration = Duration::from_secs(300);

    #[test]
    fn sign_then_verify() {
        let secrets = ["whsec_new".to_string(), "whsec_old".to_string()];
        let h = sign(1_700_000_000, br#"{"a":1}"#, &secrets);
        assert!(h.starts_with("t=1700000000,v1="), "{h}");
        assert_eq!(h.matches("v1=").count(), 2);
        for s in &secrets {
            assert!(verify_signature(
                s,
                &h,
                br#"{"a":1}"#,
                FIVE_MINUTES,
                1_700_000_100
            ));
        }
        assert!(!verify_signature(
            "whsec_x",
            &h,
            br#"{"a":1}"#,
            FIVE_MINUTES,
            1_700_000_100
        ));
        assert!(!verify_signature(
            "whsec_new",
            &h,
            br#"{"a":2}"#,
            FIVE_MINUTES,
            1_700_000_100
        ));
        // Outside the tolerance, either way.
        assert!(!verify_signature(
            "whsec_new",
            &h,
            br#"{"a":1}"#,
            FIVE_MINUTES,
            1_700_000_301
        ));
        assert!(!verify_signature(
            "whsec_new",
            &h,
            br#"{"a":1}"#,
            FIVE_MINUTES,
            1_699_999_699
        ));
        assert!(verify_signature(
            "whsec_new",
            &format!("{h},v0=junk,x=y"),
            br#"{"a":1}"#,
            FIVE_MINUTES,
            1_700_000_000
        ));
        assert!(!verify_signature(
            "whsec_new",
            "garbage",
            b"",
            FIVE_MINUTES,
            0
        ));
        assert!(!verify_signature(
            "whsec_new",
            "t=1,v1=zz",
            b"",
            FIVE_MINUTES,
            1
        ));
    }

    #[test]
    fn known_vector() {
        // HMAC-SHA256 under "secret" of "1.{}", computed independently (Python's hmac).
        assert_eq!(
            sign(1, b"{}", &["secret".to_string()]),
            "t=1,v1=1122767b193110cfec322b6f199b599edbf608ed087f2d27afb0b97d99523908"
        );
    }
}
