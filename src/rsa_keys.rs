//! RSA for the protocols that still speak it (Discord QR login, Rocket.Chat
//! E2EE, Steam password login), on AWS-LC's constant-time implementation.
//!
//! RustCrypto's `rsa` 0.9 leaks timing through its private-key operations
//! (the Marvin attack, RUSTSEC-2023-0071, issue #252); `aws-lc-rs` is already
//! in the tree through rustls and does not. This module is the only place the
//! daemon touches it, so the backends see raw big-endian components (what the
//! wire and JWKs carry) and never DER.
//!
//! AWS-LC takes and gives keys as DER; the one thing it cannot hand back is a
//! private key's components, which a Rocket.Chat JWK needs. For that there is
//! a small DER reader below that knows exactly the two shapes AWS-LC writes:
//! PKCS#8 `PrivateKeyInfo` wrapping a PKCS#1 `RSAPrivateKey`, and X.509
//! `SubjectPublicKeyInfo` wrapping a PKCS#1 `RSAPublicKey`.

use anyhow::{anyhow, bail, Context, Result};
use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rsa::{
    KeyPair, KeyPairComponents, KeySize, OaepPrivateDecryptingKey, OaepPublicEncryptingKey,
    Pkcs1PublicEncryptingKey, PrivateDecryptingKey, PublicEncryptingKey, PublicKeyComponents,
    OAEP_SHA256_MGF1SHA256,
};
use zeroize::Zeroizing;

pub use aws_lc_rs::rsa::{PrivateDecryptingKey as PrivateKey, PublicEncryptingKey as PublicKey};

/// An RSA private key's components, big-endian without leading zeros, as a
/// JWK (RFC 7518 section 6.3.2) names them. The private parts are wiped on drop.
pub struct PrivateComponents {
    pub n: Vec<u8>,
    pub e: Vec<u8>,
    pub d: Zeroizing<Vec<u8>>,
    pub p: Zeroizing<Vec<u8>>,
    pub q: Zeroizing<Vec<u8>>,
    pub dp: Zeroizing<Vec<u8>>,
    pub dq: Zeroizing<Vec<u8>>,
    pub qi: Zeroizing<Vec<u8>>,
}

/// A fresh 2048-bit key.
pub fn generate_2048() -> Result<PrivateDecryptingKey> {
    PrivateDecryptingKey::generate(KeySize::Rsa2048).map_err(|_| anyhow!("generating a 2048-bit RSA key"))
}

/// The public half of a private key.
pub fn public_of(key: &PrivateDecryptingKey) -> PublicEncryptingKey {
    key.public_key()
}

/// The X.509 `SubjectPublicKeyInfo` DER of a public key.
pub fn public_spki_der(key: &PublicEncryptingKey) -> Result<Vec<u8>> {
    Ok(key.as_der().map_err(|_| anyhow!("encoding the RSA public key"))?.as_ref().to_vec())
}

/// A public key from its modulus and exponent (big-endian; leading zeros allowed).
pub fn public_from_components(n: &[u8], e: &[u8]) -> Result<PublicEncryptingKey> {
    let comps = PublicKeyComponents { n: strip_zeros(n), e: strip_zeros(e) };
    comps.try_into().map_err(|_| anyhow!("not a usable RSA public key (2048 to 8192 bits)"))
}

/// A public key's modulus and exponent, big-endian without leading zeros.
pub fn public_components(key: &PublicEncryptingKey) -> Result<(Vec<u8>, Vec<u8>)> {
    let der = public_spki_der(key)?;
    parse_spki(&der).context("reading back the RSA public key")
}

/// A private key from its full set of components.
pub fn private_from_components(c: &PrivateComponents) -> Result<PrivateDecryptingKey> {
    let comps = KeyPairComponents {
        public_key: PublicKeyComponents { n: strip_zeros(&c.n), e: strip_zeros(&c.e) },
        d: strip_zeros(&c.d),
        p: strip_zeros(&c.p),
        q: strip_zeros(&c.q),
        dP: strip_zeros(&c.dp),
        dQ: strip_zeros(&c.dq),
        qInv: strip_zeros(&c.qi),
    };
    let pair = KeyPair::from_components(&comps).map_err(|e| anyhow!("not a consistent RSA private key: {e}"))?;
    let pkcs8 = pair.as_der().map_err(|_| anyhow!("encoding the RSA private key"))?;
    PrivateDecryptingKey::from_pkcs8(pkcs8.as_ref()).map_err(|e| anyhow!("loading the RSA private key: {e}"))
}

/// A private key's components.
pub fn private_components(key: &PrivateDecryptingKey) -> Result<PrivateComponents> {
    let pkcs8 = key.as_der().map_err(|_| anyhow!("encoding the RSA private key"))?;
    parse_pkcs8(pkcs8.as_ref()).context("reading back the RSA private key")
}

/// RSA-OAEP with SHA-256 and MGF1-SHA-256 (WebCrypto's `RSA-OAEP-256`).
pub fn oaep_sha256_encrypt(key: &PublicEncryptingKey, plaintext: &[u8]) -> Result<Vec<u8>> {
    let key = OaepPublicEncryptingKey::new(key.clone()).map_err(|_| anyhow!("not an RSA-OAEP key"))?;
    let mut out = vec![0u8; key.ciphertext_size()];
    let len = key
        .encrypt(&OAEP_SHA256_MGF1SHA256, plaintext, &mut out, None)
        .map_err(|_| anyhow!("RSA-OAEP encryption failed"))?
        .len();
    out.truncate(len);
    Ok(out)
}

/// The inverse of [`oaep_sha256_encrypt`].
pub fn oaep_sha256_decrypt(key: &PrivateDecryptingKey, ciphertext: &[u8]) -> Result<Vec<u8>> {
    let key = OaepPrivateDecryptingKey::new(key.clone()).map_err(|_| anyhow!("not an RSA-OAEP key"))?;
    let mut out = vec![0u8; key.min_output_size()];
    let len = key
        .decrypt(&OAEP_SHA256_MGF1SHA256, ciphertext, &mut out, None)
        .map_err(|_| anyhow!("RSA-OAEP decryption failed"))?
        .len();
    out.truncate(len);
    Ok(out)
}

/// RSAES-PKCS1-v1_5 encryption (what Steam's password login asks for).
pub fn pkcs1v15_encrypt(key: &PublicEncryptingKey, plaintext: &[u8]) -> Result<Vec<u8>> {
    let key = Pkcs1PublicEncryptingKey::new(key.clone()).map_err(|_| anyhow!("not an RSA key"))?;
    let mut out = vec![0u8; key.ciphertext_size()];
    let len = key
        .encrypt(plaintext, &mut out)
        .map_err(|_| anyhow!("RSA PKCS#1 v1.5 encryption failed"))?
        .len();
    out.truncate(len);
    Ok(out)
}

fn strip_zeros(b: &[u8]) -> Vec<u8> {
    let start = b.iter().position(|&x| x != 0).unwrap_or(b.len());
    b[start..].to_vec()
}

// --- DER reading -----------------------------------------------------------

const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_SEQUENCE: u8 = 0x30;
/// DER of the `rsaEncryption` OID, 1.2.840.113549.1.1.1.
const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// A cursor over DER bytes that reads one tag-length-value at a time.
struct Der<'a>(&'a [u8]);

impl<'a> Der<'a> {
    fn read(&mut self, tag: u8) -> Result<&'a [u8]> {
        let (&got, rest) = self.0.split_first().ok_or_else(|| anyhow!("DER ends early"))?;
        if got != tag {
            bail!("DER tag {got:#04x}, expected {tag:#04x}");
        }
        let (&first, mut rest) = rest.split_first().ok_or_else(|| anyhow!("DER length missing"))?;
        let len = if first < 0x80 {
            usize::from(first)
        } else {
            let n = usize::from(first & 0x7f);
            if n == 0 || n > 4 || rest.len() < n {
                bail!("DER length unsupported");
            }
            let (bytes, tail) = rest.split_at(n);
            rest = tail;
            if bytes[0] == 0 {
                bail!("DER length not minimal");
            }
            let len = bytes.iter().fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            if len < 0x80 {
                bail!("DER length not minimal");
            }
            len
        };
        if rest.len() < len {
            bail!("DER value runs past its end");
        }
        let (value, tail) = rest.split_at(len);
        self.0 = tail;
        Ok(value)
    }

    /// A non-negative INTEGER's magnitude, big-endian without leading zeros.
    fn uint(&mut self) -> Result<Vec<u8>> {
        let v = self.read(TAG_INTEGER)?;
        match v {
            [] => bail!("empty DER INTEGER"),
            [b, ..] if b & 0x80 != 0 => bail!("negative DER INTEGER"),
            _ => Ok(strip_zeros(v)),
        }
    }

    fn sequence(&mut self) -> Result<Der<'a>> {
        self.read(TAG_SEQUENCE).map(Der)
    }

    fn finish(&self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            bail!("trailing DER bytes")
        }
    }
}

/// `AlgorithmIdentifier { rsaEncryption, NULL }` (the NULL is optional on read).
fn expect_rsa_algorithm(der: &mut Der<'_>) -> Result<()> {
    let mut alg = der.sequence()?;
    if alg.read(0x06)? != OID_RSA_ENCRYPTION {
        bail!("not an rsaEncryption key");
    }
    if !alg.0.is_empty() {
        alg.read(0x05)?;
    }
    alg.finish()
}

/// X.509 `SubjectPublicKeyInfo` -> PKCS#1 `RSAPublicKey { n, e }`.
fn parse_spki(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut outer = Der(der);
    let mut spki = outer.sequence()?;
    outer.finish()?;
    expect_rsa_algorithm(&mut spki)?;
    let bits = spki.read(TAG_BIT_STRING)?;
    spki.finish()?;
    let (&unused, key) = bits.split_first().ok_or_else(|| anyhow!("empty BIT STRING"))?;
    if unused != 0 {
        bail!("BIT STRING with unused bits");
    }
    let mut outer = Der(key);
    let mut rsa = outer.sequence()?;
    outer.finish()?;
    let n = rsa.uint()?;
    let e = rsa.uint()?;
    rsa.finish()?;
    Ok((n, e))
}

/// PKCS#8 `PrivateKeyInfo` -> PKCS#1 `RSAPrivateKey` (two-prime, version 0).
fn parse_pkcs8(der: &[u8]) -> Result<PrivateComponents> {
    let mut outer = Der(der);
    let mut info = outer.sequence()?;
    outer.finish()?;
    if !info.uint()?.is_empty() {
        bail!("unsupported PKCS#8 version");
    }
    expect_rsa_algorithm(&mut info)?;
    let key = info.read(TAG_OCTET_STRING)?;
    // A v1 PrivateKeyInfo may carry [0] attributes after the key; AWS-LC writes none.
    info.finish()?;
    let mut outer = Der(key);
    let mut rsa = outer.sequence()?;
    outer.finish()?;
    if !rsa.uint()?.is_empty() {
        bail!("multi-prime RSA keys are not supported");
    }
    let c = PrivateComponents {
        n: rsa.uint()?,
        e: rsa.uint()?,
        d: Zeroizing::new(rsa.uint()?),
        p: Zeroizing::new(rsa.uint()?),
        q: Zeroizing::new(rsa.uint()?),
        dp: Zeroizing::new(rsa.uint()?),
        dq: Zeroizing::new(rsa.uint()?),
        qi: Zeroizing::new(rsa.uint()?),
    };
    rsa.finish()?;
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_round_trip_through_aws_lc() {
        let key = generate_2048().unwrap();
        let c = private_components(&key).unwrap();
        assert_eq!(c.n.len(), 256);
        assert_eq!(c.e, vec![0x01, 0x00, 0x01]);
        assert_eq!(c.p.len(), 128);
        let rebuilt = private_from_components(&c).unwrap();
        let c2 = private_components(&rebuilt).unwrap();
        assert_eq!((c.n.clone(), &*c.d, &*c.qi), (c2.n.clone(), &*c2.d, &*c2.qi));

        let (n, e) = public_components(&public_of(&key)).unwrap();
        assert_eq!((n.as_slice(), e.as_slice()), (c.n.as_slice(), c.e.as_slice()));
        // Leading zeros (as some encoders send) are tolerated.
        let mut padded = vec![0u8];
        padded.extend_from_slice(&n);
        let public = public_from_components(&padded, &e).unwrap();
        assert_eq!(public_spki_der(&public).unwrap(), public_spki_der(&public_of(&key)).unwrap());

        let ct = oaep_sha256_encrypt(&public, b"secret").unwrap();
        assert_eq!(ct.len(), 256);
        assert_eq!(oaep_sha256_decrypt(&rebuilt, &ct).unwrap(), b"secret");
        let mut flipped = ct.clone();
        flipped[10] ^= 1;
        assert!(oaep_sha256_decrypt(&rebuilt, &flipped).is_err());
    }

    #[test]
    fn pkcs1v15_ciphertext_has_key_size() {
        let key = generate_2048().unwrap();
        let ct = pkcs1v15_encrypt(&public_of(&key), b"hunter2").unwrap();
        assert_eq!(ct.len(), 256);
        let dec = aws_lc_rs::rsa::Pkcs1PrivateDecryptingKey::new(key).unwrap();
        let mut out = vec![0u8; dec.min_output_size()];
        assert_eq!(dec.decrypt(&ct, &mut out).unwrap(), b"hunter2");
    }

    #[test]
    fn rejects_inconsistent_or_small_keys() {
        let key = generate_2048().unwrap();
        let mut c = private_components(&key).unwrap();
        let last = c.d.len() - 1;
        c.d[last] ^= 2;
        assert!(private_from_components(&c).is_err());
        assert!(public_from_components(&[0xc5; 128], &[1, 0, 1]).is_err());
    }

    #[test]
    fn der_reader_refuses_malformed_input() {
        assert!(Der(&[0x02]).uint().is_err());
        assert!(Der(&[0x02, 0x00]).uint().is_err());
        assert!(Der(&[0x02, 0x01, 0x80]).uint().is_err());
        assert!(Der(&[0x02, 0x81, 0x01, 0x05]).uint().is_err()); // non-minimal length
        assert!(Der(&[0x02, 0x05, 0x01]).uint().is_err()); // runs past the end
        assert_eq!(Der(&[0x02, 0x02, 0x00, 0x80]).uint().unwrap(), vec![0x80]);
        assert!(parse_spki(&[0x30, 0x00]).is_err());
        assert!(parse_pkcs8(&[0x30, 0x03, 0x02, 0x01, 0x00]).is_err());
    }
}
