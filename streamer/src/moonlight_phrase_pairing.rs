//! Opt-in wire compatibility for Occultation/Eclipse's Syzygy Pair button.
use std::{
    collections::{HashMap, VecDeque},
    io,
    net::IpAddr,
    time::{Duration, Instant},
};

use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use rsa::{pkcs1v15::{Signature, VerifyingKey}, signature::Verifier, RsaPublicKey};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    moonlight_pairing::{parse_certificate, validate_rsa_size, PairedClient},
    moonlight_pairing_store::MoonlightPairingStore,
    tls_http::{HttpResponse, HttpStatus},
};

const MAX_CERT: usize = 16_384;
const MAX_PENDING: usize = 64;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const TTL: Duration = Duration::from_secs(120);
const MAX_PER_IP: usize = 6;
const MAX_GLOBAL: usize = 32;
const PHRASE_SALT: &[u8] = b"Syzygy pairing phrase v2";

struct Challenge {
    created: Instant,
    message: Vec<u8>,
    client_pem: Vec<u8>,
    client_der: Vec<u8>,
    public_key: RsaPublicKey,
    name: String,
}

pub(crate) struct PhrasePairing {
    key: Zeroizing<String>,
    server_pem: String,
    store: MoonlightPairingStore,
    attempts: VecDeque<(Instant, IpAddr)>,
    pending: HashMap<(IpAddr, String), Challenge>,
}

impl PhrasePairing {
    pub(crate) fn new(store: MoonlightPairingStore, server_der: &[u8]) -> io::Result<Self> {
        let phrase = store.headless_pair_phrase().map_err(io::Error::other)?;
        let mut raw = Zeroizing::new([0; 24]);
        let params = scrypt::Params::new(15, 8, 1, raw.len()).map_err(|_| io::Error::other("invalid pairing derivation parameters"))?;
        scrypt::scrypt(phrase.as_bytes(), PHRASE_SALT, &params, &mut raw[..])
            .map_err(|_| io::Error::other("could not derive pairing key"))?;
        let server_pem = pem_rfc7468::encode_string("CERTIFICATE", pem_rfc7468::LineEnding::LF, server_der)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cannot encode the Aphelion certificate as PEM"))?;
        Ok(Self {
            key: Zeroizing::new(hex(&raw[..])), server_pem, store,
            attempts: VecDeque::new(), pending: HashMap::new(),
        })
    }

    pub(crate) fn request(&mut self, fields: &[(String, String)], peer: IpAddr, now: Instant) -> HttpResponse {
        let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        let Some(id) = get("uniqueid").filter(|v| valid_id(v)) else { return rejected(); };
        // Never infer authorization from the overlay IP or fall back to unauthenticated
        // same-tailnet enrollment. This mode requires the phrase and certificate proof.
        if get("syzygytails").is_some() || get("phrase").is_some() { return rejected(); }
        let id_key = (peer, id.to_owned());
        self.pending.retain(|_, c| now.saturating_duration_since(c.created) < TTL);
        match get("syzygyphase") {
            Some("challenge") => {
                self.attempts.retain(|(issued, _)| now.saturating_duration_since(*issued) < ATTEMPT_WINDOW);
                if self.attempts.len() >= MAX_GLOBAL
                    || self.attempts.iter().filter(|(_, source)| *source == peer).count() >= MAX_PER_IP
                    || (self.pending.len() >= MAX_PENDING && !self.pending.contains_key(&id_key))
                {
                    return xml(HttpStatus::TooManyRequests, 429, false, "");
                }
                self.attempts.push_back((now, peer));
                let Some(pem) = get("clientcert").and_then(|s| dehex(s, MAX_CERT)) else { return rejected(); };
                let Ok(("CERTIFICATE", der)) = pem_rfc7468::decode_vec(&pem) else { return rejected(); };
                let Ok((public_key, _)) = parse_certificate(&der) else { return rejected(); };
                if validate_rsa_size(&public_key).is_err() { return rejected(); }
                let name = get("devicename").filter(|v| valid_id(v)).unwrap_or("Moonlight").to_owned();
                let mut nonce = [0; 32];
                if OsRng.try_fill_bytes(&mut nonce).is_err() {
                    return xml(HttpStatus::InternalServerError, 500, false, "");
                }
                let message = make_message(&nonce, id.as_bytes(), &pem);
                let result = xml(HttpStatus::Ok, 200, true, &format!(
                    "<challenge>{}</challenge><authmessage>{}</authmessage><plaincert>{}</plaincert>",
                    hex(&nonce), hex(&message), hex(self.server_pem.as_bytes()),
                ));
                self.pending.insert(id_key, Challenge {
                    created: now, message, client_pem: pem, client_der: der, public_key, name,
                });
                result
            }
            Some("response") => {
                // A malformed or wrong response from the originating IP consumes the
                // challenge. The PIN coordinator is never reachable on this route.
                let Some(challenge) = self.pending.remove(&id_key) else { return rejected(); };
                let Some(pem) = get("clientcert").and_then(|s| dehex(s, MAX_CERT)) else { return rejected(); };
                let Some(proof) = get("syzygyproof").and_then(|s| dehex(s, 32)).filter(|p| p.len() == 32) else { return rejected(); };
                let Some(signature) = get("clientsignature").and_then(|s| dehex(s, 512))
                    .and_then(|s| Signature::try_from(s.as_slice()).ok()) else { return rejected(); };
                if pem != challenge.client_pem || mac(&self.key, &challenge.message).verify_slice(&proof).is_err()
                    || VerifyingKey::<Sha256>::new(challenge.public_key).verify(&challenge.message, &signature).is_err()
                {
                    return rejected();
                }
                let Ok(clients) = self.store.load_clients() else {
                    return xml(HttpStatus::InternalServerError, 500, false, "");
                };
                // GameStream clients can reuse a wire ID; bind the account to
                // the proven certificate rather than overwrite an existing client.
                if !clients.iter().any(|c| c.certificate_der() == challenge.client_der.as_slice()) {
                    let client_id = format!("phrase-{}", hex(&Sha256::digest(&challenge.client_der)));
                    if clients.iter().any(|c| c.client_id() == client_id)
                        || self.store.authorize_client(&PairedClient {
                            client_id, client_name: challenge.name, certificate_der: challenge.client_der,
                        }).is_err()
                    {
                        return xml(HttpStatus::InternalServerError, 500, false, "");
                    }
                }
                let mut confirmation = b"Syzygy server confirmation v1".to_vec();
                confirmation.extend_from_slice(&challenge.message);
                confirmation.extend_from_slice(&Sha256::digest(self.server_pem.as_bytes()));
                let proof = mac(&self.key, &confirmation).finalize().into_bytes();
                xml(HttpStatus::Ok, 200, true, &format!("<serverproof>{}</serverproof>", hex(&proof)))
            }
            _ => rejected(),
        }
    }
}

fn valid_id(v: &str) -> bool {
    !v.is_empty() && v.len() <= 128 && v.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn make_message(nonce: &[u8; 32], id: &[u8], pem: &[u8]) -> Vec<u8> {
    let mut result = b"Syzygy pairing v1".to_vec();
    for field in [nonce.as_slice(), id, Sha256::digest(pem).as_slice()] {
        result.extend_from_slice(&(field.len() as u32).to_be_bytes());
        result.extend_from_slice(field);
    }
    result
}

fn mac(key: &str, data: &[u8]) -> Hmac<Sha256> {
    let mut m = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
    m.update(data);
    m
}

fn hex(value: &[u8]) -> String {
    let mut text = String::with_capacity(value.len() * 2);
    for &byte in value {
        for n in [byte >> 4, byte & 15] { text.push(b"0123456789abcdef"[n as usize] as char); }
    }
    text
}
fn dehex(s: &str, max: usize) -> Option<Vec<u8>> {
    if s.is_empty() || s.len() % 2 != 0 || s.len() / 2 > max { return None; }
    fn nibble(n: u8) -> Option<u8> {
        Some(match n { b'0'..=b'9' => n - b'0', b'a'..=b'f' => n - b'a' + 10,
            b'A'..=b'F' => n - b'A' + 10, _ => return None })
    }
    s.as_bytes().chunks_exact(2).map(|p| Some(nibble(p[0])? << 4 | nibble(p[1])?)).collect()
}

fn rejected() -> HttpResponse { xml(HttpStatus::Forbidden, 403, false, "") }
fn xml(status: HttpStatus, code: u16, paired: bool, safe_fields: &str) -> HttpResponse {
    HttpResponse::xml(status, format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"{code}\"><paired>{}</paired>{safe_fields}</root>",
        u8::from(paired),
    ))
}
