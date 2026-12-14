//! The receipt (MDN, RFC 3798 as RFC 4130 uses it): a `multipart/report`
//! with a sentence for people and a `message/disposition-notification`
//! that names the message received, says whether it was processed, and
//! carries the MIC; signed when the sender asked for that.

use x509_cert::Certificate;

use super::cms::{Digest, OwnKey};
use super::message::{Layer, Mic};
use super::mime::{self, Entity};
use super::{As2Error, Failure};

/// What a receipt says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Our AS2 identifier, as the message named us.
    pub recipient: String,
    /// The `Message-ID` of the message answered, with its angle brackets.
    pub original_message_id: String,
    /// None: processed. Some: why not.
    pub failure: Option<Failure>,
    /// For people.
    pub text: String,
    pub mic: Option<Mic>,
}

/// A receipt as an entity to send: signed with our key when asked.
pub fn build(receipt: &Receipt, sign: Option<(&OwnKey, Digest)>) -> Result<Layer, As2Error> {
    let disposition = match receipt.failure {
        None => "automatic-action/MDN-sent-automatically; processed".to_owned(),
        Some(f) => format!(
            "automatic-action/MDN-sent-automatically; processed/error: {}",
            f.modifier()
        ),
    };
    let mut fields = format!(
        "Reporting-UA: erpcraft\r\nOriginal-Recipient: rfc822; {r}\r\n\
         Final-Recipient: rfc822; {r}\r\nOriginal-Message-ID: {id}\r\nDisposition: {disposition}\r\n",
        r = clean(&receipt.recipient),
        id = clean(&receipt.original_message_id),
    );
    if let Some(mic) = &receipt.mic {
        fields.push_str(&format!("Received-Content-MIC: {}\r\n", mic.header()));
    }
    let human = mime::write(
        &[("Content-Type", "text/plain; charset=us-ascii".into())],
        format!("{}\r\n", clean(&receipt.text)).as_bytes(),
    );
    let machine = mime::write(
        &[
            ("Content-Type", "message/disposition-notification".into()),
            ("Content-Transfer-Encoding", "7bit".into()),
        ],
        fields.as_bytes(),
    );
    let boundary = mime::boundary();
    let report = Layer {
        headers: vec![(
            "Content-Type",
            format!(
                "multipart/report; report-type=disposition-notification; boundary=\"{boundary}\""
            ),
        )],
        body: mime::write_multipart(&boundary, &[&human, &machine]),
    };
    let Some((key, digest)) = sign else {
        return Ok(report);
    };
    Ok(super::message::sign_layer(&report, key, digest)?.0)
}

/// Text that goes on one header line: no line breaks, printable ASCII.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() {
                c
            } else {
                ' '
            }
        })
        .take(998)
        .collect()
}

/// A receipt read, and whether its signature was checked.
#[derive(Debug, Clone)]
pub struct ReadReceipt {
    pub receipt: Receipt,
    pub signed: bool,
    /// The disposition as written.
    pub disposition: String,
}

/// Read a receipt from its Content-Type and body. A signed receipt must
/// be signed by one of `partner`; an unsigned one is refused when
/// `require_signed`.
pub fn read(
    headers: &[(String, String)],
    body: &[u8],
    partner: &[Certificate],
    require_signed: bool,
    allow_legacy: bool,
) -> Result<ReadReceipt, As2Error> {
    if body.len() > 256 * 1024 {
        return Err(As2Error::new(
            Failure::Unexpected,
            "the receipt is larger than 256 KiB",
        ));
    }
    let own: Vec<(&str, String)> = ["Content-Type", "Content-Transfer-Encoding"]
        .into_iter()
        .filter_map(|name| mime::header(headers, name).map(|v| (name, v.to_owned())))
        .collect();
    let top = mime::write(&own, body);
    let entity = Entity::parse(&top)?;
    let mut signed = false;
    let report_raw: Vec<u8> = if entity.media_type() == "multipart/signed" {
        let parts = entity.parts()?;
        if parts.len() != 2 {
            return Err(As2Error::new(
                Failure::Authentication,
                "a signed receipt has not two parts",
            ));
        }
        let signature = parts[1].decoded_body()?;
        super::cms::verify(parts[0].raw, &signature, partner, allow_legacy)?;
        signed = true;
        parts[0].raw.to_vec()
    } else {
        if require_signed {
            return Err(As2Error::new(
                Failure::InsufficientSecurity,
                "the receipt is not signed, and a signed one was asked for",
            ));
        }
        top.clone()
    };
    let report = Entity::parse(&report_raw)?;
    if report.media_type() != "multipart/report" {
        return Err(As2Error::new(
            Failure::Unexpected,
            format!(
                "a receipt is a multipart/report, not {}",
                report.media_type()
            ),
        ));
    }
    let parts = report.parts()?;
    let mut text = String::new();
    let mut fields: Vec<(String, String)> = Vec::new();
    for part in &parts {
        match part.media_type().as_str() {
            "message/disposition-notification" => {
                let mut block = part.decoded_body()?;
                block.extend_from_slice(b"\r\n\r\n");
                fields = Entity::parse(&block)?.headers;
            }
            "text/plain" if text.is_empty() => {
                text = String::from_utf8_lossy(&part.decoded_body()?)
                    .trim()
                    .chars()
                    .take(2000)
                    .collect();
            }
            _ => {}
        }
    }
    if fields.is_empty() {
        return Err(As2Error::new(
            Failure::Unexpected,
            "the receipt has no disposition notification",
        ));
    }
    let field = |name: &str| mime::header(&fields, name).map(str::to_owned);
    let disposition = field("disposition").unwrap_or_default();
    let status = disposition
        .split_once(';')
        .map_or("", |(_, s)| s)
        .trim()
        .to_ascii_lowercase();
    let failure = if status == "processed" || status.starts_with("processed/warning") {
        None
    } else {
        let modifier = status.rsplit(':').next().unwrap_or("").trim();
        Some(
            [
                Failure::Decryption,
                Failure::Authentication,
                Failure::Integrity,
                Failure::InsufficientSecurity,
                Failure::Decompression,
            ]
            .into_iter()
            .find(|f| f.modifier() == modifier)
            .unwrap_or(Failure::Unexpected),
        )
    };
    let recipient = field("final-recipient")
        .or(field("original-recipient"))
        .map(|r| {
            r.split_once(';')
                .map_or(r.clone(), |(_, id)| id.trim().to_owned())
        })
        .unwrap_or_default();
    Ok(ReadReceipt {
        receipt: Receipt {
            recipient,
            original_message_id: field("original-message-id").unwrap_or_default(),
            failure,
            text,
            mic: field("received-content-mic").and_then(|m| Mic::parse(&m)),
        },
        signed,
        disposition,
    })
}

#[cfg(test)]
mod tests {
    use super::super::cert;
    use super::*;

    #[test]
    fn a_receipt_reads_back_as_it_was_made_and_its_signature_is_checked() {
        let made = cert::make("BRAVO", 10).unwrap();
        let key = OwnKey::from_pem(&made.certificate_pem, &made.key_pem).unwrap();
        let receipt = Receipt {
            recipient: "BRAVO AS2".into(),
            original_message_id: "<abc@alpha>".into(),
            failure: None,
            text: "The message was received.".into(),
            mic: Some(Mic::of(Digest::Sha256, b"x")),
        };
        for signed in [false, true] {
            let layer = build(&receipt, signed.then_some((&key, Digest::Sha256))).unwrap();
            let read = read(
                &layer.owned_headers(),
                &layer.body,
                std::slice::from_ref(&key.certificate),
                signed,
                false,
            )
            .unwrap();
            assert_eq!(read.receipt, receipt);
            assert_eq!(read.signed, signed);
        }
        let failed = Receipt {
            failure: Some(Failure::Authentication),
            mic: None,
            ..receipt.clone()
        };
        let layer = build(&failed, None).unwrap();
        let read_back = read(&layer.owned_headers(), &layer.body, &[], false, false).unwrap();
        assert_eq!(read_back.receipt.failure, Some(Failure::Authentication));
        // Unsigned where a signed one was asked for; signed by another key.
        assert!(read(&layer.owned_headers(), &layer.body, &[], true, false).is_err());
        let other = cert::make("OTHER", 10).unwrap();
        let signed = build(&receipt, Some((&key, Digest::Sha256))).unwrap();
        assert!(
            read(
                &signed.owned_headers(),
                &signed.body,
                &[cms_cert(&other.certificate_pem)],
                true,
                false
            )
            .is_err()
        );
    }

    fn cms_cert(pem: &str) -> Certificate {
        super::super::cms::certificate_from_pem(pem).unwrap()
    }
}
