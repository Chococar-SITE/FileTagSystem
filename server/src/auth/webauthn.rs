//! Checks what a browser sends about a passkey, step by step as Web
//! Authentication Level 3 asks for (§7.1 a new one, §7.2 signing in). Nothing
//! is stored here, and whether the challenge is one of ours is for the caller
//! to check: it is returned.
//!
//! The one place where P-256 is allowed, and Ed25519: many devices know nothing
//! else. Such a signature only counts at the moment of signing in, so that a
//! quantum computer could forge one some day, but has no use for a recording
//! (§7.2 of our design document). Devices that can use ML-DSA (FIPS 204) do.

use super::cbor::{take, Cbor, Checked};
use aws_lc_rs::signature::{
    ParsedPublicKey, VerificationAlgorithm, ECDSA_P256_SHA256_ASN1, ED25519, ML_DSA_44, ML_DSA_65,
    ML_DSA_87,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use filetag_shared::{passkey_domain, NewPasskey, PasskeyAssertion};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const ES256: i64 = -7;
const EDDSA: i64 = -8;
/// What we offer, by COSE number and the best first: ML-DSA-44, -65 and -87
/// (RFC 9964), EdDSA with Ed25519, ECDSA with P-256.
pub const ALGORITHMS: [i64; 5] = [-48, -49, -50, EDDSA, ES256];

/// How long a part sent to us may be: certificates of the device, which nobody
/// looks at, take a few KiB.
const MAX_PART: usize = 32 * 1024;
const MAX_CREDENTIAL_ID: usize = 1023;

/// Bits of the authenticator data's flags.
const USER_PRESENT: u8 = 1;
const USER_VERIFIED: u8 = 1 << 2;
const BACKUP_ELIGIBLE: u8 = 1 << 3;
const BACKED_UP: u8 = 1 << 4;
const HAS_CREDENTIAL: u8 = 1 << 6;
const HAS_EXTENSIONS: u8 = 1 << 7;

/// What we keep of a passkey. Neither the id nor the public key is a secret.
#[derive(Debug, Clone, PartialEq)]
pub struct Credential {
    /// base64url, like the key.
    pub id: String,
    pub algorithm: i64,
    pub public_key: String,
    /// The address it was made at, and is accepted at.
    pub origin: String,
    pub backup_eligible: bool,
    pub sign_count: i64,
}

/// A credential and the challenge that it answers.
#[derive(Debug)]
#[must_use]
pub struct Answer<T> {
    pub challenge: Vec<u8>,
    pub about: T,
}

fn decode(part: &str) -> Checked<Vec<u8>> {
    if part.len() > MAX_PART {
        return Err("too long");
    }
    B64URL.decode(part).map_err(|_| "not base64url")
}

/// Checks what the browser says it was asked for; returns the challenge.
fn client_data(json: &[u8], kind: &str, origin: &str) -> Checked<Vec<u8>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ClientData<'a> {
        r#type: String,
        challenge: String,
        origin: String,
        #[serde(default)]
        cross_origin: bool,
        /// Only there if we are shown inside of another page.
        #[serde(borrow)]
        top_origin: Option<&'a serde_json::value::RawValue>,
    }
    let data: ClientData = serde_json::from_slice(json).map_err(|_| "client data: no such JSON")?;
    if data.r#type != kind {
        return Err("client data: made for something else");
    }
    if data.origin != origin {
        return Err("client data: another origin");
    }
    if data.cross_origin || data.top_origin.is_some() {
        return Err("client data: inside of another site");
    }
    decode(&data.challenge)
}

struct AuthenticatorData<'a> {
    backup_eligible: bool,
    sign_count: i64,
    /// What follows: a new credential, extensions.
    rest: &'a [u8],
    extensions: bool,
}

/// The part all of them start with. `new`: with a credential in it.
fn authenticator_data<'a>(
    mut data: &'a [u8],
    origin: &str,
    new: bool,
) -> Checked<AuthenticatorData<'a>> {
    let data = &mut data;
    let domain = passkey_domain(origin).ok_or("no passkeys at this address")?;
    if take(data, 32)? != &Sha256::digest(domain)[..] {
        return Err("made for another domain");
    }
    let flags = take(data, 1)?[0];
    let has = |flag| flags & flag != 0;
    if !has(USER_PRESENT) {
        return Err("nobody was there");
    }
    if !has(USER_VERIFIED) {
        return Err("the user was not verified");
    }
    if has(BACKED_UP) && !has(BACKUP_ELIGIBLE) {
        return Err("a copy of what cannot be copied");
    }
    if has(HAS_CREDENTIAL) != new {
        return Err("with a credential where none belongs, or without");
    }
    let count = take(data, 4)?.try_into().map_err(|_| "cut off")?;
    Ok(AuthenticatorData {
        backup_eligible: has(BACKUP_ELIGIBLE),
        sign_count: u32::from_be_bytes(count).into(),
        rest: data,
        extensions: has(HAS_EXTENSIONS),
    })
}

/// We asked for no extensions, but some devices add one by themselves. Nothing
/// may come after them.
fn end(mut data: &[u8], extensions: bool) -> Checked<()> {
    if extensions && !matches!(Cbor::read(&mut data)?, Cbor::Map(_)) {
        return Err("extensions: not a map");
    }
    if data.is_empty() {
        Ok(())
    } else {
        Err("more than there should be")
    }
}

/// The algorithm and public key in a COSE key (RFC 9053), which must have
/// nothing else in it.
fn cose_key(key: &Cbor) -> Checked<(i64, Vec<u8>)> {
    let Cbor::Map(items) = key else {
        return Err("key: not a map");
    };
    let int = |label| match key.get(&Cbor::Int(label)) {
        Some(Cbor::Int(n)) => Some(*n),
        _ => None,
    };
    let bytes = |label, len| match key.get(&Cbor::Int(label)) {
        Some(Cbor::Bytes(b)) if b.len() == len => Ok(*b),
        _ => Err("key: missing, or of the wrong length"),
    };
    let algorithm = int(3).ok_or("key: no algorithm")?;
    // Key type, curve, number of parameters.
    let shape = (int(1), int(-1), items.len());
    let (wanted, public) = match algorithm {
        ES256 => (
            (Some(2), Some(1), 5),
            // Uncompressed (SEC 1).
            [&[4], bytes(-2, 32)?, bytes(-3, 32)?].concat(),
        ),
        EDDSA => ((Some(1), Some(6), 4), bytes(-2, 32)?.to_vec()),
        -48 => ((Some(7), None, 3), bytes(-1, 1312)?.to_vec()),
        -49 => ((Some(7), None, 3), bytes(-1, 1952)?.to_vec()),
        -50 => ((Some(7), None, 3), bytes(-1, 2592)?.to_vec()),
        _ => return Err("key: algorithm not offered"),
    };
    if shape != wanted {
        return Err("key: does not belong to its algorithm");
    }
    parsed(algorithm, &public)?;
    Ok((algorithm, public))
}

/// Refuses a P-256 key that is not on the curve, and a wrong ML-DSA key. Of an
/// Ed25519 key the library only checks the length: with one that is no good,
/// its owner has made a passkey that does not work, or that others can forge.
fn parsed(algorithm: i64, public_key: &[u8]) -> Checked<ParsedPublicKey> {
    let verify: &'static dyn VerificationAlgorithm = match algorithm {
        ES256 => &ECDSA_P256_SHA256_ASN1,
        EDDSA => &ED25519,
        -48 => &ML_DSA_44,
        -49 => &ML_DSA_65,
        -50 => &ML_DSA_87,
        _ => return Err("key: algorithm not offered"),
    };
    ParsedPublicKey::new(verify, public_key).map_err(|_| "key: not valid")
}

/// A new passkey made at `origin`.
pub fn registration(new: &NewPasskey, origin: &str) -> Checked<Answer<Credential>> {
    let challenge = client_data(&decode(&new.client_data)?, "webauthn.create", origin)?;
    let object = decode(&new.attestation)?;
    let mut rest = &object[..];
    let object = Cbor::read(&mut rest)?;
    end(rest, false)?;
    // `attStmt` says what kind of device it is. We asked for none ("none"), take
    // any device, and therefore do not look at what some send all the same.
    let has = |key| object.get(&Cbor::Text(key));
    let (Some(Cbor::Text(_)), Some(Cbor::Map(_)), Some(Cbor::Bytes(data))) =
        (has("fmt"), has("attStmt"), has("authData"))
    else {
        return Err("attestation: something is missing");
    };
    let data = authenticator_data(data, origin, true)?;
    let mut rest = data.rest;
    take(&mut rest, 16)?; // the model of the device
    let len = take(&mut rest, 2)?;
    let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
    // Shorter ones could be guessed, or be those of somebody else.
    if !(16..=MAX_CREDENTIAL_ID).contains(&len) {
        return Err("credential id: too short or too long");
    }
    let id = take(&mut rest, len)?;
    let (algorithm, public_key) = cose_key(&Cbor::read(&mut rest)?)?;
    end(rest, data.extensions)?;
    Ok(Answer {
        challenge,
        about: Credential {
            id: B64URL.encode(id),
            algorithm,
            public_key: B64URL.encode(public_key),
            origin: origin.into(),
            backup_eligible: data.backup_eligible,
            sign_count: data.sign_count,
        },
    })
}

/// Signing in at `origin` with the passkey `known`, whose owner has the user
/// handle `owner`. Returns the new signature counter.
pub fn assertion(
    signed: &PasskeyAssertion,
    origin: &str,
    known: &Credential,
    owner: &[u8],
) -> Checked<Answer<i64>> {
    if signed.id != known.id || decode(&signed.user_handle)? != owner {
        return Err("another user's");
    }
    if known.origin != origin {
        return Err("made for another address");
    }
    let client = decode(&signed.client_data)?;
    let challenge = client_data(&client, "webauthn.get", origin)?;
    let mut message = decode(&signed.authenticator_data)?;
    let data = authenticator_data(&message, origin, false)?;
    end(data.rest, data.extensions)?;
    if data.backup_eligible != known.backup_eligible {
        return Err("could be copied before, or could not");
    }
    let sign_count = data.sign_count;
    // Those that do not count always say 0.
    if (sign_count, known.sign_count) != (0, 0) && sign_count <= known.sign_count {
        return Err("signature counter: there may be a copy of the device");
    }
    message.extend(Sha256::digest(&client));
    parsed(known.algorithm, &decode(&known.public_key)?)?
        .verify_sig(&message, &decode(&signed.signature)?)
        .map_err(|_| "wrong signature")?;
    Ok(Answer {
        challenge,
        about: sign_count,
    })
}

#[cfg(test)]
#[path = "../../tests/common/authenticator.rs"]
pub(super) mod authenticator;

#[cfg(test)]
mod tests {
    use super::authenticator::{b64, head, Authenticator};
    use super::*;
    use serde_json::{json, Value};

    const HERE: &str = "https://files.example";
    const CHALLENGE: &[u8] = b"0123456789abcdef";

    fn new(a: &mut Authenticator) -> NewPasskey {
        let options = json!({"challenge": b64(CHALLENGE), "user": {"id": b64("the owner")}});
        serde_json::from_value(a.create(&options)).unwrap()
    }

    fn sign_in(a: &Authenticator) -> PasskeyAssertion {
        serde_json::from_value(a.get(&json!({"challenge": b64(CHALLENGE)}))).unwrap()
    }

    fn registered(a: &mut Authenticator) -> Credential {
        registration(&new(a), HERE).unwrap().about
    }

    fn check(signed: &PasskeyAssertion, known: &Credential) -> Checked<i64> {
        let answer = assertion(signed, HERE, known, b"the owner")?;
        assert_eq!(answer.challenge, CHALLENGE);
        Ok(answer.about)
    }

    #[test]
    fn every_algorithm_on_offer_works() {
        for algorithm in ALGORITHMS {
            let mut a = Authenticator::new(HERE, algorithm);
            let answer = registration(&new(&mut a), HERE).unwrap();
            assert_eq!(answer.challenge, CHALLENGE);
            let known = answer.about;
            assert_eq!(known.id, b64(&a.id));
            assert_eq!((known.algorithm, known.sign_count), (algorithm, 0));
            assert!(known.backup_eligible);
            assert_eq!(check(&sign_in(&a), &known), Ok(0), "{algorithm}");

            // Another key, a key of another kind, a damaged signature.
            let mut other = Authenticator::new(HERE, algorithm);
            other.id = a.id.clone();
            let refused = Err("wrong signature");
            assert_eq!(check(&sign_in(&other), &known), refused);
            let mut damaged = sign_in(&a);
            damaged.signature.replace_range(20..24, "AAAA");
            assert_eq!(check(&damaged, &known), refused);
            damaged.signature.clear();
            assert_eq!(check(&damaged, &known), refused);
            for wrong in ALGORITHMS.into_iter().filter(|w| *w != algorithm) {
                let known = Credential {
                    algorithm: wrong,
                    ..known.clone()
                };
                assert!(
                    check(&sign_in(&a), &known).is_err(),
                    "{algorithm} as {wrong}"
                );
            }
        }
    }

    /// What a device or browser may claim, and what it hears, both when a
    /// passkey is made and when it is used.
    #[test]
    fn claims_are_checked() {
        type Change = fn(&mut Authenticator);
        let other = |url: &str| -> Option<&'static str> {
            let mut a = Authenticator::new(HERE, ES256);
            a.origin = url.into();
            registration(&new(&mut a), HERE).err()
        };
        for url in [
            "https://evil.example",
            "http://files.example",
            "https://files.example:8443",
            "https://sub.files.example",
            "https://files.example/",
            "null",
            "",
        ] {
            assert_eq!(other(url), Some("client data: another origin"), "{url}");
        }
        let changes: [(Change, &str); 11] = [
            (
                |a| a.origin = "https://evil.example".into(),
                "client data: another origin",
            ),
            (
                |a| a.rp_id = "evil.example".into(),
                "made for another domain",
            ),
            (|a| a.rp_id = "example".into(), "made for another domain"),
            (|a| a.flags &= !USER_PRESENT, "nobody was there"),
            (|a| a.flags &= !USER_VERIFIED, "the user was not verified"),
            (
                |a| a.flags &= !BACKUP_ELIGIBLE,
                "a copy of what cannot be copied",
            ),
            (
                |a| a.flags |= HAS_EXTENSIONS, // none follow
                "",
            ),
            (
                |a| a.also = json!({"crossOrigin": true}),
                "client data: inside of another site",
            ),
            (
                |a| a.also = json!({"topOrigin": "https://evil.example"}),
                "client data: inside of another site",
            ),
            (
                |a| a.also = json!({"type": "payment.get"}),
                "client data: made for something else",
            ),
            (|a| a.also = json!({"challenge": "a+b/"}), "not base64url"),
        ];
        for (i, (change, why)) in changes.into_iter().enumerate() {
            let mut a = Authenticator::new(HERE, ES256);
            let known = registered(&mut a);
            change(&mut a);
            let (made, used) = (
                registration(&new(&mut a), HERE).unwrap_err(),
                check(&sign_in(&a), &known).unwrap_err(),
            );
            if !why.is_empty() {
                assert_eq!((made, used), (why, why), "change {i}");
            }
        }
    }

    #[test]
    fn one_step_cannot_pass_for_the_other() {
        let mut a = Authenticator::new(HERE, ES256);
        let known = registered(&mut a);
        let challenge = b64(CHALLENGE);
        let create = a.client_data("webauthn.create", &challenge);
        let get = a.client_data("webauthn.get", &challenge);
        let with = a.new_data(&a.cose());
        let from = |v: Value| serde_json::from_value::<PasskeyAssertion>(v).unwrap();
        let mut without = with[..37].to_vec();
        without[32] &= !HAS_CREDENTIAL;
        assert!(check(&from(a.signed(&without, &get)), &known).is_ok());
        assert_eq!(
            check(&from(a.signed(&without, &create)), &known),
            Err("client data: made for something else")
        );
        let belongs = "with a credential where none belongs, or without";
        assert_eq!(check(&from(a.signed(&with, &get)), &known), Err(belongs));
        let send = |client: &[u8], data: &[u8]| {
            let new = NewPasskey {
                name: String::new(),
                client_data: b64(client),
                attestation: b64(Authenticator::attestation(data)),
            };
            registration(&new, HERE).map(|a| a.about)
        };
        assert_eq!(
            send(&get, &with),
            Err("client data: made for something else")
        );
        assert_eq!(send(&create, &without), Err(belongs));
        assert!(send(&create, &with).is_ok());
        // Extensions, which we did not ask for, are allowed. Not something else.
        let mut more = with.clone();
        more[32] |= HAS_EXTENSIONS;
        for (end, ok) in [
            (&[0xa0][..], true),
            (&[0xa1, 0x61, b'x', 0xf5], true),
            (&[], false),
            (&[0x01], false),
            (&[0xa0, 0x00], false),
        ] {
            let data = [&more[..], end].concat();
            assert_eq!(send(&create, &data).is_ok(), ok, "{end:?}");
        }
        let longer = [&with[..], &[0]].concat();
        assert_eq!(send(&create, &longer), Err("more than there should be"));
        let longer = [&without[..], &[0]].concat();
        assert!(check(&from(a.signed(&longer, &get)), &known).is_err());
    }

    #[test]
    fn it_must_be_the_one_we_know() {
        let mut a = Authenticator::new(HERE, ES256);
        let known = registered(&mut a);
        let signed = sign_in(&a);
        let refused = |known: &Credential, owner: &[u8]| {
            assertion(&signed, HERE, known, owner).map(|_| ()).err()
        };
        assert_eq!(refused(&known, b"the owner"), None);
        assert_eq!(refused(&known, b"somebody"), Some("another user's"));
        assert_eq!(refused(&known, b""), Some("another user's"));
        let change = |f: fn(&mut Credential)| {
            let mut known = known.clone();
            f(&mut known);
            refused(&known, b"the owner")
        };
        assert_eq!(change(|k| k.id.push('A')), Some("another user's"));
        assert_eq!(
            change(|k| k.origin = "https://files.example:1".into()),
            Some("made for another address")
        );
        assert_eq!(
            change(|k| k.backup_eligible = false),
            Some("could be copied before, or could not")
        );
        // The counter goes up, or there is none.
        for (before, now, ok) in [
            (0, 0, true),
            (0, 1, true),
            (1, 2, true),
            (1, 1, false),
            (2, 1, false),
            (1, 0, false),
            (u32::MAX, 0, false),
            (u32::MAX - 1, u32::MAX, true),
        ] {
            a.count = now;
            let known = Credential {
                sign_count: before.into(),
                ..known.clone()
            };
            let result = check(&sign_in(&a), &known);
            assert_eq!(result.is_ok(), ok, "{before} → {now}: {result:?}");
        }
    }

    #[test]
    fn keys_must_be_what_they_say() {
        let p256 = Authenticator::new(HERE, ES256).cose();
        let ed = Authenticator::new(HERE, EDDSA).cose();
        let ml = Authenticator::new(HERE, -48).cose();
        let key = |bytes: &[u8]| cose_key(&Cbor::read(&mut &bytes[..]).unwrap());
        for good in [&p256, &ed, &ml] {
            assert!(key(good).is_ok());
        }
        // The first two bytes after the start are 3 (algorithm) and its number.
        assert_eq!(p256[..7], [0xa5, 3, 0x26, 1, 2, 0x20, 1]);
        let set = |key: &[u8], at: usize, to: u8| {
            let mut key = key.to_vec();
            key[at] = to;
            key
        };
        for (what, bad) in [
            ("RSA (-257)", vec![0xa1, 3, 0x39, 1, 0]),
            ("one not offered", set(&p256, 2, 0x22)),
            ("P-256 as EdDSA", set(&p256, 2, 0x27)),
            ("Ed25519 as ES256", set(&ed, 2, 0x26)),
            ("another key type", set(&p256, 4, 1)),
            ("another curve", set(&p256, 6, 2)),
            ("X25519 instead of Ed25519", set(&ed, 6, 4)),
            ("not on the curve", {
                let last = p256.len() - 1;
                set(&p256, last, p256[last] ^ 1)
            }),
            ("something more", [&[0xa6], &p256[1..], &[4, 0]].concat()),
            ("less", [&[0xa4], &p256[1..p256.len() - 35]].concat()),
            ("no map", vec![0x80]),
            ("no algorithm", vec![0xa1, 1, 2]),
        ] {
            assert!(key(&bad).is_err(), "{what}");
        }
        // ML-DSA-44's key as ML-DSA-65's.
        assert_eq!(ml[..3], [0xa3, 3, 0x38]);
        assert!(key(&set(&ml, 3, 48)).is_err());
    }

    #[test]
    fn ids_have_a_length() {
        for (len, ok) in [
            (0, false),
            (15, false),
            (16, true),
            (1023, true),
            (1024, false),
        ] {
            let mut a = Authenticator::new(HERE, ES256);
            a.id = vec![7; len];
            assert_eq!(registration(&new(&mut a), HERE).is_ok(), ok, "{len}");
        }
    }

    /// Whatever is changed or missing, there is an answer; and for what was
    /// signed the answer is no.
    #[test]
    fn hostile_input_does_no_harm() {
        let mut a = Authenticator::new(HERE, ES256);
        let known = registered(&mut a);
        let (made, signed) = (new(&mut a), sign_in(&a));
        let object = decode(&made.attestation).unwrap();
        let send = |object: &[u8]| {
            let new = NewPasskey {
                attestation: b64(object),
                ..made.clone()
            };
            registration(&new, HERE).map(|a| a.about)
        };
        for i in 0..object.len() {
            assert!(send(&object[..i]).is_err(), "the first {i} bytes");
            for bit in 0..8 {
                let mut bad = object.clone();
                bad[i] ^= 1 << bit;
                let _ = send(&bad);
            }
        }
        assert!(send(&[&object[..], &[0]].concat()).is_err());
        assert!(send(&vec![0; MAX_PART]).is_err());
        // A statement about the device is not looked at, as long as it is one.
        let statement = [head(5, 1), vec![0x61, b'x', 0x81, 0x41, 0]].concat();
        let at = object.windows(8).position(|w| w == b"\x67attStmt").unwrap() + 8;
        let with = [&object[..at], &statement, &object[at + 1..]].concat();
        assert_eq!(send(&with), Ok(known.clone()));

        let parts: [fn(&mut PasskeyAssertion) -> &mut String; 3] = [
            |s| &mut s.client_data,
            |s| &mut s.authenticator_data,
            |s| &mut s.signature,
        ];
        for part in parts {
            let good = decode(part(&mut signed.clone())).unwrap();
            for i in 0..good.len() {
                let mut bad = good.clone();
                bad[i] ^= 1;
                for bad in [&bad[..], &good[..i]] {
                    let mut signed = signed.clone();
                    *part(&mut signed) = b64(bad);
                    assert!(check(&signed, &known).is_err(), "byte {i}");
                }
            }
            for text in ["", "=", "AA==", "a b", "é", &"A".repeat(MAX_PART + 1)] {
                let mut signed = signed.clone();
                *part(&mut signed) = text.into();
                assert!(check(&signed, &known).is_err());
            }
        }
        for json in ["null", "[]", "{}", "{\"type\":1}", "\u{feff}{}"] {
            assert!(client_data(json.as_bytes(), "webauthn.get", HERE).is_err());
        }
        let twice = br#"{"type":"webauthn.get","type":"webauthn.get","challenge":"","origin":""}"#;
        assert!(client_data(twice, "webauthn.get", "").is_err());
    }
}
