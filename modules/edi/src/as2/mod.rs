//! AS2 (RFC 4130): EDI over HTTP as S/MIME, signed, encrypted, compressed
//! or not, with a signed receipt (an MDN) that carries a digest of what
//! was received (the MIC).
//!
//! - [`mime`]: a bounded MIME reader and writer that hands back the exact
//!   bytes a signature covers;
//! - [`cms`]: signing, verifying, encrypting, decrypting and compressing,
//!   the one place that touches the crypto crates;
//! - [`message`]: a payload packed in its layers to send, and unpacked from
//!   them on receipt, with the MIC;
//! - [`mdn`]: the receipt, made and read;
//! - [`cert`]: a key and a self-signed certificate, made for a transport;
//! - [`server`] and [`client`]: `POST /edi/as2`, and sending with the
//!   receipt tracked; [`keys`] and [`settings`]: our keys and the
//!   partner's certificates, and a transport's settings (the module side,
//!   with the database).
//!
//! Like the format layer, [`mime`], [`cms`], [`message`], [`mdn`] and
//! [`cert`] use neither the database nor the kernel.

pub mod cert;
pub mod client;
pub mod cms;
pub mod keys;
pub mod mdn;
pub mod message;
pub mod mime;
pub mod server;
pub mod settings;

use std::fmt;

/// Why a message was not taken, as an MDN says it (RFC 4130, 7.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// `decryption-failed`
    Decryption,
    /// `authentication-failed`: the signature is not the partner's.
    Authentication,
    /// `integrity-check-failed`: the content is not what was signed.
    Integrity,
    /// `insufficient-message-security`: unsigned or unencrypted where the
    /// transport requires it, or an algorithm it does not allow.
    InsufficientSecurity,
    /// `decompression-failed`
    Decompression,
    /// `unexpected-processing-error`
    Unexpected,
}

impl Failure {
    /// The disposition modifier an MDN carries for it.
    pub fn modifier(self) -> &'static str {
        match self {
            Failure::Decryption => "decryption-failed",
            Failure::Authentication => "authentication-failed",
            Failure::Integrity => "integrity-check-failed",
            Failure::InsufficientSecurity => "insufficient-message-security",
            Failure::Decompression => "decompression-failed",
            Failure::Unexpected => "unexpected-processing-error",
        }
    }
}

/// What went wrong with an AS2 message, and which MDN error it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct As2Error {
    pub failure: Failure,
    pub message: String,
}

impl As2Error {
    pub fn new(failure: Failure, message: impl Into<String>) -> As2Error {
        As2Error {
            failure,
            message: message.into(),
        }
    }
}

impl fmt::Display for As2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.failure.modifier())
    }
}

impl std::error::Error for As2Error {}

/// The most bytes of an AS2 request body read, before anything else.
pub const MAX_REQUEST: usize = 8 * 1024 * 1024;

/// An AS2 identifier, as `AS2-From` and `AS2-To` carry it: 1 to 128
/// printable ASCII characters, quoted when it has spaces (RFC 4130, 6.2).
pub fn as2_id(value: &str) -> Option<String> {
    let v = value.trim();
    let v = v
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(v);
    let ok = !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\');
    ok.then(|| v.to_owned())
}

/// An identifier as a header carries it: quoted when it has a space.
pub fn quote_id(id: &str) -> String {
    if id.contains(' ') {
        format!("\"{id}\"")
    } else {
        id.to_owned()
    }
}

/// A Message-ID of ours: `<random@host>`.
pub fn new_message_id(host: &str) -> String {
    let mut bytes = [0u8; 16];
    aws_lc_rs::rand::fill(&mut bytes).ok();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let host: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .take(100)
        .collect();
    format!(
        "<erpcraft-{hex}@{}>",
        if host.is_empty() { "erpcraft" } else { &host }
    )
}
