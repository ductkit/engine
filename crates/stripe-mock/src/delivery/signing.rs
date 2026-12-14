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
    header(t, body, secrets, false)
}

/// As `sign`, but every `v1` is wrong (its first byte inverted), so none verifies: the
/// invalid-signature fault.
pub(crate) fn sign_wrongly(t: i64, body: &[u8], secrets: &[String]) -> String {
    header(t, body, secrets, true)
}

fn header(t: i64, body: &[u8], secrets: &[String], wrong: bool) -> String {
    let mut header = format!("t={t}");
    for secret in secrets {
        let mut bytes = mac(secret, t, body).finalize().into_bytes();
        if wrong {
            bytes[0] ^= 0xff;
        }
        header.push_str(",v1=");
        header.push_str(&hex::encode(bytes));
    }
    header
}

/// Verifies a `Stripe-Signature` header with the rule of Stripe's official libraries
/// (stripe-node's and stripe-python's checks, as we know them; not re-read here):
///
/// - the header must hold a `t` that parses as an integer and at least one `v1`; other keys,
///   such as `v0`, are ignored;
/// - some `v1` must be the HMAC-SHA256 of `"{t}.{body}"` under `secret`, compared in
///   constant time; others may be anything;
/// - only an old `t` is refused: one more than `tolerance` before `now_unix`. A `t` exactly
///   `tolerance` old passes, a `t` in the future passes, and a zero `tolerance` turns the
///   age check off.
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
    if tolerance > 0 && now_unix.saturating_sub(t) > tolerance {
        return false;
    }
    signatures.iter().any(|sig| {
        hex::decode(sig).is_ok_and(|bytes| mac(secret, t, body).verify_slice(&bytes).is_ok())
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    const FIVE_MINUTES: Duration = Duration::from_secs(300);
    const T: i64 = 1_700_000_000;
    const BODY: &[u8] = br#"{"a":1}"#;

    fn header(secrets: &[&str]) -> String {
        let secrets: Vec<String> = secrets.iter().map(|s| s.to_string()).collect();
        sign(T, BODY, &secrets)
    }

    fn ok(secret: &str, header: &str, tolerance: Duration, now: i64) -> bool {
        verify_signature(secret, header, BODY, tolerance, now)
    }

    #[test]
    fn several_v1_of_which_one_matches() {
        let h = header(&["whsec_new", "whsec_old"]);
        assert!(h.starts_with("t=1700000000,v1="), "{h}");
        assert_eq!(h.matches("v1=").count(), 2);
        assert!(ok("whsec_new", &h, FIVE_MINUTES, T));
        assert!(ok("whsec_old", &h, FIVE_MINUTES, T));
        assert!(!ok("whsec_x", &h, FIVE_MINUTES, T));
        assert!(!verify_signature(
            "whsec_new",
            &h,
            br#"{"a":2}"#,
            FIVE_MINUTES,
            T
        ));
        // A bad v1 beside a good one does not matter; v0 and unknown keys are ignored.
        let mixed = format!(
            "t={T},v1=00ff,v1=zz,v0=junk,x=y,{}",
            &h[h.find("v1=").unwrap()..]
        );
        assert!(ok("whsec_new", &mixed, FIVE_MINUTES, T));
    }

    #[test]
    fn only_an_old_timestamp_is_refused() {
        let h = header(&["whsec_new"]);
        // Exactly at the tolerance passes; one second older does not.
        assert!(ok("whsec_new", &h, FIVE_MINUTES, T + 300));
        assert!(!ok("whsec_new", &h, FIVE_MINUTES, T + 301));
        // A timestamp in the future passes, however far.
        assert!(ok("whsec_new", &h, FIVE_MINUTES, T - 301));
        assert!(ok("whsec_new", &h, FIVE_MINUTES, T - 86_400));
        // A zero tolerance turns the age check off.
        assert!(ok("whsec_new", &h, Duration::ZERO, T + 86_400));
        assert!(!ok("whsec_x", &h, Duration::ZERO, T + 86_400));
    }

    #[test]
    fn malformed_headers_are_refused() {
        let h = header(&["whsec_new"]);
        let v1 = &h[h.find(",v1=").unwrap()..];
        for bad in [
            String::new(),
            "garbage".to_string(),
            format!("t={T}"),
            format!("t={T},v0=abc"),
            format!("t=soon{v1}"),
            v1.trim_start_matches(',').to_string(),
            format!("t={T},v1=zz"),
        ] {
            assert!(!ok("whsec_new", &bad, FIVE_MINUTES, T), "{bad:?}");
        }
    }

    #[test]
    fn a_wrong_signature_keeps_t_and_never_verifies() {
        let secrets = vec!["whsec_new".to_string(), "whsec_old".to_string()];
        let h = sign_wrongly(T, BODY, &secrets);
        assert!(h.starts_with("t=1700000000,v1="), "{h}");
        assert_eq!(h.matches("v1=").count(), 2);
        assert_ne!(h, sign(T, BODY, &secrets));
        for secret in &secrets {
            assert!(!ok(secret, &h, FIVE_MINUTES, T));
            assert!(!ok(secret, &h, Duration::ZERO, T));
        }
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
