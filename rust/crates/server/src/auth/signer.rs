//! HMAC-SHA256 signatures over UTF-8 payloads, as unpadded base64url.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

pub struct Signer {
    key: Vec<u8>,
}

impl Signer {
    pub fn new(key: Vec<u8>) -> Self {
        Self { key }
    }

    fn mac(&self, payload: &str) -> Hmac<Sha256> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC accepts a key of any length");
        mac.update(payload.as_bytes());
        mac
    }

    pub fn sign(&self, payload: &str) -> String {
        URL_SAFE_NO_PAD.encode(self.mac(payload).finalize().into_bytes())
    }

    /// Compares in constant time. A signature that is not the one canonical
    /// encoding of its bytes is refused, so a token has exactly one spelling.
    pub fn verify(&self, payload: &str, signature: &str) -> bool {
        let Ok(tag) = URL_SAFE_NO_PAD.decode(signature) else {
            return false;
        };
        URL_SAFE_NO_PAD.encode(&tag) == signature && self.mac(payload).verify_slice(&tag).is_ok()
    }
}

pub fn encode_base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_like_the_reference_and_rejects_anything_else() {
        // RFC 4231 test case 2, re-encoded as unpadded base64url.
        let signer = Signer::new(b"Jefe".to_vec());
        let signature = signer.sign("what do ya want for nothing?");
        assert_eq!(signature, "W9zBRr9gdU5qBCQmCJV1x1oAPwidJzmDnexYuWTsOEM");
        assert!(signer.verify("what do ya want for nothing?", &signature));
        assert!(!signer.verify("what do ya want for nothing!", &signature));
        assert!(!signer.verify("what do ya want for nothing?", &format!("{signature}=")));
        assert!(!signer.verify("what do ya want for nothing?", "not base64 at all"));
        assert!(!Signer::new(b"other".to_vec()).verify("what do ya want for nothing?", &signature));
    }
}
