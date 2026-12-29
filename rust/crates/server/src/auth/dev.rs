//! A token that signs a developer in again and again, so that a dev server
//! which restarts all day does not need a new pairing link each time.

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::data::AUTH;

pub struct DevAuth {
    pub credential: String,
    pub session_id: String,
    pub cookie_name: String,
    hash: [u8; 32],
}

impl DevAuth {
    /// Reads the configured token. A blank one counts as none.
    pub fn new(token: &str) -> Result<Option<Self>, String> {
        let token = token.trim();
        if token.is_empty() {
            return Ok(None);
        }
        let shortest = AUTH.dev.shortest_token;
        if token.encode_utf16().count() < shortest {
            return Err(format!(
                "T3CODE_DEV_AUTH_TOKEN must be at least {shortest} characters."
            ));
        }
        let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let id = hex::encode(hash);
        Ok(Some(Self {
            credential: token.to_owned(),
            session_id: format!("{}{id}", AUTH.dev.session_prefix),
            cookie_name: format!("{}{id}", AUTH.dev.cookie_prefix),
            hash,
        }))
    }

    pub fn matches(&self, credential: &str) -> bool {
        let given: [u8; 32] = Sha256::digest(credential.as_bytes()).into();
        self.hash.ct_eq(&given).into()
    }
}
