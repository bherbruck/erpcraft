//! Signing, verifying, encrypting, decrypting and compressing as CMS
//! (RFC 5652, RFC 3274): the one place that touches the crypto crates.
//! The structures are RustCrypto's `cms` and `x509-cert`; every key
//! operation, digest and cipher is aws-lc-rs.
//!
//! What a partner sends is read under limits and may be BER, as Java and
//! OpenSSL write it (lengths left open, octet strings in pieces): it is
//! brought to definite lengths before the DER structures read it.
//! Certificates are pinned: a signature is checked against the partner's
//! certificate on record, never against one the message carries, and no
//! chain is followed.

use aws_lc_rs::cipher::{
    AES_128, AES_192, AES_256, DecryptionContext, PaddedBlockDecryptingKey,
    PaddedBlockEncryptingKey, UnboundCipherKey,
};
use aws_lc_rs::rsa::{
    OAEP_SHA1_MGF1SHA1, OAEP_SHA256_MGF1SHA256, OaepPrivateDecryptingKey,
    Pkcs1PrivateDecryptingKey, Pkcs1PublicEncryptingKey, PrivateDecryptingKey, PublicEncryptingKey,
};
use aws_lc_rs::signature::{self, KeyPair as _, RsaKeyPair, UnparsedPublicKey};
use cms::cert::IssuerAndSerialNumber;
use cms::compressed_data::CompressedData;
use cms::content_info::{CmsVersion, ContentInfo};
use cms::enveloped_data::{
    EncryptedContentInfo, EnvelopedData, KeyTransRecipientInfo, RecipientIdentifier, RecipientInfo,
    RecipientInfos,
};
use cms::signed_data::{
    CertificateSet, EncapsulatedContentInfo, SignedData, SignerIdentifier, SignerInfo, SignerInfos,
};
use der::asn1::{ObjectIdentifier, OctetString, SetOfVec};
use der::{Any, Decode, Encode};
use spki::AlgorithmIdentifierOwned;
use std::io::Read;
use x509_cert::Certificate;
use x509_cert::attr::Attribute;

use super::{As2Error, Failure};

const ID_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.1");
const ID_SIGNED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2");
const ID_ENVELOPED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.3");
const ID_COMPRESSED_DATA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.16.1.9");
const ZLIB: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.16.3.8");
const CONTENT_TYPE: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.3");
const MESSAGE_DIGEST: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4");
const SIGNING_TIME: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.5");
const RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
const RSAES_OAEP: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.7");
const SHA1_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.5");
const SHA256_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
const SHA384_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.12");
const SHA512_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.13");
const SHA1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.14.3.2.26");
const SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
const SHA384: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.2");
const SHA512: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.3");
const AES128_CBC: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.1.2");
const AES192_CBC: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.1.22");
const AES256_CBC: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.1.42");
const DES_EDE3_CBC: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.3.7");

/// The most bytes of CMS read from a partner, and the most nesting.
const MAX_CMS: usize = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 48;
const MAX_NODES: usize = 200_000;

/// A digest algorithm, for signatures and the MIC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Digest {
    /// SHA-1: only where a transport allows legacy algorithms.
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Digest {
    fn oid(self) -> ObjectIdentifier {
        match self {
            Digest::Sha1 => SHA1,
            Digest::Sha256 => SHA256,
            Digest::Sha384 => SHA384,
            Digest::Sha512 => SHA512,
        }
    }

    fn from_oid(oid: &ObjectIdentifier) -> Option<Digest> {
        [Digest::Sha1, Digest::Sha256, Digest::Sha384, Digest::Sha512]
            .into_iter()
            .find(|d| d.oid() == *oid)
    }

    /// The name AS2 writes in `micalg` and after a MIC: `sha-256`.
    pub fn name(self) -> &'static str {
        match self {
            Digest::Sha1 => "sha1",
            Digest::Sha256 => "sha-256",
            Digest::Sha384 => "sha-384",
            Digest::Sha512 => "sha-512",
        }
    }

    /// The algorithm a name stands for, as partners write it (`sha256`,
    /// `sha-256`, `SHA256`; `sha1`, `sha-1`).
    pub fn from_name(name: &str) -> Option<Digest> {
        let n: String = name
            .trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| *c != '-' && *c != '_')
            .collect();
        match n.as_str() {
            "sha1" => Some(Digest::Sha1),
            "sha256" => Some(Digest::Sha256),
            "sha384" => Some(Digest::Sha384),
            "sha512" => Some(Digest::Sha512),
            _ => None,
        }
    }

    pub fn is_legacy(self) -> bool {
        self == Digest::Sha1
    }

    pub fn hash(self, bytes: &[u8]) -> Vec<u8> {
        let algorithm = match self {
            Digest::Sha1 => &aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY,
            Digest::Sha256 => &aws_lc_rs::digest::SHA256,
            Digest::Sha384 => &aws_lc_rs::digest::SHA384,
            Digest::Sha512 => &aws_lc_rs::digest::SHA512,
        };
        aws_lc_rs::digest::digest(algorithm, bytes)
            .as_ref()
            .to_vec()
    }

    fn signing(self) -> &'static signature::RsaSignatureEncoding {
        match self {
            // aws-lc-rs signs with SHA-1 only for legacy use; we never sign
            // with it, so a SHA-1 transport still gets SHA-256 from us.
            Digest::Sha1 | Digest::Sha256 => &signature::RSA_PKCS1_SHA256,
            Digest::Sha384 => &signature::RSA_PKCS1_SHA384,
            Digest::Sha512 => &signature::RSA_PKCS1_SHA512,
        }
    }

    fn verifying(self) -> &'static signature::RsaParameters {
        match self {
            Digest::Sha1 => &signature::RSA_PKCS1_2048_8192_SHA1_FOR_LEGACY_USE_ONLY,
            Digest::Sha256 => &signature::RSA_PKCS1_2048_8192_SHA256,
            Digest::Sha384 => &signature::RSA_PKCS1_2048_8192_SHA384,
            Digest::Sha512 => &signature::RSA_PKCS1_2048_8192_SHA512,
        }
    }

    /// What we sign with when asked for this digest.
    pub fn for_signing(self) -> Digest {
        if self == Digest::Sha1 {
            Digest::Sha256
        } else {
            self
        }
    }
}

/// A content-encryption algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cipher {
    Aes128,
    Aes192,
    Aes256,
}

impl Cipher {
    fn oid(self) -> ObjectIdentifier {
        match self {
            Cipher::Aes128 => AES128_CBC,
            Cipher::Aes192 => AES192_CBC,
            Cipher::Aes256 => AES256_CBC,
        }
    }

    fn algorithm(self) -> &'static aws_lc_rs::cipher::Algorithm {
        match self {
            Cipher::Aes128 => &AES_128,
            Cipher::Aes192 => &AES_192,
            Cipher::Aes256 => &AES_256,
        }
    }

    fn key_len(self) -> usize {
        match self {
            Cipher::Aes128 => 16,
            Cipher::Aes192 => 24,
            Cipher::Aes256 => 32,
        }
    }

    /// The name a transport records: `aes128-cbc`, `aes192-cbc`,
    /// `aes256-cbc`.
    pub fn name(self) -> &'static str {
        match self {
            Cipher::Aes128 => "aes128-cbc",
            Cipher::Aes192 => "aes192-cbc",
            Cipher::Aes256 => "aes256-cbc",
        }
    }

    pub fn from_name(name: &str) -> Option<Cipher> {
        match name.trim().to_ascii_lowercase().as_str() {
            "aes128-cbc" | "aes128" | "aes_128_cbc" => Some(Cipher::Aes128),
            "aes192-cbc" | "aes192" | "aes_192_cbc" => Some(Cipher::Aes192),
            "aes256-cbc" | "aes256" | "aes_256_cbc" => Some(Cipher::Aes256),
            _ => None,
        }
    }
}

fn bad(failure: Failure, message: impl Into<String>) -> As2Error {
    As2Error::new(failure, message)
}

// --------------------------------------------------------------- keys

/// Our certificate and the private key that goes with it.
pub struct OwnKey {
    pub certificate: Certificate,
    signing: RsaKeyPair,
    /// The key as PKCS #8, from which a decrypting key is made when one
    /// is needed.
    pkcs8: Vec<u8>,
}

impl OwnKey {
    /// From a certificate (PEM) and its private key (PEM, PKCS #8 or
    /// PKCS #1 RSA). Refused when the key is not the certificate's.
    pub fn from_pem(certificate: &str, key: &str) -> Result<OwnKey, As2Error> {
        let certificate = certificate_from_pem(certificate)?;
        let (label, der) = der::pem::decode_vec(key.trim().as_bytes())
            .map_err(|_| bad(Failure::Unexpected, "the private key is not PEM"))?;
        let pkcs8 = match label {
            "PRIVATE KEY" => der,
            "RSA PRIVATE KEY" => {
                // PKCS #1: aws-lc-rs reads it for signing; for decrypting it
                // wants PKCS #8, which the signing key writes back out.
                let pair = RsaKeyPair::from_der(&der)
                    .map_err(|_| bad(Failure::Unexpected, "the RSA private key is not valid"))?;
                use aws_lc_rs::encoding::AsDer;
                let doc: aws_lc_rs::encoding::Pkcs8V1Der = pair
                    .as_der()
                    .map_err(|_| bad(Failure::Unexpected, "the RSA private key cannot be read"))?;
                doc.as_ref().to_vec()
            }
            _ => {
                return Err(bad(
                    Failure::Unexpected,
                    "the private key is not an unencrypted PKCS #8 or RSA key",
                ));
            }
        };
        Self::from_pkcs8(certificate, &pkcs8)
    }

    pub fn from_pkcs8(certificate: Certificate, pkcs8: &[u8]) -> Result<OwnKey, As2Error> {
        let signing = RsaKeyPair::from_pkcs8(pkcs8)
            .map_err(|_| bad(Failure::Unexpected, "the private key is not an RSA key"))?;
        PrivateDecryptingKey::from_pkcs8(pkcs8)
            .map_err(|_| bad(Failure::Unexpected, "the private key is not an RSA key"))?;
        let ours = signing.public_key().as_ref().to_vec();
        if rsa_public_key(&certificate)? != ours {
            return Err(bad(
                Failure::Unexpected,
                "the private key is not the certificate's",
            ));
        }
        Ok(OwnKey {
            certificate,
            signing,
            pkcs8: pkcs8.to_vec(),
        })
    }

    /// The same key again (aws-lc-rs keys are not `Clone`).
    pub fn try_clone(&self) -> Result<OwnKey, As2Error> {
        Self::from_pkcs8(self.certificate.clone(), &self.pkcs8)
    }

    fn issuer_and_serial(&self) -> IssuerAndSerialNumber {
        issuer_and_serial(&self.certificate)
    }
}

/// A certificate from PEM (the first one in it).
pub fn certificate_from_pem(pem: &str) -> Result<Certificate, As2Error> {
    use der::DecodePem;
    Certificate::from_pem(pem.trim().as_bytes()).map_err(|_| {
        bad(
            Failure::Unexpected,
            "the certificate is not a PEM certificate",
        )
    })
}

/// A certificate as PEM.
pub fn certificate_to_pem(certificate: &Certificate) -> String {
    use der::EncodePem;
    certificate
        .to_pem(der::pem::LineEnding::LF)
        .unwrap_or_default()
}

fn issuer_and_serial(certificate: &Certificate) -> IssuerAndSerialNumber {
    let tbs = certificate.tbs_certificate();
    IssuerAndSerialNumber {
        issuer: tbs.issuer().clone(),
        serial_number: tbs.serial_number().clone(),
    }
}

/// The RSA public key of a certificate (PKCS #1 RSAPublicKey), refused
/// when it is not RSA.
fn rsa_public_key(certificate: &Certificate) -> Result<Vec<u8>, As2Error> {
    let spki = certificate.tbs_certificate().subject_public_key_info();
    if spki.algorithm.oid != RSA_ENCRYPTION {
        return Err(bad(
            Failure::Unexpected,
            "the certificate's key is not RSA; AS2 here signs and encrypts with RSA",
        ));
    }
    spki.subject_public_key
        .as_bytes()
        .map(<[u8]>::to_vec)
        .ok_or_else(|| bad(Failure::Unexpected, "the certificate's key cannot be read"))
}

// --------------------------------------------------------------- BER

/// A TLV read from BER.
enum Node {
    Primitive(u8, Vec<u8>),
    Constructed(u8, Vec<Node>),
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    nodes: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8, As2Error> {
        let b = *self
            .bytes
            .get(self.at)
            .ok_or_else(|| bad(Failure::Unexpected, "the CMS structure is cut short"))?;
        self.at += 1;
        Ok(b)
    }

    fn node(&mut self, depth: usize) -> Result<Node, As2Error> {
        if depth > MAX_DEPTH {
            return Err(bad(
                Failure::Unexpected,
                "the CMS structure is nested too deep",
            ));
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(bad(
                Failure::Unexpected,
                "the CMS structure has too many parts",
            ));
        }
        let tag = self.byte()?;
        if tag & 0x1f == 0x1f {
            return Err(bad(
                Failure::Unexpected,
                "the CMS structure uses a tag beyond 30",
            ));
        }
        let constructed = tag & 0x20 != 0;
        let first = self.byte()?;
        let length = if first == 0x80 {
            None
        } else if first & 0x80 == 0 {
            Some(first as usize)
        } else {
            let n = (first & 0x7f) as usize;
            if n > 4 {
                return Err(bad(Failure::Unexpected, "a CMS length is too long"));
            }
            let mut len = 0usize;
            for _ in 0..n {
                len = len << 8 | self.byte()? as usize;
            }
            Some(len)
        };
        match (constructed, length) {
            (false, None) => Err(bad(
                Failure::Unexpected,
                "a primitive CMS value has an open length",
            )),
            (false, Some(len)) => {
                let end = self
                    .at
                    .checked_add(len)
                    .filter(|e| *e <= self.bytes.len())
                    .ok_or_else(|| bad(Failure::Unexpected, "the CMS structure is cut short"))?;
                let data = self.bytes[self.at..end].to_vec();
                self.at = end;
                Ok(Node::Primitive(tag, data))
            }
            (true, Some(len)) => {
                let end = self
                    .at
                    .checked_add(len)
                    .filter(|e| *e <= self.bytes.len())
                    .ok_or_else(|| bad(Failure::Unexpected, "the CMS structure is cut short"))?;
                let mut children = Vec::new();
                while self.at < end {
                    children.push(self.node(depth + 1)?);
                }
                if self.at != end {
                    return Err(bad(Failure::Unexpected, "a CMS value overruns its length"));
                }
                Ok(Node::Constructed(tag, children))
            }
            (true, None) => {
                let mut children = Vec::new();
                loop {
                    if self.bytes.get(self.at..self.at + 2) == Some(&[0, 0]) {
                        self.at += 2;
                        break;
                    }
                    if self.at >= self.bytes.len() {
                        return Err(bad(Failure::Unexpected, "the CMS structure is cut short"));
                    }
                    children.push(self.node(depth + 1)?);
                }
                Ok(Node::Constructed(tag, children))
            }
        }
    }
}

/// The octets of an octet string written in pieces.
fn concat(children: &[Node]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for child in children {
        match child {
            Node::Primitive(0x04, data) => out.extend_from_slice(data),
            Node::Constructed(0x24, inner) => out.extend(concat(inner)?),
            _ => return None,
        }
    }
    Some(out)
}

fn normalize_node(node: Node) -> Node {
    match node {
        Node::Primitive(tag, data) => Node::Primitive(tag, data),
        Node::Constructed(0x24, children) => match concat(&children) {
            Some(data) => Node::Primitive(0x04, data),
            None => Node::Constructed(0x24, children),
        },
        Node::Constructed(0x30, children) => {
            // EncryptedContentInfo: OID, algorithm, [0] IMPLICIT OCTET
            // STRING, which BER writers send in pieces.
            let shaped = children.len() == 3
                && matches!(children[0], Node::Primitive(0x06, _))
                && matches!(children[1], Node::Constructed(0x30, _))
                && matches!(&children[2], Node::Constructed(0xa0, c) if !c.is_empty() && concat(c).is_some());
            let mut children: Vec<Node> = children.into_iter().map(normalize_node).collect();
            if shaped && let Node::Constructed(_, pieces) = &children[2] {
                let data = concat(pieces).unwrap_or_default();
                children[2] = Node::Primitive(0x80, data);
            }
            Node::Constructed(0x30, children)
        }
        Node::Constructed(tag, children) => {
            Node::Constructed(tag, children.into_iter().map(normalize_node).collect())
        }
    }
}

fn encode_node(node: &Node, out: &mut Vec<u8>) {
    let (tag, content) = match node {
        Node::Primitive(tag, data) => (*tag, data.clone()),
        Node::Constructed(tag, children) => {
            let mut inner = Vec::new();
            for child in children {
                encode_node(child, &mut inner);
            }
            (*tag, inner)
        }
    };
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
    out.extend_from_slice(&content);
}

/// BER as a partner may write it, with definite lengths and octet strings
/// in one piece, so the DER structures can read it.
pub fn normalize(bytes: &[u8]) -> Result<Vec<u8>, As2Error> {
    if bytes.len() > MAX_CMS {
        return Err(bad(
            Failure::Unexpected,
            "the CMS structure is larger than 16 MiB",
        ));
    }
    let mut reader = Reader {
        bytes,
        at: 0,
        nodes: 0,
    };
    let node = reader.node(0)?;
    let mut out = Vec::with_capacity(bytes.len());
    encode_node(&normalize_node(node), &mut out);
    Ok(out)
}

fn content_info(bytes: &[u8], expected: ObjectIdentifier, what: &str) -> Result<Any, As2Error> {
    let normal = normalize(bytes)?;
    let info = ContentInfo::from_der(&normal)
        .map_err(|e| bad(Failure::Unexpected, format!("the {what} is not CMS: {e}")))?;
    if info.content_type != expected {
        return Err(bad(
            Failure::Unexpected,
            format!("the {what} is CMS of another kind ({})", info.content_type),
        ));
    }
    Ok(info.content)
}

fn wrap<T: der::EncodeValue + der::Tagged>(content_type: ObjectIdentifier, value: &T) -> Vec<u8> {
    let info = ContentInfo {
        content_type,
        content: Any::encode_from(value).expect("a CMS structure encodes"),
    };
    info.to_der().expect("a CMS structure encodes")
}

fn attribute(oid: ObjectIdentifier, value: Any) -> Attribute {
    Attribute {
        oid,
        values: SetOfVec::try_from(vec![value]).expect("one value"),
    }
}

// --------------------------------------------------------------- sign

/// A detached signature over `content` (the exact bytes of a MIME part),
/// as `application/pkcs7-signature` carries it: SignedData without its
/// content, with our certificate.
pub fn sign(content: &[u8], key: &OwnKey, digest: Digest) -> Result<Vec<u8>, As2Error> {
    let digest = digest.for_signing();
    let hash = digest.hash(content);
    let now = x509_cert::time::Time::now()
        .map_err(|_| bad(Failure::Unexpected, "the clock cannot be read"))?;
    let attrs = vec![
        attribute(CONTENT_TYPE, Any::encode_from(&ID_DATA).expect("an OID")),
        attribute(SIGNING_TIME, Any::encode_from(&now).expect("a time")),
        attribute(
            MESSAGE_DIGEST,
            Any::encode_from(&OctetString::new(hash).expect("a digest")).expect("a digest"),
        ),
    ];
    let attrs = SetOfVec::try_from(attrs).expect("three attributes");
    let signed = attrs.to_der().expect("attributes encode");
    let mut sig = vec![0u8; key.signing.public_modulus_len()];
    key.signing
        .sign(
            digest.signing(),
            &aws_lc_rs::rand::SystemRandom::new(),
            &signed,
            &mut sig,
        )
        .map_err(|_| bad(Failure::Unexpected, "signing failed"))?;
    let digest_alg = AlgorithmIdentifierOwned {
        oid: digest.oid(),
        parameters: None,
    };
    let signer = SignerInfo {
        version: CmsVersion::V1,
        sid: SignerIdentifier::IssuerAndSerialNumber(key.issuer_and_serial()),
        digest_alg: digest_alg.clone(),
        signed_attrs: Some(attrs),
        signature_algorithm: AlgorithmIdentifierOwned {
            oid: RSA_ENCRYPTION,
            parameters: Some(Any::null()),
        },
        signature: OctetString::new(sig).expect("a signature"),
        unsigned_attrs: None,
    };
    let data = SignedData {
        version: CmsVersion::V1,
        digest_algorithms: SetOfVec::try_from(vec![digest_alg]).expect("one algorithm"),
        encap_content_info: EncapsulatedContentInfo {
            econtent_type: ID_DATA,
            econtent: None,
        },
        certificates: Some(
            CertificateSet::try_from(vec![cms::cert::CertificateChoices::Certificate(
                key.certificate.clone(),
            )])
            .expect("one certificate"),
        ),
        crls: None,
        signer_infos: SignerInfos::try_from(vec![signer]).expect("one signer"),
    };
    Ok(wrap(ID_SIGNED_DATA, &data))
}

/// Check a detached signature over `content` against the partner's
/// certificates on record. Returns the digest algorithm it used, which
/// the MIC is computed with.
pub fn verify(
    content: &[u8],
    signature_der: &[u8],
    certificates: &[Certificate],
    allow_legacy: bool,
) -> Result<Digest, As2Error> {
    let any = content_info(signature_der, ID_SIGNED_DATA, "signature")
        .map_err(|e| bad(Failure::Authentication, e.message))?;
    let data: SignedData = any.decode_as().map_err(|e| {
        bad(
            Failure::Authentication,
            format!("the signature is not SignedData: {e}"),
        )
    })?;
    if data.encap_content_info.econtent.is_some() {
        return Err(bad(
            Failure::Authentication,
            "the signature is not detached: it carries content of its own",
        ));
    }
    let keys: Vec<Vec<u8>> = certificates
        .iter()
        .filter_map(|c| rsa_public_key(c).ok())
        .collect();
    if keys.is_empty() {
        return Err(bad(
            Failure::Authentication,
            "no certificate of the partner is on record to check its signature",
        ));
    }
    let mut last = bad(Failure::Authentication, "the signature has no signer");
    for signer in data.signer_infos.0.iter() {
        match verify_signer(content, signer, &keys, allow_legacy) {
            Ok(digest) => return Ok(digest),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn verify_signer(
    content: &[u8],
    signer: &SignerInfo,
    keys: &[Vec<u8>],
    allow_legacy: bool,
) -> Result<Digest, As2Error> {
    let digest = Digest::from_oid(&signer.digest_alg.oid).ok_or_else(|| {
        bad(
            Failure::InsufficientSecurity,
            format!(
                "the signature's digest {} is not supported",
                signer.digest_alg.oid
            ),
        )
    })?;
    if digest.is_legacy() && !allow_legacy {
        return Err(bad(
            Failure::InsufficientSecurity,
            "the message is signed with SHA-1, which this transport does not allow",
        ));
    }
    match signer.signature_algorithm.oid {
        RSA_ENCRYPTION => {}
        oid if oid == SHA1_WITH_RSA && digest == Digest::Sha1 => {}
        oid if oid == SHA256_WITH_RSA && digest == Digest::Sha256 => {}
        oid if oid == SHA384_WITH_RSA && digest == Digest::Sha384 => {}
        oid if oid == SHA512_WITH_RSA && digest == Digest::Sha512 => {}
        oid => {
            return Err(bad(
                Failure::InsufficientSecurity,
                format!("the signature algorithm {oid} is not supported"),
            ));
        }
    }
    let attrs = signer.signed_attrs.as_ref().ok_or_else(|| {
        bad(
            Failure::Authentication,
            "the signature has no signed attributes",
        )
    })?;
    let mut found_digest = None;
    let mut found_type = None;
    for attr in attrs.iter() {
        let value = attr.values.iter().next();
        if attr.oid == MESSAGE_DIGEST {
            found_digest = value.and_then(|v| v.decode_as::<OctetString>().ok());
        } else if attr.oid == CONTENT_TYPE {
            found_type = value.and_then(|v| v.decode_as::<ObjectIdentifier>().ok());
        }
    }
    if found_type != Some(ID_DATA) {
        return Err(bad(
            Failure::Authentication,
            "the signature does not say it signs data",
        ));
    }
    let expected = digest.hash(content);
    let given = found_digest
        .ok_or_else(|| bad(Failure::Authentication, "the signature carries no digest"))?;
    if !constant_eq(given.as_bytes(), &expected) {
        return Err(bad(
            Failure::Integrity,
            "the content is not what was signed: its digest differs",
        ));
    }
    let signed = attrs.to_der().map_err(|_| {
        bad(
            Failure::Authentication,
            "the signed attributes do not encode",
        )
    })?;
    for key in keys {
        if UnparsedPublicKey::new(digest.verifying(), key)
            .verify(&signed, signer.signature.as_bytes())
            .is_ok()
        {
            return Ok(digest);
        }
    }
    Err(bad(
        Failure::Authentication,
        "the signature does not verify against the partner's certificate",
    ))
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// --------------------------------------------------------------- encrypt

/// `content` encrypted for the holder of `certificate`: EnvelopedData,
/// the key transported with RSA (PKCS #1 v1.5, which every AS2 partner
/// reads), the content in AES-CBC.
pub fn encrypt(
    content: &[u8],
    certificate: &Certificate,
    cipher: Cipher,
) -> Result<Vec<u8>, As2Error> {
    let mut cek = vec![0u8; cipher.key_len()];
    aws_lc_rs::rand::fill(&mut cek).map_err(|_| bad(Failure::Unexpected, "no randomness"))?;
    let key = UnboundCipherKey::new(cipher.algorithm(), &cek)
        .map_err(|_| bad(Failure::Unexpected, "the content key is not valid"))?;
    let encrypting = PaddedBlockEncryptingKey::cbc_pkcs7(key)
        .map_err(|_| bad(Failure::Unexpected, "the cipher cannot be set up"))?;
    let mut data = content.to_vec();
    let context = encrypting
        .encrypt(&mut data)
        .map_err(|_| bad(Failure::Unexpected, "encrypting failed"))?;
    let iv: &[u8] = (&context)
        .try_into()
        .map_err(|_| bad(Failure::Unexpected, "the cipher gave no IV"))?;
    let iv = iv.to_vec();
    let spki = certificate
        .tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(|_| bad(Failure::Unexpected, "the partner's key does not encode"))?;
    let public = PublicEncryptingKey::from_der(&spki).map_err(|_| {
        bad(
            Failure::Unexpected,
            "the partner's certificate has no RSA key",
        )
    })?;
    let public = Pkcs1PublicEncryptingKey::new(public)
        .map_err(|_| bad(Failure::Unexpected, "the partner's RSA key cannot encrypt"))?;
    let mut wrapped = vec![0u8; public.ciphertext_size()];
    let wrapped = public
        .encrypt(&cek, &mut wrapped)
        .map_err(|_| bad(Failure::Unexpected, "the content key cannot be encrypted"))?
        .to_vec();
    let recipient = RecipientInfo::Ktri(KeyTransRecipientInfo {
        version: CmsVersion::V0,
        rid: RecipientIdentifier::IssuerAndSerialNumber(issuer_and_serial(certificate)),
        key_enc_alg: AlgorithmIdentifierOwned {
            oid: RSA_ENCRYPTION,
            parameters: Some(Any::null()),
        },
        enc_key: OctetString::new(wrapped).expect("a key"),
    });
    let enveloped = EnvelopedData {
        version: CmsVersion::V0,
        originator_info: None,
        recip_infos: RecipientInfos::try_from(vec![recipient]).expect("one recipient"),
        encrypted_content: EncryptedContentInfo {
            content_type: ID_DATA,
            content_enc_alg: AlgorithmIdentifierOwned {
                oid: cipher.oid(),
                parameters: Some(
                    Any::encode_from(&OctetString::new(iv).expect("an IV")).expect("an IV"),
                ),
            },
            encrypted_content: Some(OctetString::new(data).expect("content")),
        },
        unprotected_attrs: None,
    };
    Ok(wrap(ID_ENVELOPED_DATA, &enveloped))
}

/// Decrypt EnvelopedData with one of our keys: the one the recipient
/// names, else each in turn.
pub fn decrypt(bytes: &[u8], keys: &[OwnKey], allow_legacy: bool) -> Result<Vec<u8>, As2Error> {
    let any = content_info(bytes, ID_ENVELOPED_DATA, "encrypted message")
        .map_err(|e| bad(Failure::Decryption, e.message))?;
    let data: EnvelopedData = any.decode_as().map_err(|e| {
        bad(
            Failure::Decryption,
            format!("the encrypted message is not EnvelopedData: {e}"),
        )
    })?;
    let algorithm = &data.encrypted_content.content_enc_alg;
    let cipher = match algorithm.oid {
        AES128_CBC => Cipher::Aes128,
        AES192_CBC => Cipher::Aes192,
        AES256_CBC => Cipher::Aes256,
        DES_EDE3_CBC => {
            return Err(bad(
                Failure::InsufficientSecurity,
                if allow_legacy {
                    "the message is encrypted with 3DES, which is not supported here; ask the \
                     partner for AES"
                } else {
                    "the message is encrypted with 3DES, which this transport does not allow"
                },
            ));
        }
        oid => {
            return Err(bad(
                Failure::Decryption,
                format!("the content cipher {oid} is not supported"),
            ));
        }
    };
    let iv: OctetString = algorithm
        .parameters
        .as_ref()
        .and_then(|p| p.decode_as().ok())
        .ok_or_else(|| bad(Failure::Decryption, "the content cipher names no IV"))?;
    let iv: [u8; 16] = iv
        .as_bytes()
        .try_into()
        .map_err(|_| bad(Failure::Decryption, "the IV is not 16 bytes"))?;
    let mut encrypted = data
        .encrypted_content
        .encrypted_content
        .as_ref()
        .map(|c| c.as_bytes().to_vec())
        .ok_or_else(|| bad(Failure::Decryption, "the encrypted message has no content"))?;
    let recipients: Vec<&KeyTransRecipientInfo> = data
        .recip_infos
        .0
        .iter()
        .filter_map(|r| match r {
            RecipientInfo::Ktri(k) => Some(k),
            _ => None,
        })
        .collect();
    if recipients.is_empty() {
        return Err(bad(
            Failure::Decryption,
            "the message is not encrypted for an RSA key",
        ));
    }
    // The recipient that names one of our certificates first, then the
    // rest with every key.
    let mut tries: Vec<(&KeyTransRecipientInfo, &OwnKey)> = Vec::new();
    for r in &recipients {
        for key in keys {
            if let RecipientIdentifier::IssuerAndSerialNumber(id) = &r.rid
                && *id == key.issuer_and_serial()
            {
                tries.push((r, key));
            }
        }
    }
    for r in &recipients {
        for key in keys {
            if !tries
                .iter()
                .any(|(tr, tk)| std::ptr::eq(*tr, *r) && std::ptr::eq(*tk, key))
            {
                tries.push((r, key));
            }
        }
    }
    for (recipient, key) in tries {
        let Some(cek) = unwrap_key(recipient, key)? else {
            continue;
        };
        if cek.len() != cipher.key_len() {
            continue;
        }
        let Ok(unbound) = UnboundCipherKey::new(cipher.algorithm(), &cek) else {
            continue;
        };
        let Ok(decrypting) = PaddedBlockDecryptingKey::cbc_pkcs7(unbound) else {
            continue;
        };
        let mut buffer = encrypted.clone();
        if let Ok(plain) = decrypting.decrypt(&mut buffer, DecryptionContext::Iv128(iv.into())) {
            let plain = plain.to_vec();
            encrypted.clear();
            return Ok(plain);
        }
    }
    Err(bad(
        Failure::Decryption,
        "the message cannot be decrypted with our key",
    ))
}

/// The content key, or None when this key does not open it.
fn unwrap_key(
    recipient: &KeyTransRecipientInfo,
    key: &OwnKey,
) -> Result<Option<Vec<u8>>, As2Error> {
    let wrapped = recipient.enc_key.as_bytes();
    let private = PrivateDecryptingKey::from_pkcs8(&key.pkcs8)
        .map_err(|_| bad(Failure::Decryption, "our key cannot decrypt"))?;
    match recipient.key_enc_alg.oid {
        RSA_ENCRYPTION => {
            let k = Pkcs1PrivateDecryptingKey::new(private)
                .map_err(|_| bad(Failure::Decryption, "our key cannot decrypt"))?;
            let mut out = vec![0u8; k.min_output_size()];
            Ok(k.decrypt(wrapped, &mut out).ok().map(|p| p.to_vec()))
        }
        RSAES_OAEP => {
            // Without parameters, OAEP is SHA-1 throughout; SHA-256 is the
            // other choice partners make.
            let sha256 = recipient.key_enc_alg.parameters.as_ref().is_some_and(|p| {
                let der = p.to_der().unwrap_or_default();
                let oid = SHA256.as_bytes();
                der.windows(oid.len()).any(|w| w == oid)
            });
            let k = OaepPrivateDecryptingKey::new(private)
                .map_err(|_| bad(Failure::Decryption, "our key cannot decrypt"))?;
            let algorithm = if sha256 {
                &OAEP_SHA256_MGF1SHA256
            } else {
                &OAEP_SHA1_MGF1SHA1
            };
            let mut out = vec![0u8; k.min_output_size()];
            Ok(k.decrypt(algorithm, wrapped, &mut out, None)
                .ok()
                .map(|p| p.to_vec()))
        }
        oid => Err(bad(
            Failure::Decryption,
            format!("the key transport {oid} is not supported"),
        )),
    }
}

// --------------------------------------------------------------- compress

/// `content` compressed with zlib as CompressedData (RFC 3274).
pub fn compress(content: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(content).expect("writing to memory");
    let zipped = encoder.finish().expect("writing to memory");
    let data = CompressedData {
        version: CmsVersion::V0,
        compression_alg: AlgorithmIdentifierOwned {
            oid: ZLIB,
            parameters: None,
        },
        encap_content_info: EncapsulatedContentInfo {
            econtent_type: ID_DATA,
            econtent: Some(
                Any::encode_from(&OctetString::new(zipped).expect("data")).expect("data"),
            ),
        },
    };
    wrap(ID_COMPRESSED_DATA, &data)
}

/// The content of CompressedData, refused when it inflates to more than
/// `limit` bytes.
pub fn decompress(bytes: &[u8], limit: usize) -> Result<Vec<u8>, As2Error> {
    let any = content_info(bytes, ID_COMPRESSED_DATA, "compressed message")
        .map_err(|e| bad(Failure::Decompression, e.message))?;
    let data: CompressedData = any
        .decode_as()
        .map_err(|e| bad(Failure::Decompression, format!("not CompressedData: {e}")))?;
    if data.compression_alg.oid != ZLIB {
        return Err(bad(Failure::Decompression, "the compression is not zlib"));
    }
    let zipped: OctetString = data
        .encap_content_info
        .econtent
        .as_ref()
        .and_then(|c| c.decode_as().ok())
        .ok_or_else(|| {
            bad(
                Failure::Decompression,
                "the compressed message has no content",
            )
        })?;
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(zipped.as_bytes())
        .take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| {
            bad(
                Failure::Decompression,
                "the compressed content does not inflate",
            )
        })?;
    if out.len() > limit {
        return Err(bad(
            Failure::Decompression,
            format!("the compressed content inflates to more than {limit} bytes"),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::cert;
    use super::*;

    fn key(name: &str) -> OwnKey {
        let made = cert::make(name, 30).unwrap();
        OwnKey::from_pem(&made.certificate_pem, &made.key_pem).unwrap()
    }

    #[test]
    fn sha1_and_3des_are_refused_unless_the_transport_allows_legacy() {
        let k = key("ALPHA");
        let content = b"Content-Type: application/edi-x12\r\n\r\nISA*00~";
        let der = sign(content, &k, Digest::Sha256).unwrap();
        assert_eq!(
            verify(content, &der, std::slice::from_ref(&k.certificate), false).unwrap(),
            Digest::Sha256
        );
        // The same signature, saying SHA-1.
        let info = ContentInfo::from_der(&der).unwrap();
        let mut data: SignedData = info.content.decode_as().unwrap();
        let mut signers: Vec<SignerInfo> = data.signer_infos.0.iter().cloned().collect();
        signers[0].digest_alg.oid = SHA1;
        data.signer_infos = SignerInfos::try_from(signers).unwrap();
        let sha1 = wrap(ID_SIGNED_DATA, &data);
        let refused =
            verify(content, &sha1, std::slice::from_ref(&k.certificate), false).unwrap_err();
        assert_eq!(refused.failure, Failure::InsufficientSecurity, "{refused}");
        // Allowed, it is then checked, and this one does not hold.
        let checked =
            verify(content, &sha1, std::slice::from_ref(&k.certificate), true).unwrap_err();
        assert_ne!(checked.failure, Failure::InsufficientSecurity, "{checked}");

        // An envelope in 3DES is refused, allowed or not.
        let env = encrypt(content, &k.certificate, Cipher::Aes128).unwrap();
        let info = ContentInfo::from_der(&env).unwrap();
        let mut data: EnvelopedData = info.content.decode_as().unwrap();
        data.encrypted_content.content_enc_alg.oid = DES_EDE3_CBC;
        let des = wrap(ID_ENVELOPED_DATA, &data);
        for legacy in [false, true] {
            let e = decrypt(&des, std::slice::from_ref(&k), legacy).unwrap_err();
            assert_eq!(e.failure, Failure::InsufficientSecurity, "{e}");
        }
        assert_eq!(
            decrypt(&env, std::slice::from_ref(&k), false).unwrap(),
            content
        );
    }

    #[test]
    fn ber_as_java_writes_it_reads_as_der() {
        // An octet string in two pieces with an open length, inside a
        // sequence with an open length.
        let ber = [
            0x30, 0x80, 0x24, 0x80, 0x04, 0x02, b'a', b'b', 0x04, 0x01, b'c', 0x00, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            normalize(&ber).unwrap(),
            vec![0x30, 0x05, 0x04, 0x03, b'a', b'b', b'c']
        );
        // EncryptedContentInfo's [0] in pieces becomes one primitive [0].
        let eci = [
            0x30, 0x80, 0x06, 0x01, 0x2a, 0x30, 0x00, 0xa0, 0x80, 0x04, 0x01, 0x01, 0x04, 0x01,
            0x02, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(
            normalize(&eci).unwrap(),
            vec![
                0x30, 0x09, 0x06, 0x01, 0x2a, 0x30, 0x00, 0x80, 0x02, 0x01, 0x02
            ]
        );
        // Cut short, nested too deep, or not closed: refused, and returns.
        assert!(normalize(&ber[..9]).is_err());
        let deep: Vec<u8> = std::iter::repeat_n([0x30u8, 0x80], 100).flatten().collect();
        assert!(normalize(&deep).is_err());
        for n in 0..ber.len() {
            let _ = normalize(&ber[..n]);
        }
    }
}
