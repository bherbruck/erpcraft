//! A payload in its AS2 layers: packed to send (compressed, signed,
//! encrypted, as the transport says) and unpacked on receipt, with the
//! MIC the receipt must carry (RFC 4130, 7.3.1):
//!
//! - signed: over the MIME entity that was signed, headers and content;
//! - encrypted and not signed: over the entity that was decrypted;
//! - neither: over the payload without its headers.

use base64::Engine;
use x509_cert::Certificate;

use super::cms::{self, Cipher, Digest, OwnKey};
use super::mime::{self, Entity};
use super::{As2Error, Failure};

/// One MIME entity being built: its headers and its body.
#[derive(Debug, Clone)]
pub struct Layer {
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Layer {
    pub fn bytes(&self) -> Vec<u8> {
        mime::write(&self.headers, &self.body)
    }

    /// The headers as owned pairs, as a request carries them.
    pub fn owned_headers(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect()
    }

    pub fn content_type(&self) -> &str {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
            .map_or("application/octet-stream", |(_, v)| v.as_str())
    }
}

/// What to send and how.
pub struct Packing<'a> {
    pub payload: &'a [u8],
    /// `application/edi-x12`, `application/edifact` or
    /// `application/octet-stream`.
    pub payload_type: &'a str,
    pub filename: Option<&'a str>,
    pub compress: bool,
    pub sign: Option<(&'a OwnKey, Digest)>,
    pub encrypt: Option<(&'a Certificate, Cipher)>,
}

/// A message ready to POST: the outermost entity, whose headers go on
/// the request, and the MIC its receipt must return.
pub struct Packed {
    pub outer: Layer,
    pub mic: Mic,
}

/// A message integrity check: a digest, its algorithm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mic {
    pub digest: Digest,
    /// In base64.
    pub value: String,
}

impl Mic {
    pub fn of(digest: Digest, bytes: &[u8]) -> Mic {
        Mic {
            digest,
            value: base64::engine::general_purpose::STANDARD.encode(digest.hash(bytes)),
        }
    }

    /// As `Received-Content-MIC` writes it: `value, sha-256`.
    pub fn header(&self) -> String {
        format!("{}, {}", self.value, self.digest.name())
    }

    /// Read from `Received-Content-MIC`.
    pub fn parse(text: &str) -> Option<Mic> {
        let (value, algorithm) = text.rsplit_once(',')?;
        Some(Mic {
            digest: Digest::from_name(algorithm)?,
            value: value.trim().to_owned(),
        })
    }
}

/// The payload as its own entity.
fn payload_entity(p: &Packing<'_>) -> Layer {
    let mut headers = vec![
        ("Content-Type", p.payload_type.to_owned()),
        ("Content-Transfer-Encoding", "binary".to_owned()),
    ];
    if let Some(name) = p.filename {
        let clean: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
            .take(100)
            .collect();
        if !clean.is_empty() {
            headers.push((
                "Content-Disposition",
                format!("attachment; filename=\"{clean}\""),
            ));
        }
    }
    Layer {
        headers,
        body: p.payload.to_vec(),
    }
}

/// Compress, then sign, then encrypt, each as the transport asks.
pub fn pack(p: &Packing<'_>) -> Result<Packed, As2Error> {
    let mut layer = payload_entity(p);
    if p.compress {
        layer = Layer {
            headers: vec![
                (
                    "Content-Type",
                    "application/pkcs7-mime; smime-type=compressed-data; name=\"smime.p7z\"".into(),
                ),
                ("Content-Transfer-Encoding", "binary".into()),
                (
                    "Content-Disposition",
                    "attachment; filename=\"smime.p7z\"".into(),
                ),
            ],
            body: cms::compress(&layer.bytes()),
        };
    }
    let mic;
    if let Some((key, digest)) = p.sign {
        let (signed, signed_mic) = sign_layer(&layer, key, digest)?;
        mic = signed_mic;
        layer = signed;
    } else if p.encrypt.is_some() {
        mic = Mic::of(Digest::Sha256, &layer.bytes());
    } else {
        mic = Mic::of(Digest::Sha256, p.payload);
    }
    if let Some((certificate, cipher)) = p.encrypt {
        layer = Layer {
            headers: vec![
                (
                    "Content-Type",
                    "application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"".into(),
                ),
                ("Content-Transfer-Encoding", "binary".into()),
                (
                    "Content-Disposition",
                    "attachment; filename=\"smime.p7m\"".into(),
                ),
            ],
            body: cms::encrypt(&layer.bytes(), certificate, cipher)?,
        };
    }
    Ok(Packed { outer: layer, mic })
}

/// `layer` signed: a `multipart/signed` of it and its signature, and the
/// MIC of what was signed.
pub fn sign_layer(layer: &Layer, key: &OwnKey, digest: Digest) -> Result<(Layer, Mic), As2Error> {
    let digest = digest.for_signing();
    let signed = layer.bytes();
    let mic = Mic::of(digest, &signed);
    let signature = cms::sign(&signed, key, digest)?;
    let signature_part = mime::write(
        &[
            (
                "Content-Type",
                "application/pkcs7-signature; name=\"smime.p7s\"".into(),
            ),
            ("Content-Transfer-Encoding", "base64".into()),
            (
                "Content-Disposition",
                "attachment; filename=\"smime.p7s\"".into(),
            ),
        ],
        &mime::base64_lines(&signature),
    );
    let boundary = mime::boundary();
    Ok((
        Layer {
            headers: vec![(
                "Content-Type",
                format!(
                    "multipart/signed; protocol=\"application/pkcs7-signature\"; micalg={}; \
                     boundary=\"{boundary}\"",
                    digest.name()
                ),
            )],
            body: mime::write_multipart(&boundary, &[&signed, &signature_part]),
        },
        mic,
    ))
}

/// What a received message must be, and the keys to open it.
pub struct Opening<'a> {
    /// Ours, to decrypt with.
    pub keys: &'a [OwnKey],
    /// The partner's, to check its signature against.
    pub partner: &'a [Certificate],
    pub allow_legacy: bool,
    pub require_signed: bool,
    pub require_encrypted: bool,
    /// The most bytes the payload, or anything inflated, may have.
    pub limit: usize,
    /// The digests the sender asked the MIC in, those we have, in its
    /// order. A signed message's MIC is in its signature's digest when
    /// that is among them (or none is), else in the first.
    pub mic_digests: &'a [Digest],
}

/// A message opened.
#[derive(Debug)]
pub struct Opened {
    pub payload: Vec<u8>,
    pub payload_type: String,
    pub filename: Option<String>,
    /// The digest of the signature, when it was signed.
    pub signed: Option<Digest>,
    pub encrypted: bool,
    pub compressed: bool,
    pub mic: Mic,
}

/// Open a message: the request's Content-Type and body. Layers are
/// undone until the payload, at most six of them.
pub fn unpack(
    headers: &[(String, String)],
    body: &[u8],
    o: &Opening<'_>,
) -> Result<Opened, As2Error> {
    // The entity's own headers among the request's.
    let own: Vec<(&str, String)> = [
        "Content-Type",
        "Content-Transfer-Encoding",
        "Content-Disposition",
    ]
    .into_iter()
    .filter_map(|name| mime::header(headers, name).map(|v| (name, v.to_owned())))
    .collect();
    let mut raw = mime::write(&own, body);
    let mut signed: Option<(Digest, Vec<u8>)> = None;
    let mut decrypted: Option<Vec<u8>> = None;
    let mut encrypted = false;
    let mut compressed = false;
    for _ in 0..6 {
        let entity = Entity::parse(&raw)?;
        let media = entity.media_type();
        match media.as_str() {
            "application/pkcs7-mime" | "application/x-pkcs7-mime" => {
                let smime = entity
                    .content_type_param("smime-type")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let der = entity.decoded_body()?;
                if smime == "compressed-data" {
                    if compressed {
                        return Err(As2Error::new(
                            Failure::Decompression,
                            "the message is compressed twice",
                        ));
                    }
                    compressed = true;
                    raw = cms::decompress(&der, o.limit + 64 * 1024)?;
                } else if smime == "enveloped-data" || smime.is_empty() {
                    if encrypted {
                        return Err(As2Error::new(
                            Failure::Decryption,
                            "the message is encrypted twice",
                        ));
                    }
                    if signed.is_some() {
                        return Err(As2Error::new(
                            Failure::Unexpected,
                            "the message is encrypted inside its signature",
                        ));
                    }
                    encrypted = true;
                    let plain = cms::decrypt(&der, o.keys, o.allow_legacy)?;
                    if plain.len() > o.limit + 64 * 1024 {
                        return Err(As2Error::new(
                            Failure::Unexpected,
                            "the decrypted message is too large",
                        ));
                    }
                    decrypted = Some(plain.clone());
                    raw = plain;
                } else {
                    return Err(As2Error::new(
                        Failure::Unexpected,
                        format!("an S/MIME {smime} is not taken; sign with multipart/signed"),
                    ));
                }
            }
            "multipart/signed" => {
                if signed.is_some() {
                    return Err(As2Error::new(
                        Failure::Unexpected,
                        "the message is signed twice",
                    ));
                }
                let parts = entity.parts()?;
                if parts.len() != 2 {
                    return Err(As2Error::new(
                        Failure::Authentication,
                        "a signed message has not two parts",
                    ));
                }
                let signature = parts[1].decoded_body()?;
                let digest = cms::verify(parts[0].raw, &signature, o.partner, o.allow_legacy)?;
                let content = parts[0].raw.to_vec();
                signed = Some((digest, content.clone()));
                raw = content;
            }
            _ if media.starts_with("multipart/") => {
                return Err(As2Error::new(
                    Failure::Unexpected,
                    format!("a {media} is not an AS2 payload"),
                ));
            }
            _ => {
                let payload = entity.decoded_body()?;
                if payload.len() > o.limit {
                    return Err(As2Error::new(
                        Failure::Unexpected,
                        format!("the payload is larger than {} bytes", o.limit),
                    ));
                }
                if o.require_signed && signed.is_none() {
                    return Err(As2Error::new(
                        Failure::InsufficientSecurity,
                        "the message is not signed, and this transport requires it",
                    ));
                }
                if o.require_encrypted && !encrypted {
                    return Err(As2Error::new(
                        Failure::InsufficientSecurity,
                        "the message is not encrypted, and this transport requires it",
                    ));
                }
                let filename = entity
                    .header("content-disposition")
                    .and_then(|d| mime::param(d, "filename"));
                let first = o.mic_digests.first().copied().unwrap_or(Digest::Sha256);
                let mic = match (&signed, &decrypted) {
                    (Some((digest, content)), _) => {
                        let digest = if o.mic_digests.is_empty() || o.mic_digests.contains(digest) {
                            *digest
                        } else {
                            first
                        };
                        Mic::of(digest, content)
                    }
                    (None, Some(plain)) => Mic::of(first, plain),
                    (None, None) => Mic::of(first, &payload),
                };
                return Ok(Opened {
                    payload,
                    payload_type: media,
                    filename,
                    signed: signed.map(|s| s.0),
                    encrypted,
                    compressed,
                    mic,
                });
            }
        }
    }
    Err(As2Error::new(
        Failure::Unexpected,
        "the message has more than six layers",
    ))
}

/// The digests a sender asks the MIC in, from its
/// `Disposition-Notification-Options` (`signed-receipt-micalg=optional,
/// sha-256, sha1`): those named that we have, in its order. And whether
/// it asks for a signed receipt at all.
pub fn receipt_options(options: Option<&str>, allow_legacy: bool) -> (bool, Vec<Digest>) {
    let Some(options) = options else {
        return (false, vec![]);
    };
    let mut signed = false;
    let mut digests = vec![];
    for part in options.split(';') {
        let Some((name, values)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let mut values = values.split(',').map(str::trim);
        let _importance = values.next();
        if name == "signed-receipt-protocol" {
            signed = values.any(|v| v.eq_ignore_ascii_case("pkcs7-signature"));
        } else if name == "signed-receipt-micalg" {
            digests = values
                .filter_map(Digest::from_name)
                .filter(|d| allow_legacy || !d.is_legacy())
                .collect();
        }
    }
    (signed, digests)
}

#[cfg(test)]
mod tests {
    use super::super::cert;
    use super::*;

    const EDI: &[u8] = b"ISA*00*          *00*          *ZZ*SENDER         *ZZ*RECEIVER       \
        *261201*1200*U*00401*000000001*0*P*>~IEA*0*000000001~";

    struct Pair {
        ours: OwnKey,
        theirs: OwnKey,
    }

    fn keys() -> Pair {
        let a = cert::make("ALPHA", 30).unwrap();
        let b = cert::make("BRAVO", 30).unwrap();
        Pair {
            ours: OwnKey::from_pem(&a.certificate_pem, &a.key_pem).unwrap(),
            theirs: OwnKey::from_pem(&b.certificate_pem, &b.key_pem).unwrap(),
        }
    }

    fn opening<'a>(keys: &'a [OwnKey], partner: &'a [Certificate]) -> Opening<'a> {
        Opening {
            keys,
            partner,
            allow_legacy: false,
            require_signed: true,
            require_encrypted: true,
            limit: 4 * 1024 * 1024,
            mic_digests: &[],
        }
    }

    #[test]
    fn every_combination_of_layers_opens_with_the_mic_the_sender_expects() {
        let k = keys();
        for (compress, sign, encrypt) in [
            (false, false, false),
            (false, true, false),
            (false, false, true),
            (false, true, true),
            (true, true, true),
            (true, false, false),
        ] {
            let packed = pack(&Packing {
                payload: EDI,
                payload_type: "application/edi-x12",
                filename: Some("order.edi"),
                compress,
                sign: sign.then_some((&k.theirs, Digest::Sha256)),
                encrypt: encrypt.then_some((&k.ours.certificate, Cipher::Aes256)),
            })
            .unwrap();
            let ours = [k.ours.try_clone().unwrap()];
            let partner = [k.theirs.certificate.clone()];
            let mut o = opening(&ours, &partner);
            o.require_signed = sign;
            o.require_encrypted = encrypt;
            let opened = unpack(&packed.outer.owned_headers(), &packed.outer.body, &o).unwrap();
            assert_eq!(opened.payload, EDI);
            assert_eq!(opened.payload_type, "application/edi-x12");
            assert_eq!(opened.filename.as_deref(), Some("order.edi"));
            assert_eq!(opened.signed.is_some(), sign);
            assert_eq!(opened.encrypted, encrypt);
            assert_eq!(opened.compressed, compress);
            assert_eq!(opened.mic, packed.mic, "{compress} {sign} {encrypt}");
        }
    }

    fn signed_and_encrypted(k: &Pair) -> Packed {
        pack(&Packing {
            payload: EDI,
            payload_type: "application/edi-x12",
            filename: None,
            compress: false,
            sign: Some((&k.theirs, Digest::Sha256)),
            encrypt: Some((&k.ours.certificate, Cipher::Aes128)),
        })
        .unwrap()
    }

    #[test]
    fn tampering_is_refused_with_the_failure_an_mdn_names() {
        let k = keys();
        let ours = [k.ours.try_clone().unwrap()];
        let partner = [k.theirs.certificate.clone()];
        let o = opening(&ours, &partner);

        // The content changed after signing.
        let packed = pack(&Packing {
            payload: EDI,
            payload_type: "application/edi-x12",
            filename: None,
            compress: false,
            sign: Some((&k.theirs, Digest::Sha256)),
            encrypt: None,
        })
        .unwrap();
        let mut body = packed.outer.body.clone();
        let at = body.windows(6).position(|w| w == b"SENDER").unwrap();
        body[at] = b'X';
        let mut unencrypted = opening(&ours, &partner);
        unencrypted.require_encrypted = false;
        let err = unpack(&packed.outer.owned_headers(), &body, &unencrypted).unwrap_err();
        assert_eq!(err.failure, Failure::Integrity, "{err}");

        // The signature changed.
        let mut body = packed.outer.body.clone();
        let sig_at = body
            .windows(11)
            .position(|w| w == b"smime.p7s\"\r")
            .unwrap();
        let line = body[sig_at..]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap()
            + sig_at
            + 4;
        // Near its end: the signature value itself (the certificate it
        // carries is not what is checked).
        let end = body[line..]
            .windows(4)
            .position(|w| w == b"\r\n--")
            .unwrap()
            + line;
        let at = end - 12;
        body[at] = if body[at] == b'A' { b'B' } else { b'A' };
        let err = unpack(&packed.outer.owned_headers(), &body, &unencrypted).unwrap_err();
        assert!(
            matches!(err.failure, Failure::Authentication | Failure::Integrity),
            "{err}"
        );

        // Signed by someone else's key: the partner's certificate does not
        // verify it.
        let stranger = cert::make("STRANGER", 30).unwrap();
        let stranger = OwnKey::from_pem(&stranger.certificate_pem, &stranger.key_pem).unwrap();
        let forged = pack(&Packing {
            payload: EDI,
            payload_type: "application/edi-x12",
            filename: None,
            compress: false,
            sign: Some((&stranger, Digest::Sha256)),
            encrypt: Some((&k.ours.certificate, Cipher::Aes256)),
        })
        .unwrap();
        let err = unpack(&forged.outer.owned_headers(), &forged.outer.body, &o).unwrap_err();
        assert_eq!(err.failure, Failure::Authentication, "{err}");

        // Encrypted for someone else: we cannot open it.
        let elsewhere = pack(&Packing {
            payload: EDI,
            payload_type: "application/edi-x12",
            filename: None,
            compress: false,
            sign: Some((&k.theirs, Digest::Sha256)),
            encrypt: Some((&stranger.certificate, Cipher::Aes256)),
        })
        .unwrap();
        let err = unpack(&elsewhere.outer.owned_headers(), &elsewhere.outer.body, &o).unwrap_err();
        assert_eq!(err.failure, Failure::Decryption, "{err}");

        // The ciphertext changed.
        let packed = signed_and_encrypted(&k);
        let mut body = packed.outer.body.clone();
        let n = body.len();
        body[n - 20] ^= 0x55;
        assert!(unpack(&packed.outer.owned_headers(), &body, &o).is_err());

        // Unsigned or unencrypted where the transport requires it.
        let plain = pack(&Packing {
            payload: EDI,
            payload_type: "application/edi-x12",
            filename: None,
            compress: false,
            sign: None,
            encrypt: Some((&k.ours.certificate, Cipher::Aes256)),
        })
        .unwrap();
        let err = unpack(&plain.outer.owned_headers(), &plain.outer.body, &o).unwrap_err();
        assert_eq!(err.failure, Failure::InsufficientSecurity);
        let open = pack(&Packing {
            payload: EDI,
            payload_type: "application/edi-x12",
            filename: None,
            compress: false,
            sign: Some((&k.theirs, Digest::Sha256)),
            encrypt: None,
        })
        .unwrap();
        let err = unpack(&open.outer.owned_headers(), &open.outer.body, &o).unwrap_err();
        assert_eq!(err.failure, Failure::InsufficientSecurity);

        // Every byte cut short or changed is refused, and returns.
        let packed = signed_and_encrypted(&k);
        for cut in (0..packed.outer.body.len()).step_by(97) {
            assert!(unpack(&packed.outer.owned_headers(), &packed.outer.body[..cut], &o).is_err());
        }
        for at in (0..packed.outer.body.len()).step_by(61) {
            let mut body = packed.outer.body.clone();
            body[at] ^= 0xff;
            let _ = unpack(&packed.outer.owned_headers(), &body, &o);
        }
    }

    #[test]
    fn a_compressed_bomb_is_refused() {
        let k = keys();
        let zeros = vec![b'0'; 6 * 1024 * 1024];
        let packed = pack(&Packing {
            payload: &zeros,
            payload_type: "application/edi-x12",
            filename: None,
            compress: true,
            sign: None,
            encrypt: None,
        })
        .unwrap();
        assert!(packed.outer.body.len() < 64 * 1024);
        let ours = [k.ours.try_clone().unwrap()];
        let partner = [k.theirs.certificate.clone()];
        let mut o = opening(&ours, &partner);
        o.require_signed = false;
        o.require_encrypted = false;
        let err = unpack(&packed.outer.owned_headers(), &packed.outer.body, &o).unwrap_err();
        assert_eq!(err.failure, Failure::Decompression, "{err}");
    }

    #[test]
    fn the_receipt_options_name_the_mic_digest() {
        let ask = "signed-receipt-protocol=optional, pkcs7-signature; \
                   signed-receipt-micalg=optional, sha1, sha-256";
        assert_eq!(
            receipt_options(Some(ask), false),
            (true, vec![Digest::Sha256])
        );
        assert_eq!(
            receipt_options(Some(ask), true),
            (true, vec![Digest::Sha1, Digest::Sha256])
        );
        assert_eq!(receipt_options(None, false), (false, vec![]));
        assert_eq!(
            Mic::parse("abc=, sha-256"),
            Some(Mic {
                digest: Digest::Sha256,
                value: "abc=".into()
            })
        );
    }
}
