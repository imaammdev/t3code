//! Proof that a client holds the key its session is bound to (RFC 9449).
//!
//! A proof is a small token the client signs for one request. It names the
//! method, the address and the access token, and is good for one use.

use std::io;

use base64::Engine;
use base64::alphabet::URL_SAFE;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::data::AUTH;
use super::secrets::SecretStore;
use super::signer::{decode_base64url, encode_base64url};
use super::{EpochMillis, to_iso};

/// Accepts what the original's decoder does: padding or none, and set bits
/// after the last whole byte.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Why a proof was turned away, in the words a client is told.
pub type ProofFailure = &'static str;

const INVALID: ProofFailure = "invalid_proof";
const REPLAY: ProofFailure = "replay";

/// A proof that checks out. It counts as used only once `consume` says so.
#[derive(Debug)]
pub struct Proof {
    pub thumbprint: String,
    jti: String,
    iat: i64,
    checked_at: EpochMillis,
}

/// What a proof has to be for.
pub struct Expected<'a> {
    pub method: &'a str,
    pub url: &'a Url,
    pub key: Option<&'a str>,
    pub access_token: Option<&'a str>,
    pub now: EpochMillis,
}

fn digest(text: &str) -> String {
    encode_base64url(&Sha256::digest(text.as_bytes()))
}

fn document(part: &str) -> Option<Value> {
    let bytes = LENIENT.decode(part.replace(['\r', '\n'], "")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// A field that has to be there and say something.
fn text<'a>(object: &'a Value, field: &str) -> Option<&'a str> {
    object[field].as_str().filter(|text| !text.is_empty())
}

/// The name of a key: a hash of its members in a fixed order.
fn thumbprint(x: &str, y: &str) -> String {
    digest(&json!({ "crv": "P-256", "kty": "EC", "x": x, "y": y }).to_string())
}

fn canonical<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = decode_base64url(text)?;
    <[u8; N]>::try_from(bytes).ok()
}

fn is_signed(proof: &str, signature: &str, x: &str, y: &str) -> Option<()> {
    let signature = Signature::from_slice(&canonical::<64>(signature)?).ok()?;
    let mut point = vec![4];
    point.extend(canonical::<32>(x)?);
    point.extend(canonical::<32>(y)?);
    let key = VerifyingKey::from_sec1_bytes(&point).ok()?;
    key.verify(proof.as_bytes(), &signature).ok()
}

pub fn check(proof: Option<&str>, expected: &Expected) -> Result<Proof, ProofFailure> {
    let proof = proof.unwrap_or_default();
    let parts: Vec<&str> = proof.split('.').collect();
    let [header, payload, signature] = parts[..] else {
        return Err(INVALID);
    };
    if signature.is_empty() {
        return Err(INVALID);
    }
    let known = document(header).filter(|header| {
        header["typ"] == "dpop+jwt"
            && header["alg"] == "ES256"
            && header["jwk"]["kty"] == "EC"
            && header["jwk"]["crv"] == "P-256"
            // A client that sends its private key has given it away.
            && header["jwk"].get("d").is_none()
    });
    let known = known.ok_or(INVALID)?;
    let claims = document(payload).ok_or(INVALID)?;
    let (Some(x), Some(y)) = (text(&known["jwk"], "x"), text(&known["jwk"], "y")) else {
        return Err(INVALID);
    };
    let (Some(method), Some(url), Some(jti)) = (
        text(&claims, "htm"),
        text(&claims, "htu"),
        text(&claims, "jti"),
    ) else {
        return Err(INVALID);
    };
    let safe = |number: &f64| number.fract() == 0.0 && number.abs() < 2f64.powi(53);
    let iat = claims["iat"].as_f64().filter(safe).ok_or(INVALID)? as i64;
    let token_hash = claims.get("ath");
    if token_hash.is_some_and(|hash| !hash.is_string()) {
        return Err(INVALID);
    }

    let thumbprint = thumbprint(x, y);
    if expected.key.is_some_and(|key| key != thumbprint) {
        return Err("key_mismatch");
    }
    let mut asked = expected.url.clone();
    asked.set_query(None);
    asked.set_fragment(None);
    if method.to_uppercase() != expected.method || url != asked.as_str() {
        return Err("request_mismatch");
    }
    if let Some(token) = expected.access_token
        && token_hash.and_then(Value::as_str) != Some(&digest(token))
    {
        return Err("token_mismatch");
    }
    let signed = &proof[..header.len() + 1 + payload.len()];
    is_signed(signed, signature, x, y).ok_or(INVALID)?;
    if (expected.now.div_euclid(1000) - iat).abs() > AUTH.lifetimes.proof_clock_skew / 1000 {
        return Err("time_window");
    }
    Ok(Proof {
        thumbprint,
        jti: jti.to_owned(),
        iat,
        checked_at: expected.now,
    })
}

impl Proof {
    /// Marks the proof as used. Of any number of requests that carry the same
    /// one, on either server, only the first gets past here.
    pub fn consume(&self, secrets: &SecretStore) -> Result<(), Used> {
        let name = format!(
            "{}{}",
            AUTH.replay_markers.proof,
            digest(&format!("{}:{}", self.thumbprint, self.jti))
        );
        let marker = format!(
            "thumbprint={}\njti={}\niat={}\nconsumedAt={}",
            self.thumbprint,
            self.jti,
            self.iat,
            to_iso(self.checked_at)
        );
        secrets
            .create(&name, marker.as_bytes())
            .map_err(|error| match error.kind() {
                io::ErrorKind::AlreadyExists => Used::Replayed(REPLAY),
                _ => Used::Unknown(error),
            })
    }
}

#[derive(Debug)]
pub enum Used {
    Replayed(ProofFailure),
    /// It cannot be told, so the proof cannot be accepted.
    Unknown(io::Error),
}

#[cfg(test)]
pub(crate) mod tests {
    use p256::ecdsa::SigningKey;
    use p256::ecdsa::signature::Signer;

    use super::*;

    const NOW: EpochMillis = 1_798_470_000_500;

    /// A client's key, for tests that act as one.
    pub(crate) struct Key(SigningKey);

    impl Key {
        pub(crate) fn new(seed: u8) -> Self {
            Self(SigningKey::from_slice(&[seed; 32]).unwrap())
        }

        fn jwk(&self) -> Value {
            let point = self.0.verifying_key().to_sec1_point(false);
            let half = |bytes: Option<&[u8]>| encode_base64url(bytes.unwrap());
            json!({
                "kty": "EC",
                "crv": "P-256",
                "x": half(point.x().map(|x| x.as_slice())),
                "y": half(point.y().map(|y| y.as_slice())),
            })
        }

        pub(crate) fn thumbprint(&self) -> String {
            let jwk = self.jwk();
            super::thumbprint(jwk["x"].as_str().unwrap(), jwk["y"].as_str().unwrap())
        }

        fn sign(&self, header: &Value, claims: &Value) -> String {
            let part = |value: &Value| encode_base64url(value.to_string().as_bytes());
            let signed = format!("{}.{}", part(header), part(claims));
            let signature: Signature = self.0.sign(signed.as_bytes());
            format!("{signed}.{}", encode_base64url(&signature.to_bytes()))
        }

        pub(crate) fn prove(
            &self,
            method: &str,
            url: &str,
            token: Option<&str>,
            jti: &str,
            now: EpochMillis,
        ) -> String {
            let mut claims = json!({ "htm": method, "htu": url, "jti": jti, "iat": now / 1000 });
            if let Some(token) = token {
                claims["ath"] = digest(token).into();
            }
            self.sign(&self.header(), &claims)
        }

        fn header(&self) -> Value {
            json!({ "typ": "dpop+jwt", "alg": "ES256", "jwk": self.jwk() })
        }
    }

    fn outcome(
        proof: &str,
        key: Option<&str>,
        token: Option<&str>,
    ) -> Result<String, &'static str> {
        let url = Url::parse("http://box.example/ws?wsTicket=1#x").unwrap();
        let expected = Expected {
            method: "GET",
            url: &url,
            key,
            access_token: token,
            now: NOW,
        };
        check(Some(proof), &expected).map(|proof| proof.thumbprint)
    }

    #[test]
    fn a_proof_is_good_only_for_the_request_it_names() {
        let key = Key::new(1);
        let own = key.thumbprint();
        let url = "http://box.example/ws";
        let good = key.prove("get", url, Some("token"), "1", NOW);
        assert_eq!(outcome(&good, Some(&own), Some("token")), Ok(own.clone()));
        assert_eq!(outcome(&good, None, None), Ok(own.clone()));
        assert_eq!(
            outcome(&good, Some(&Key::new(2).thumbprint()), Some("token")),
            Err("key_mismatch")
        );
        assert_eq!(
            outcome(&good, Some(&own), Some("other")),
            Err("token_mismatch")
        );

        for (method, address, at, reason) in [
            ("POST", url, NOW, "request_mismatch"),
            (
                "GET",
                "http://box.example/ws?wsTicket=1",
                NOW,
                "request_mismatch",
            ),
            ("GET", "https://box.example/ws", NOW, "request_mismatch"),
            ("GET", url, NOW - 301_000, "time_window"),
            ("GET", url, NOW + 301_000, "time_window"),
        ] {
            let proof = key.prove(method, address, None, "1", at);
            assert_eq!(
                outcome(&proof, None, None),
                Err(reason),
                "{method} {address} {at}"
            );
        }
        for at in [NOW - 300_000, NOW + 300_000] {
            assert!(outcome(&key.prove("GET", url, None, "1", at), None, None).is_ok());
        }
    }

    #[test]
    fn a_proof_that_is_not_one_is_refused() {
        let key = Key::new(1);
        let claims =
            json!({ "htm": "GET", "htu": "http://box.example/ws", "jti": "1", "iat": NOW / 1000 });
        let good = key.sign(&key.header(), &claims);
        assert!(outcome(&good, None, None).is_ok());
        let (signed, signature) = good.rsplit_once('.').unwrap();
        for bad in [
            "",
            " ",
            "a",
            "a.b",
            "a.b.c",
            "..",
            "a.b.c.d",
            signed,
            &format!("{signed}."),
            &format!("{signed}.{signature}="),
            &format!("{signed}.{}", encode_base64url(&[0; 64])),
            &format!("{signed}.{}", &signature[..84]),
        ] {
            assert_eq!(outcome(bad, None, None), Err(INVALID), "{bad}");
        }
        // Another key's signature under this key's name.
        let forged = Key::new(2).sign(&key.header(), &claims);
        assert_eq!(outcome(&forged, None, None), Err(INVALID));

        let private = json!({ "typ": "dpop+jwt", "alg": "ES256", "jwk": { "d": "x" } });
        let mut headers = vec![private];
        for (field, value) in [
            ("typ", json!("jwt")),
            ("alg", json!("none")),
            ("jwk", json!(null)),
        ] {
            let mut header = key.header();
            header[field] = value;
            headers.push(header);
        }
        for (field, value) in [
            ("d", json!("x")),
            ("d", json!(null)),
            ("crv", json!("P-384")),
            ("y", json!("")),
        ] {
            let mut header = key.header();
            header["jwk"][field] = value;
            headers.push(header);
        }
        for header in headers {
            assert_eq!(
                outcome(&key.sign(&header, &claims), None, None),
                Err(INVALID),
                "{header}"
            );
        }
        for (field, value) in [
            ("jti", json!("")),
            ("jti", json!(1)),
            ("iat", json!("1")),
            ("iat", json!(1.5)),
            ("ath", json!(null)),
            ("htm", json!(null)),
        ] {
            let mut claims = claims.clone();
            claims[field] = value;
            let proof = key.sign(&key.header(), &claims);
            assert_eq!(outcome(&proof, None, None), Err(INVALID), "{claims}");
        }
    }

    #[test]
    fn of_many_uses_at_once_one_counts() {
        let home = tempfile::tempdir().unwrap();
        let secrets = SecretStore::open(home.path().join("secrets")).unwrap();
        let url = Url::parse("http://box.example/ws").unwrap();
        let proof = Key::new(1).prove("GET", url.as_str(), None, "once", NOW);
        let expected = Expected {
            method: "GET",
            url: &url,
            key: None,
            access_token: None,
            now: NOW,
        };
        let proof = check(Some(&proof), &expected).unwrap();
        let used = std::thread::scope(|scope| {
            let uses: Vec<_> = (0..20)
                .map(|_| scope.spawn(|| proof.consume(&secrets).is_ok()))
                .collect();
            uses.into_iter()
                .map(|used| used.join().unwrap())
                .filter(|used| *used)
                .count()
        });
        assert_eq!(used, 1);
        assert!(matches!(
            proof.consume(&secrets),
            Err(Used::Replayed("replay"))
        ));
    }
}
