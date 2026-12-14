//! An AS2 transport's settings as `edi_transport.create` and `.update`
//! take them: merged with what is on record, and checked.

use erpcraft_kernel::{Error, Result};

use super::cms::{Cipher, Digest};
use crate::transport::Transport;

/// What a create or an update gives; absent keeps what is on record.
pub struct Given {
    pub as2_url: Option<String>,
    pub our_as2_id: Option<String>,
    pub their_as2_id: Option<String>,
    pub their_certificate: Option<String>,
    pub sign_algorithm: Option<String>,
    pub encrypt_algorithm: Option<String>,
    pub compress: Option<bool>,
    pub mdn: Option<String>,
    pub mdn_url: Option<String>,
    pub allow_legacy: Option<bool>,
}

/// What is written.
pub struct Settings {
    pub as2_url: Option<String>,
    pub our_as2_id: Option<String>,
    pub their_as2_id: Option<String>,
    pub their_certificate: Option<String>,
    pub sign_algorithm: Option<String>,
    pub encrypt_algorithm: Option<String>,
    pub compress: bool,
    pub mdn: String,
    pub mdn_url: Option<String>,
    pub allow_legacy: bool,
}

fn text(given: Option<String>) -> Option<String> {
    given.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Merge and check. A transport of another kind keeps no AS2 settings.
pub async fn merge(kind: &str, given: Given, before: Option<&Transport>) -> Result<Settings> {
    if kind != "as2" {
        return Ok(Settings {
            as2_url: None,
            our_as2_id: None,
            their_as2_id: None,
            their_certificate: None,
            sign_algorithm: None,
            encrypt_algorithm: None,
            compress: false,
            mdn: "sync".into(),
            mdn_url: None,
            allow_legacy: false,
        });
    }
    let was_as2 = before.filter(|t| t.kind == "as2");
    let keep = |given: Option<String>, was: Option<&Option<String>>| match text(given) {
        Some(v) => Some(v),
        None => was.cloned().flatten(),
    };
    let as2_url = keep(given.as2_url, was_as2.map(|t| &t.as2_url));
    let our_as2_id = keep(given.our_as2_id, was_as2.map(|t| &t.our_as2_id));
    let their_as2_id = keep(given.their_as2_id, was_as2.map(|t| &t.their_as2_id));
    let their_certificate = keep(
        given.their_certificate,
        was_as2.map(|t| &t.their_certificate),
    );
    let mdn_url = keep(given.mdn_url, was_as2.map(|t| &t.mdn_url));
    let allow_legacy = given
        .allow_legacy
        .or(was_as2.map(|t| t.allow_legacy))
        .unwrap_or(false);
    let compress = given
        .compress
        .or(was_as2.map(|t| t.compress))
        .unwrap_or(false);
    let mdn = text(given.mdn)
        .or(was_as2.map(|t| t.mdn.clone()))
        .unwrap_or_else(|| "sync".into())
        .to_ascii_lowercase();
    // `none` turns signing or encryption off; absent keeps it, and a new
    // transport signs with SHA-256 and encrypts with AES-256.
    let choose =
        |given: Option<String>, was: Option<&Option<String>>, default: &str| match text(given) {
            Some(v) if v.eq_ignore_ascii_case("none") => None,
            Some(v) => Some(v.to_ascii_lowercase()),
            None => match was {
                Some(was) => was.clone(),
                None => Some(default.to_owned()),
            },
        };
    let sign_algorithm = choose(
        given.sign_algorithm,
        was_as2.map(|t| &t.sign_algorithm),
        "sha256",
    );
    let encrypt_algorithm = choose(
        given.encrypt_algorithm,
        was_as2.map(|t| &t.encrypt_algorithm),
        "aes256-cbc",
    );

    if let Some(sign) = &sign_algorithm {
        match Digest::from_name(sign) {
            None => {
                return Err(Error::field(
                    "sign_algorithm",
                    "is sha256, sha384, sha512, sha1 or none",
                ));
            }
            Some(d) if d.is_legacy() && !allow_legacy => {
                return Err(Error::field(
                    "sign_algorithm",
                    "sha1 is accepted only with allow_legacy",
                ));
            }
            Some(_) => {}
        }
    }
    let sign_algorithm = sign_algorithm.map(|s| s.replace('-', ""));
    if let Some(encrypt) = &encrypt_algorithm
        && Cipher::from_name(encrypt).is_none()
    {
        return Err(Error::field(
            "encrypt_algorithm",
            "is aes128-cbc, aes192-cbc, aes256-cbc or none (3DES is not supported)",
        ));
    }
    let encrypt_algorithm = encrypt_algorithm
        .and_then(|e| Cipher::from_name(&e))
        .map(|c| c.name().to_owned());
    if !matches!(mdn.as_str(), "sync" | "async" | "none") {
        return Err(Error::field("mdn", "is sync, async or none"));
    }
    for (field, id) in [("our_as2_id", &our_as2_id), ("their_as2_id", &their_as2_id)] {
        if let Some(id) = id
            && super::as2_id(id).as_deref() != Some(id.as_str())
        {
            return Err(Error::field(
                field,
                "is 1 to 128 printable characters, without quotes or backslashes",
            ));
        }
    }
    if let Some(pem) = &their_certificate {
        let certificates = super::keys::theirs(pem)?;
        if certificates.is_empty() {
            return Err(Error::field(
                "their_certificate",
                "holds no certificate in PEM",
            ));
        }
    }
    if let Some(url) = &as2_url {
        super::client::check_target(url)
            .await
            .map_err(|e| Error::field("as2_url", e.to_string()))?;
    }
    if let Some(url) = &mdn_url {
        let parsed =
            reqwest::Url::parse(url).map_err(|_| Error::field("mdn_url", "is not a URL"))?;
        if !matches!(parsed.scheme(), "https" | "http") {
            return Err(Error::field("mdn_url", "is an http or https URL"));
        }
    }
    Ok(Settings {
        as2_url,
        our_as2_id,
        their_as2_id,
        their_certificate,
        sign_algorithm,
        encrypt_algorithm,
        compress,
        mdn,
        mdn_url,
        allow_legacy,
    })
}
