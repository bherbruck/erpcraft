//! A key and a self-signed certificate for a transport: what we give a
//! partner to check our signatures and to encrypt for us. AS2 partners
//! pin each other's certificates, so self-signed is what is usual; a
//! company that has one from a CA sets that instead.

use std::str::FromStr;
use std::time::Duration;

use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der, PublicKeyX509Der};
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::KeyPair as _;
use der::asn1::{BitString, ObjectIdentifier};
use der::{Any, Decode, Encode, EncodePem, Sequence};
use spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
use x509_cert::Certificate;
use x509_cert::name::Name;
use x509_cert::serial_number::SerialNumber;
use x509_cert::time::Validity;

use super::{As2Error, Failure};

const SHA256_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");

#[derive(Sequence)]
struct Tbs {
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT")]
    version: u8,
    serial_number: SerialNumber,
    signature: AlgorithmIdentifierOwned,
    issuer: Name,
    validity: Validity,
    subject: Name,
    subject_public_key_info: SubjectPublicKeyInfoOwned,
}

#[derive(Sequence)]
struct Signed {
    tbs: Tbs,
    algorithm: AlgorithmIdentifierOwned,
    signature: BitString,
}

/// A certificate and its key, as PEM.
pub struct Made {
    pub certificate_pem: String,
    pub key_pem: String,
    pub certificate: Certificate,
}

fn bad(message: impl Into<String>) -> As2Error {
    As2Error::new(Failure::Unexpected, message)
}

/// A new RSA key of 3072 bits and a certificate for it, signed by itself
/// with SHA-256, naming `common_name` (the AS2 identifier, usually) and
/// valid for `days` from now.
pub fn make(common_name: &str, days: u32) -> Result<Made, As2Error> {
    let pair = KeyPair::generate(KeySize::Rsa3072).map_err(|_| bad("no RSA key could be made"))?;
    let pkcs8: Pkcs8V1Der = pair
        .as_der()
        .map_err(|_| bad("the key cannot be written"))?;
    let public: PublicKeyX509Der = pair
        .public_key()
        .as_der()
        .map_err(|_| bad("the public key cannot be written"))?;
    let spki = SubjectPublicKeyInfoOwned::from_der(public.as_ref())
        .map_err(|_| bad("the public key cannot be read"))?;
    let clean: String = common_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || " .-_@".contains(*c))
        .take(64)
        .collect();
    let name = Name::from_str(&format!(
        "CN={},O=erpcraft AS2",
        if clean.trim().is_empty() {
            "erpcraft"
        } else {
            clean.trim()
        }
    ))
    .map_err(|_| bad("the certificate's name is not valid"))?;
    let mut serial = [0u8; 16];
    aws_lc_rs::rand::fill(&mut serial).map_err(|_| bad("no randomness"))?;
    serial[0] &= 0x7f;
    serial[0] |= 0x01;
    let algorithm = AlgorithmIdentifierOwned {
        oid: SHA256_WITH_RSA,
        parameters: Some(Any::null()),
    };
    let tbs = Tbs {
        version: 2,
        serial_number: SerialNumber::new(&serial).map_err(|_| bad("the serial is not valid"))?,
        signature: algorithm.clone(),
        issuer: name.clone(),
        validity: Validity::from_now(Duration::from_secs(u64::from(days.max(1)) * 86_400))
            .map_err(|_| bad("the validity is not valid"))?,
        subject: name,
        subject_public_key_info: spki,
    };
    let tbs_der = tbs
        .to_der()
        .map_err(|_| bad("the certificate cannot be written"))?;
    let signing = aws_lc_rs::signature::RsaKeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| bad("the key cannot sign"))?;
    let mut sig = vec![0u8; signing.public_modulus_len()];
    signing
        .sign(
            &aws_lc_rs::signature::RSA_PKCS1_SHA256,
            &aws_lc_rs::rand::SystemRandom::new(),
            &tbs_der,
            &mut sig,
        )
        .map_err(|_| bad("the certificate cannot be signed"))?;
    let signed = Signed {
        tbs,
        algorithm,
        signature: BitString::from_bytes(&sig).map_err(|_| bad("the signature is not valid"))?,
    };
    let der = signed
        .to_der()
        .map_err(|_| bad("the certificate cannot be written"))?;
    let certificate =
        Certificate::from_der(&der).map_err(|_| bad("the certificate made cannot be read"))?;
    let certificate_pem = certificate
        .to_pem(der::pem::LineEnding::LF)
        .map_err(|_| bad("the certificate cannot be written"))?;
    let key_pem = der::pem::encode_string("PRIVATE KEY", der::pem::LineEnding::LF, pkcs8.as_ref())
        .map_err(|_| bad("the key cannot be written"))?;
    Ok(Made {
        certificate_pem,
        key_pem,
        certificate,
    })
}

/// When a certificate stops being valid.
pub fn not_after(certificate: &Certificate) -> chrono::DateTime<chrono::Utc> {
    let at = certificate
        .tbs_certificate()
        .validity()
        .not_after
        .to_unix_duration();
    chrono::DateTime::from_timestamp(at.as_secs() as i64, 0).unwrap_or_default()
}

/// The SHA-256 of a certificate's DER, in hex with colons, as tools show
/// it.
pub fn fingerprint(certificate: &Certificate) -> String {
    let der = certificate.to_der().unwrap_or_default();
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &der)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_made_certificate_reads_back_and_goes_with_its_key() {
        let made = make("ACME AS2", 30).unwrap();
        let read = super::super::cms::certificate_from_pem(&made.certificate_pem).unwrap();
        assert_eq!(read, made.certificate);
        super::super::cms::OwnKey::from_pem(&made.certificate_pem, &made.key_pem).unwrap();
        let days = (not_after(&read) - chrono::Utc::now()).num_days();
        assert!((29..=30).contains(&days), "{days}");
        assert_eq!(fingerprint(&read).len(), 95);
        // Another key is not this certificate's.
        let other = make("OTHER", 1).unwrap();
        assert!(
            super::super::cms::OwnKey::from_pem(&made.certificate_pem, &other.key_pem).is_err()
        );
    }
}
