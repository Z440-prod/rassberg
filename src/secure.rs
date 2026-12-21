//! Cluster identity (shared key + private CA), secret storage, passwords and request signing. All primitives from ring.
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use ring::{aead, digest, hmac, pbkdf2, rand::*};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize, Clone)]
pub struct Cluster {
    pub key: String,
    pub ca_cert: String,
    pub ca_key: String,
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    SystemRandom::new().fill(&mut b).expect("system randomness");
    b
}
pub fn sha_hex(b: &[u8]) -> String {
    hex::encode(digest::digest(&digest::SHA256, b))
}
pub fn write_private(p: &Path, b: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(b)?;
    Ok(())
}

impl Cluster {
    pub fn create() -> Result<Cluster> {
        let kp = rcgen::KeyPair::generate()?;
        let mut p = rcgen::CertificateParams::new(vec![])?;
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        p.distinguished_name.push(rcgen::DnType::CommonName, "Rassberg private CA");
        p.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign, rcgen::KeyUsagePurpose::CrlSign];
        let now = chrono::Utc::now();
        use chrono::Datelike;
        p.not_before = rcgen::date_time_ymd(now.year() - 1, 1, 1);
        p.not_after = rcgen::date_time_ymd(now.year() + 10, 1, 1);
        let c = p.self_signed(&kp)?;
        Ok(Cluster { key: hex::encode(random::<32>()), ca_cert: c.pem(), ca_key: kp.serialize_pem() })
    }
    pub fn load(dir: &Path) -> Result<Cluster> {
        Ok(serde_json::from_slice(&std::fs::read(dir.join("cluster.json")).context("cluster.json missing: run `rassberg init` or import it from the other node")?)?)
    }
    pub fn save(&self, dir: &Path) -> Result<()> {
        write_private(&dir.join("cluster.json"), &serde_json::to_vec(self)?)
    }
    /// A fresh server certificate for this node, signed by the cluster CA. (cert chain PEM, key PEM)
    pub fn leaf(&self, names: &[String]) -> Result<(String, String)> {
        let ca_kp = rcgen::KeyPair::from_pem(&self.ca_key)?;
        let issuer = rcgen::Issuer::from_ca_cert_pem(&self.ca_cert, ca_kp)?;
        let kp = rcgen::KeyPair::generate()?;
        let mut p = rcgen::CertificateParams::new(names.to_vec())?;
        p.distinguished_name.push(rcgen::DnType::CommonName, "Rassberg node");
        p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        // Phones and browsers reject server certificates valid for much more than two years.
        let now = chrono::Utc::now();
        use chrono::Datelike;
        let (a, b) = (now - chrono::Duration::days(2), now + chrono::Duration::days(700));
        p.not_before = rcgen::date_time_ymd(a.year(), a.month() as u8, a.day() as u8);
        p.not_after = rcgen::date_time_ymd(b.year(), b.month() as u8, b.day() as u8);
        let c = p.signed_by(&kp, &issuer)?;
        Ok((format!("{}{}", c.pem(), self.ca_cert), kp.serialize_pem()))
    }
    fn derive(&self, label: &str) -> [u8; 32] {
        let k = hmac::Key::new(hmac::HMAC_SHA256, self.key.as_bytes());
        hmac::sign(&k, label.as_bytes()).as_ref().try_into().expect("32 bytes")
    }
    pub fn seal(&self, plain: &[u8]) -> Result<String> {
        let k = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &self.derive("vault")).map_err(|_| anyhow!("key"))?);
        let n = random::<12>();
        let mut b = plain.to_vec();
        k.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(n), aead::Aad::empty(), &mut b).map_err(|_| anyhow!("seal"))?;
        Ok(B64.encode([&n[..], &b].concat()))
    }
    pub fn open(&self, sealed: &str) -> Result<Vec<u8>> {
        let raw = B64.decode(sealed)?;
        if raw.len() < 28 {
            bail!("sealed value too short");
        }
        let k = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &self.derive("vault")).map_err(|_| anyhow!("key"))?);
        let mut b = raw[12..].to_vec();
        let n = aead::Nonce::assume_unique_for_key(raw[..12].try_into()?);
        let p = k.open_in_place(n, aead::Aad::empty(), &mut b).map_err(|_| anyhow!("cannot decrypt: wrong cluster key"))?;
        Ok(p.to_vec())
    }
    /// Signature for node-to-node requests.
    pub fn sign(&self, msg: &str) -> String {
        hex::encode(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &self.derive("sync")), msg.as_bytes()))
    }
    pub fn verify(&self, msg: &str, sig: &str) -> bool {
        hex::decode(sig).is_ok_and(|s| hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, &self.derive("sync")), msg.as_bytes(), &s).is_ok())
    }
}

const ROUNDS: std::num::NonZeroU32 = std::num::NonZeroU32::new(600_000).unwrap();
pub fn hash_password(pw: &str) -> String {
    let salt = random::<16>();
    let mut out = [0u8; 32];
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, ROUNDS, &salt, pw.as_bytes(), &mut out);
    format!("{}${}", hex::encode(salt), hex::encode(out))
}
pub fn check_password(pw: &str, stored: &str) -> bool {
    let Some((s, h)) = stored.split_once('$') else { return false };
    let (Ok(s), Ok(h)) = (hex::decode(s), hex::decode(h)) else { return false };
    pbkdf2::verify(pbkdf2::PBKDF2_HMAC_SHA256, ROUNDS, &s, pw.as_bytes(), &h).is_ok()
}

/// Ed25519 key from a PKCS#8 PEM block or a base64 32/64-byte seed (Robinhood's format).
pub fn ed25519(key: &str) -> Result<ring::signature::Ed25519KeyPair> {
    let der = B64.decode(pem_body(key)).context("private key is not valid base64/PEM")?;
    match der.len() {
        32 | 64 => ring::signature::Ed25519KeyPair::from_seed_unchecked(&der[..32]),
        _ => ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der),
    }
    .map_err(|e| anyhow!("not an Ed25519 private key: {e}"))
}
fn pem_body(s: &str) -> String {
    s.lines().filter(|l| !l.starts_with("-----")).flat_map(|l| l.chars()).filter(|c| !c.is_whitespace()).collect()
}

pub fn hmac_hex(secret: &str, msg: &str) -> String {
    hex::encode(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()), msg.as_bytes()))
}

/// RS256 token for Enable Banking.
pub fn enable_banking_jwt(app_id: &str, pem: &str, now: i64) -> Result<String> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as U;
    let der = B64.decode(pem_body(pem)).context("PEM")?;
    let kp = if pem.contains("BEGIN RSA PRIVATE KEY") { ring::signature::RsaKeyPair::from_der(&der) } else { ring::signature::RsaKeyPair::from_pkcs8(&der) }
        .map_err(|e| anyhow!("not a usable RSA private key: {e}"))?;
    let h = U.encode(serde_json::json!({"typ":"JWT","alg":"RS256","kid":app_id}).to_string());
    let b = U.encode(serde_json::json!({"iss":"enablebanking.com","aud":"api.enablebanking.com","iat":now,"exp":now+3600}).to_string());
    let msg = format!("{h}.{b}");
    let mut sig = vec![0; kp.public().modulus_len()];
    kp.sign(&ring::signature::RSA_PKCS1_SHA256, &SystemRandom::new(), msg.as_bytes(), &mut sig).map_err(|_| anyhow!("RSA signing failed"))?;
    Ok(format!("{msg}.{}", U.encode(sig)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binance_documented_signature() {
        // Example from Binance's REST API documentation (SIGNED endpoint, HMAC SHA256).
        let q = "symbol=LTCBTC&side=BUY&type=LIMIT&timeInForce=GTC&quantity=1&price=0.1&recvWindow=5000&timestamp=1499827319559";
        assert_eq!(hmac_hex("NhqPtmdSJYdKjVHjA7PZj4Mge3R5YNiP1e3UZjInClVN65XAbvqqM6A7H5fATj0j", q), "c8db56825ae71d6d79447849e617115f4a920fa2acdcab2b053c4b2838bd6b71");
    }
    #[test]
    fn vault_and_passwords() {
        let c = Cluster::create().unwrap();
        let s = c.seal(b"secret").unwrap();
        assert_eq!(c.open(&s).unwrap(), b"secret");
        assert!(Cluster::create().unwrap().open(&s).is_err());
        let h = hash_password("raspberry");
        assert!(check_password("raspberry", &h) && !check_password("blackberry", &h));
        let (chain, _) = c.leaf(&["clip-scout.local".into(), "192.168.1.105".into()]).unwrap();
        assert_eq!(chain.matches("BEGIN CERTIFICATE").count(), 2);
    }
    #[test]
    fn ed25519_rfc8032_vector() {
        let seed = hex::decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60").unwrap();
        let k = ed25519(&B64.encode(seed)).unwrap();
        assert!(hex::encode(k.sign(b"")).starts_with("e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"));
    }
}
