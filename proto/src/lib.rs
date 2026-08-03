//! Ids derived from secret keys, and the validation that keeps them well-formed.
//!
//! An id is `hex(argon2id(key))`: one-way, memory-hard, and safe to publish. The holder
//! of the key can prove ownership by presenting it; nobody can go the other way, so an
//! id is fine in a config file, an allow-list, or a URL.
//!
//! The mechanism is modelled on shellglass's `proto.rs`, deliberately **copied rather
//! than shared**: different salt domains mean the same secret yields a different id in
//! each system, so a key reused across the two cannot be linked, and neither project can
//! break the other's ids by changing its own.

use std::fmt::Write as _;

use anyhow::{Result, bail};
use argon2::Argon2;

/// Push keys: the capability to broadcast at a registered slug.
const PUSH_SALT: &[u8] = b"discosnoop/push-id/v1";
/// Management-API keys. Its own domain so one secret used for both purposes yields two
/// unrelated ids — an API key leaking must not imply a push capability.
const API_SALT: &[u8] = b"discosnoop/api-id/v1";

/// `hex(argon2id(key))` in a salt domain, 64 lowercase hex chars.
///
/// `ext` is the optional per-deployment salt extension (`--id-salt`), appended to the
/// domain as `<domain>/<ext>`. It makes the same secret yield different ids on
/// differently-salted servers, which de-amortizes precomputed dictionaries over weak
/// keys and unlinks a reused key across deployments. An EMPTY extension appends nothing,
/// so ids derived before the option existed stay byte-identical.
///
/// The extension is a must-match parameter of the id ecosystem, **not a secret**: every
/// side deriving ids for a server must agree with it, or pushes are rejected and printed
/// ids are wrong. Changing it invalidates every registered id — which is also a
/// deliberate revocation lever.
///
/// Cost is paid once per connection or request, never per audio frame.
fn derive_id(key: &str, salt: &[u8], ext: &str) -> String {
    let salted;
    let salt = if ext.is_empty() {
        salt
    } else {
        salted = [salt, b"/", ext.as_bytes()].concat();
        &salted
    };
    let mut out = [0u8; 32];
    Argon2::default()
        .hash_password_into(key.as_bytes(), salt, &mut out)
        .expect("argon2id with a fixed valid salt and output length cannot fail");
    out.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The push id for a key — what an admin allow-lists, and what `/push` checks.
pub fn push_id(key: &str) -> String {
    push_id_ext(key, "")
}

/// [`push_id`] with a per-deployment salt extension (see [`derive_id`]).
pub fn push_id_ext(key: &str, ext: &str) -> String {
    derive_id(key, PUSH_SALT, ext)
}

/// The API id for a management key — what goes in `--api-allow`.
pub fn api_id(key: &str) -> String {
    api_id_ext(key, "")
}

/// [`api_id`] with a per-deployment salt extension (see [`derive_id`]).
pub fn api_id_ext(key: &str, ext: &str) -> String {
    derive_id(key, API_SALT, ext)
}

/// An id must be exactly what the derivation emits. Checking turns a fat-fingered
/// paste, or a slug and id swapped round, into a clear error instead of an entry that
/// can never be pushed to.
pub fn validate_id(id: &str) -> Result<()> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        bail!("id must be 64 lowercase hex chars (from `print-id`), got {id:?}");
    }
    Ok(())
}

/// A slug is a URL path segment, so restrict it to unreserved URL characters and forbid
/// empty — keeping view URLs unambiguous and copy-safe.
pub fn validate_slug(slug: &str) -> Result<()> {
    if slug.is_empty() {
        bail!("slug must not be empty");
    }
    if !slug
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    {
        bail!("slug {slug:?} must be URL-safe: only letters, digits, and -._~");
    }
    Ok(())
}

/// Strip control characters and cap the length before printing an untrusted string to a
/// terminal or log — a slug can come from an API caller.
pub fn neuter(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(256).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Known answers. If a dependency bump silently changes Argon2's defaults, every
    // allow-listed id in every deployment becomes wrong; this fails first and loudly.
    const KEY: &str = "correct horse battery staple";
    const PUSH: &str = "bec0123e038190a967d557123fd73f2fda8e76031cf7f765379c4c546b8a9ccd";
    const API: &str = "3589745561801719eacc2ed52f335ad7ca73b7ac906d1140ff63c47e9e6581bb";

    #[test]
    fn ids_are_stable_and_domain_separated() {
        let push = push_id(KEY);
        let api = api_id(KEY);
        assert_eq!(push.len(), 64);
        validate_id(&push).unwrap();
        validate_id(&api).unwrap();
        assert_ne!(
            push, api,
            "one secret must not yield the same id in both domains"
        );
        assert_eq!(push, push_id(KEY), "derivation must be deterministic");
        assert_ne!(push, push_id("other key"));
        assert!(!push.contains(KEY), "id must never leak the key");
    }

    #[test]
    fn empty_extension_is_identical_to_no_extension() {
        // Ids minted before --id-salt existed must keep working untouched.
        assert_eq!(push_id(KEY), push_id_ext(KEY, ""));
        assert_eq!(api_id(KEY), api_id_ext(KEY, ""));
        // A non-empty one must actually change the answer, in both domains.
        assert_ne!(push_id(KEY), push_id_ext(KEY, "sl0p"));
        assert_ne!(api_id(KEY), api_id_ext(KEY, "sl0p"));
        // ...and stay deterministic.
        assert_eq!(push_id_ext(KEY, "sl0p"), push_id_ext(KEY, "sl0p"));
        assert_ne!(push_id_ext(KEY, "sl0p"), push_id_ext(KEY, "other"));
    }

    #[test]
    fn known_answers() {
        assert_eq!(push_id(KEY), PUSH, "push id derivation changed");
        assert_eq!(api_id(KEY), API, "api id derivation changed");
    }

    #[test]
    fn validation_rejects_the_likely_mistakes() {
        assert!(validate_id("").is_err());
        assert!(validate_id("doskop").is_err(), "a slug is not an id");
        assert!(validate_id(&"A".repeat(64)).is_err(), "uppercase hex");
        assert!(validate_id(&"g".repeat(64)).is_err(), "non-hex letters");
        assert!(validate_id(&"a".repeat(63)).is_err());

        validate_slug("doskop").unwrap();
        validate_slug(&push_id(KEY)).unwrap(); // the default slug IS an id
        assert!(validate_slug("").is_err());
        assert!(validate_slug("a/b").is_err(), "path separator");
        assert!(validate_slug("a b").is_err());
    }

    #[test]
    fn neuter_strips_control_characters() {
        assert_eq!(neuter("ok\x1b[31mred"), "ok[31mred");
        assert_eq!(neuter(&"x".repeat(400)).len(), 256);
    }
}
