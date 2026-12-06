//! Desktop-owned verifier shared with the managed daemon at startup.
use std::num::NonZeroU32;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const WEB_PASSWORD_ENV: &str = "LAUNCHER_WEB_PASSWORD_VERIFIER";
const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebPassword {
    salt: Uuid,
    digest: [u8; 32],
}

impl WebPassword {
    pub fn from_password(password: &str) -> Self {
        let salt = Uuid::new_v4();
        let mut digest = [0; 32];
        pbkdf2::derive(
            PBKDF2_HMAC_SHA256,
            ROUNDS,
            salt.as_bytes(),
            password.as_bytes(),
            &mut digest,
        );
        Self { salt, digest }
    }

    pub fn matches(&self, password: &str) -> bool {
        pbkdf2::verify(
            PBKDF2_HMAC_SHA256,
            ROUNDS,
            self.salt.as_bytes(),
            password.as_bytes(),
            &self.digest,
        )
        .is_ok()
    }
}

// A ticket signs the expiry and a per-login nonce. The password generation
// (fresh salt on every change) and a domain label bind the MAC to this use.
// The high-entropy daemon secret is never included in a browser ticket.
impl WebPassword {
    fn session_key(&self, daemon_secret: &str) -> hmac::Key {
        let key = hmac::Key::new(hmac::HMAC_SHA256, daemon_secret.as_bytes());
        let mut context = hmac::Context::with_key(&key);
        context.update(b"Launcher Web remembered login v1");
        context.update(self.salt.as_bytes());
        context.update(&self.digest);
        hmac::Key::new(hmac::HMAC_SHA256, context.sign().as_ref())
    }

    pub fn issue_session(&self, daemon_secret: &str, now: i64) -> String {
        let expires = now + 30 * 24 * 60 * 60;
        let mut ticket = expires.to_be_bytes().to_vec();
        ticket.extend_from_slice(Uuid::new_v4().as_bytes());
        let tag = hmac::sign(&self.session_key(daemon_secret), &ticket);
        ticket.extend_from_slice(tag.as_ref());
        URL_SAFE_NO_PAD.encode(ticket)
    }

    pub fn accepts_session(&self, daemon_secret: &str, candidate: &str, now: i64) -> bool {
        // 8 expiry bytes + 16 nonce bytes + 32 MAC bytes.
        let mut ticket = [0u8; 56];
        if URL_SAFE_NO_PAD.decode_slice(candidate, &mut ticket) != Ok(ticket.len()) {
            return false;
        }
        let (payload, tag) = ticket.split_at(24);
        let expiry = i64::from_be_bytes(ticket[..8].try_into().unwrap());
        now < expiry && hmac::verify(&self.session_key(daemon_secret), payload, tag).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_login_survives_restart_until_expiry_or_password_change() {
        let password = WebPassword::from_password("first password");
        let ticket = password.issue_session("daemon", 100);
        let restored: WebPassword =
            serde_json::from_str(&serde_json::to_string(&password).unwrap()).unwrap();
        assert!(restored.accepts_session("daemon", &ticket, 101));
        assert!(!restored.accepts_session("other daemon", &ticket, 101));
        assert!(!restored.accepts_session("daemon", &ticket, 100 + 30 * 24 * 60 * 60));
        let mut forged = URL_SAFE_NO_PAD.decode(&ticket).unwrap();
        forged[7] ^= 1;
        assert!(!restored.accepts_session("daemon", &URL_SAFE_NO_PAD.encode(forged), 101));
        let changed = WebPassword::from_password("new password");
        assert!(!changed.accepts_session("daemon", &ticket, 101));
        assert!(
            !WebPassword::from_password("first password").accepts_session("daemon", &ticket, 101)
        );
    }
}
