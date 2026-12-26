//! The classic X25519 age keys that every Reliaburger seal uses.
//!
//! age 0.13 deprecates X25519 keys in favour of post-quantum ones
//! (`age1pq1...`). We keep X25519 on purpose: every sealed secret, root CA
//! backup and export key an operator holds is X25519, and a file sealed to a
//! post-quantum recipient can't be opened by an older age release. Moving to
//! post-quantum keys is a format change of its own, and the maintainer's
//! call (#2568). Until then, this module is the one place that names the
//! deprecated API, so the rest of the code builds with deprecation warnings
//! denied.

// The whole module exists to use the deprecated classic API deliberately.
#![allow(deprecated)]

/// Generate a new X25519 age identity (`AGE-SECRET-KEY-1...`).
pub fn generate_identity() -> age::x25519::Identity {
    age::x25519::Identity::generate()
}

/// Parse an X25519 age public key (`age1...`).
pub fn parse_recipient(text: &str) -> Result<age::x25519::Recipient, &'static str> {
    text.parse()
}

#[cfg(test)]
mod tests {
    use age::secrecy::ExposeSecret as _;

    use super::*;

    #[test]
    fn a_generated_identity_round_trips_through_its_text_forms() {
        let identity = generate_identity();
        let public = identity.to_public().to_string();
        assert!(public.starts_with("age1") && !public.starts_with("age1pq1"));
        assert_eq!(parse_recipient(&public).unwrap().to_string(), public);
        let secret = identity.to_string();
        let parsed: age::x25519::Identity = secret.expose_secret().parse().unwrap();
        assert_eq!(parsed.to_public().to_string(), public);
    }

    #[test]
    fn parse_recipient_refuses_what_isnt_a_lowercase_x25519_key() {
        let public = generate_identity().to_public().to_string();
        assert!(parse_recipient(&public.to_uppercase()).is_err());
        assert!(parse_recipient("age1notakey").is_err());
        assert!(parse_recipient("").is_err());
    }
}
