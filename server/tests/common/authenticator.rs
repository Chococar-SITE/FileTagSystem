//! A browser and a passkey device in one, for tests. What it says about itself
//! can be changed, to see whether anybody notices. Also used by the unit tests
//! of `auth/webauthn.rs`.
#![allow(dead_code)]

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    EcdsaKeyPair, Ed25519KeyPair, KeyPair, PqdsaKeyPair, ECDSA_P256_SHA256_ASN1_SIGNING,
    ML_DSA_44_SIGNING, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub fn b64(bytes: impl AsRef<[u8]>) -> String {
    B64URL.encode(bytes)
}

pub fn unb64(text: &Value) -> Vec<u8> {
    B64URL.decode(text.as_str().expect("text")).unwrap()
}

enum Key {
    P256(EcdsaKeyPair),
    Ed25519(Ed25519KeyPair),
    MlDsa(PqdsaKeyPair),
}

pub struct Authenticator {
    key: Key,
    /// COSE number of the algorithm.
    pub algorithm: i64,
    pub id: Vec<u8>,
    pub handle: Vec<u8>,
    pub origin: String,
    pub rp_id: String,
    /// User present and verified, and can be copied: like a phone.
    pub flags: u8,
    pub count: u32,
    /// More for the client data.
    pub also: Value,
}

/// The start of a CBOR item.
pub fn head(kind: u8, n: usize) -> Vec<u8> {
    let kind = kind << 5;
    match n {
        0..=23 => vec![kind | n as u8],
        24..=255 => vec![kind | 24, n as u8],
        _ => vec![kind | 25, (n >> 8) as u8, n as u8],
    }
}

pub fn bytes(b: &[u8]) -> Vec<u8> {
    [head(2, b.len()), b.to_vec()].concat()
}

pub fn text(t: &str) -> Vec<u8> {
    [head(3, t.len()), t.as_bytes().to_vec()].concat()
}

fn int(n: i64) -> Vec<u8> {
    match n {
        0.. => head(0, n as usize),
        _ => head(1, (-1 - n) as usize),
    }
}

impl Authenticator {
    pub fn new(origin: &str, algorithm: i64) -> Self {
        let mut id = vec![0; 32];
        aws_lc_rs::rand::fill(&mut id).unwrap();
        let host = origin.split_once("://").unwrap().1;
        let ml_dsa = |a| Key::MlDsa(PqdsaKeyPair::generate(a).unwrap());
        Authenticator {
            key: match algorithm {
                -7 => Key::P256(EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING).unwrap()),
                -8 => Key::Ed25519(Ed25519KeyPair::generate().unwrap()),
                -48 => ml_dsa(&ML_DSA_44_SIGNING),
                -49 => ml_dsa(&ML_DSA_65_SIGNING),
                -50 => ml_dsa(&ML_DSA_87_SIGNING),
                other => panic!("no algorithm {other}"),
            },
            algorithm,
            id,
            handle: b"the owner".to_vec(),
            origin: origin.into(),
            rp_id: host.split(':').next().unwrap().into(),
            flags: 0b0001_1101,
            count: 0,
            also: json!({}),
        }
    }

    /// The public key as a COSE key.
    pub fn cose(&self) -> Vec<u8> {
        let mut items = vec![(3, int(self.algorithm))];
        match &self.key {
            Key::P256(k) => {
                let public = k.public_key().as_ref();
                items.extend([(1, int(2)), (-1, int(1))]);
                items.extend([(-2, bytes(&public[1..33])), (-3, bytes(&public[33..]))]);
            }
            Key::Ed25519(k) => {
                let public = bytes(k.public_key().as_ref());
                items.extend([(1, int(1)), (-1, int(6)), (-2, public)]);
            }
            Key::MlDsa(k) => {
                items.extend([(1, int(7)), (-1, bytes(k.public_key().as_ref()))]);
            }
        }
        let start = head(5, items.len());
        let items = items.into_iter().flat_map(|(k, v)| [int(k), v].concat());
        start.into_iter().chain(items).collect()
    }

    fn data_start(&self, flags: u8) -> Vec<u8> {
        let mut data = Sha256::digest(&self.rp_id).to_vec();
        data.push(flags);
        data.extend(self.count.to_be_bytes());
        data
    }

    /// The authenticator data of a new passkey, with this COSE key.
    pub fn new_data(&self, cose: &[u8]) -> Vec<u8> {
        let mut data = self.data_start(self.flags | 0x40);
        data.extend([0; 16]);
        data.extend((self.id.len() as u16).to_be_bytes());
        data.extend(&self.id);
        data.extend(cose);
        data
    }

    pub fn attestation(data: &[u8]) -> Vec<u8> {
        [
            head(5, 3),
            [text("fmt"), text("none")].concat(),
            [text("attStmt"), head(5, 0)].concat(),
            [text("authData"), bytes(data)].concat(),
        ]
        .concat()
    }

    pub fn client_data(&self, kind: &str, challenge: &str) -> Vec<u8> {
        let mut data = json!({
            "type": kind, "challenge": challenge, "origin": self.origin, "crossOrigin": false,
        });
        for (k, v) in self.also.as_object().unwrap() {
            data[k] = v.clone();
        }
        data.to_string().into_bytes()
    }

    /// `navigator.credentials.create()`: what is sent to the server.
    pub fn create(&mut self, options: &Value) -> Value {
        self.handle = unb64(&options["user"]["id"]);
        let challenge = options["challenge"].as_str().unwrap();
        let data = self.new_data(&self.cose());
        json!({
            "name": "phone",
            "client_data": b64(self.client_data("webauthn.create", challenge)),
            "attestation": b64(Self::attestation(&data)),
        })
    }

    /// `navigator.credentials.get()`.
    pub fn get(&self, options: &Value) -> Value {
        let challenge = options["challenge"].as_str().unwrap();
        let client = self.client_data("webauthn.get", challenge);
        self.signed(&self.data_start(self.flags), &client)
    }

    pub fn signed(&self, data: &[u8], client: &[u8]) -> Value {
        let message = [data, &Sha256::digest(client)[..]].concat();
        json!({
            "id": b64(&self.id),
            "client_data": b64(client),
            "authenticator_data": b64(data),
            "signature": b64(self.sign(&message)),
            "user_handle": b64(&self.handle),
        })
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        match &self.key {
            Key::P256(k) => {
                let made = k.sign(&SystemRandom::new(), message).unwrap();
                made.as_ref().to_vec()
            }
            Key::Ed25519(k) => k.sign(message).as_ref().to_vec(),
            Key::MlDsa(k) => {
                let mut signature = vec![0; 5000];
                let len = k.sign(message, &mut signature).unwrap();
                signature.truncate(len);
                signature
            }
        }
    }
}
