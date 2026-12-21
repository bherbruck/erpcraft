//! Sending an interchange by AS2: packed as the transport says, POSTed
//! with a time limit and no redirects to a public address, and the
//! receipt read: a signed receipt whose MIC matches is the proof of
//! delivery. An asynchronous receipt comes later to `POST /edi/as2` and is
//! matched by its `Original-Message-ID`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use erpcraft_kernel::{Error, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use sqlx::PgConnection;
use uuid::Uuid;

use super::cms::{Cipher, Digest};
use super::message::{Mic, Packing, pack};
use super::{keys, mdn, quote_id};
use crate::transport::{Transport, allow_private};

/// How long a partner has to answer a POST, receipt included.
const TIMEOUT: Duration = Duration::from_secs(120);
/// The most bytes of a receipt read.
const MAX_RECEIPT: usize = 256 * 1024;

fn refuse(host: &str, reason: &str) -> Error {
    tracing::warn!(host, reason, "an AS2 URL was refused");
    Error::validation("the URL does not lead to a public address")
}

/// What the URL alone says: https (http only where private addresses are
/// allowed, for tests), no credentials, no literal private address.
pub fn check_url(url: &str) -> Result<reqwest::Url> {
    let allow = allow_private();
    let url = reqwest::Url::parse(url.trim())
        .map_err(|e| Error::validation(format!("the URL is not valid: {e}")))?;
    match url.scheme() {
        "https" => {}
        "http" if allow => {}
        _ => return Err(Error::validation("the URL must use https")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::validation(
            "the URL cannot carry a user name or password",
        ));
    }
    let literal = match url.host() {
        Some(url::Host::Ipv4(ip)) => Some(std::net::IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(std::net::IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => None,
        None => return Err(Error::validation("the URL needs a host")),
    };
    match literal {
        Some(ip) if !allow && !erpcraft_core::net::is_public(ip) => {
            Err(refuse(&ip.to_string(), "the address is not public"))
        }
        _ => Ok(url),
    }
}

async fn lookup(host: &str, allow: bool) -> Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> =
        match tokio::time::timeout(Duration::from_secs(10), tokio::net::lookup_host((host, 0)))
            .await
        {
            Ok(Ok(addrs)) => addrs.collect(),
            _ => return Err(refuse(host, "the name was not found")),
        };
    if addrs.is_empty() {
        return Err(refuse(host, "the name has no address"));
    }
    if !allow && addrs.iter().any(|a| !erpcraft_core::net::is_public(a.ip())) {
        return Err(refuse(
            host,
            "the name leads to an address that is not public",
        ));
    }
    Ok(addrs)
}

/// [`check_url`], and that the name leads to public addresses now.
pub async fn check_target(url: &str) -> Result<reqwest::Url> {
    let url = check_url(url)?;
    if let Some(url::Host::Domain(name)) = url.host() {
        lookup(name, allow_private()).await?;
    }
    Ok(url)
}

/// The client's name lookup: what it connects to is what was checked.
struct Guarded {
    allow: bool,
}

impl Resolve for Guarded {
    fn resolve(&self, name: Name) -> Resolving {
        let allow = self.allow;
        Box::pin(async move {
            let addrs = lookup(name.as_str(), allow)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// The HTTP client for partners: a time limit, no redirects, no proxy,
/// guarded name lookups.
pub fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(Arc::new(Guarded {
            allow: allow_private(),
        }))
        .user_agent(concat!("erpcraft-as2/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(Error::internal)
}

/// Read at most `limit` bytes of a response body.
pub async fn body(
    mut response: reqwest::Response,
    limit: usize,
) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if out.len() + chunk.len() > limit {
            return Err(format!("the answer is larger than {limit} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// What became of one send.
#[derive(Debug)]
pub enum Outcome {
    /// A receipt that says processed, with the MIC we expected.
    Delivered { message_id: String },
    /// Taken; its receipt is to come to POST /edi/as2, or none was asked.
    Accepted { message_id: String },
    /// The partner's receipt says it was not processed, or does not
    /// match: final, not tried again.
    Refused { message_id: String, why: String },
}

/// A failure to try again later: the partner could not be reached, or
/// did not answer as AS2.
#[derive(Debug)]
pub struct Retry(pub String);

/// Send one interchange's bytes to the transport's partner. The record of
/// the message is committed on its own (on a pooled connection) before the POST, so that
/// an asynchronous receipt that comes back at once finds it.
pub async fn send(
    kernel: &erpcraft_kernel::Kernel,
    conn: &mut PgConnection,
    t: &Transport,
    interchange_id: Uuid,
    file_name: &str,
    payload: &[u8],
    syntax: Option<&str>,
) -> Result<std::result::Result<Outcome, Retry>> {
    let url = match t.as2_url.as_deref().map(check_url) {
        Some(Ok(url)) => url,
        Some(Err(e)) => return Ok(Err(Retry(e.to_string()))),
        None => return Err(Error::validation("the AS2 transport has no URL")),
    };
    let ours = keys::ours(kernel, conn, t).await?;
    let theirs = keys::theirs(t.their_certificate.as_deref().unwrap_or(""))?;
    let digest = t
        .sign_algorithm
        .as_deref()
        .and_then(Digest::from_name)
        .map(Digest::for_signing);
    let cipher = t.encrypt_algorithm.as_deref().and_then(Cipher::from_name);
    let signing = match (digest, ours.first()) {
        (Some(d), Some(k)) => Some((k, d)),
        (Some(_), None) => {
            return Err(Error::validation(
                "the AS2 transport has no key of ours to sign with: as2.rotate makes one",
            ));
        }
        (None, _) => None,
    };
    let encrypting = match cipher {
        Some(c) => Some((
            keys::encrypt_for(&theirs).ok_or_else(|| {
                Error::validation("the AS2 transport has no certificate of the partner")
            })?,
            c,
        )),
        None => None,
    };
    let packed = pack(&Packing {
        payload,
        payload_type: match syntax {
            Some("edifact") => "application/edifact",
            Some("x12") => "application/edi-x12",
            _ => "application/octet-stream",
        },
        filename: Some(file_name),
        compress: t.compress,
        sign: signing,
        encrypt: encrypting,
    })
    .map_err(|e| Error::internal(e.to_string()))?;
    let our_id = t.our_as2_id.clone().unwrap_or_default();
    let their_id = t.their_as2_id.clone().unwrap_or_default();
    let host = t
        .mdn_url
        .as_deref()
        .and_then(|u| reqwest::Url::parse(u).ok())
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "erpcraft".into());
    let message_id = super::new_message_id(&host);
    let mut request = http()?
        .post(url)
        .header("AS2-Version", "1.2")
        .header("AS2-From", quote_id(&our_id))
        .header("AS2-To", quote_id(&their_id))
        .header("Message-ID", &message_id)
        .header("MIME-Version", "1.0")
        .header("Date", chrono::Utc::now().to_rfc2822())
        .header("Subject", "EDI");
    for (name, value) in &packed.outer.headers {
        request = request.header(*name, value);
    }
    let wants_receipt = t.mdn != "none";
    if wants_receipt {
        request = request.header("Disposition-Notification-To", quote_id(&our_id));
        if signing.is_some() {
            request = request.header(
                "Disposition-Notification-Options",
                format!(
                    "signed-receipt-protocol=optional, pkcs7-signature; \
                     signed-receipt-micalg=optional, {}",
                    packed.mic.digest.name()
                ),
            );
        }
        if t.mdn == "async"
            && let Some(mdn_url) = &t.mdn_url
        {
            request = request.header("Receipt-Delivery-Option", mdn_url);
        }
    }
    sqlx::query(
        "INSERT INTO edi_as2_message (id, transport_id, direction, message_id, interchange_id,
             mic, mdn_state)
         VALUES ($1, $2, 'out', $3, $4, $5, $6)",
    )
    .bind(erpcraft_kernel::new_id())
    .bind(t.id)
    .bind(&message_id)
    .bind(interchange_id)
    .bind(packed.mic.header())
    .bind(if wants_receipt {
        "pending"
    } else {
        "not_requested"
    })
    .execute(kernel.pool())
    .await?;
    let response = match request.body(packed.outer.body).send().await {
        Ok(r) => r,
        Err(e) => {
            let why = if e.is_timeout() {
                "the partner did not answer in time".to_owned()
            } else {
                format!("the partner could not be reached: {e}")
            };
            record(conn, t.id, &message_id, "failed", None, Some(&why)).await?;
            return Ok(Err(Retry(why)));
        }
    };
    let status = response.status();
    if !status.is_success() {
        let why = format!("the partner answered HTTP {}", status.as_u16());
        record(conn, t.id, &message_id, "failed", None, Some(&why)).await?;
        return Ok(Err(Retry(why)));
    }
    if t.mdn != "sync" {
        return Ok(Ok(Outcome::Accepted { message_id }));
    }
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(n, v)| {
            (
                n.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let receipt = match body(response, MAX_RECEIPT).await {
        Ok(b) => b,
        Err(why) => {
            record(conn, t.id, &message_id, "failed", None, Some(&why)).await?;
            return Ok(Err(Retry(why)));
        }
    };
    let content_type = super::mime::header(&headers, "content-type").map(str::to_owned);
    let checked = check_receipt(
        t,
        &message_id,
        &packed.mic,
        &headers,
        &receipt,
        signing.is_some(),
    );
    let state = if checked.is_ok() {
        "received"
    } else {
        "failed"
    };
    record(
        conn,
        t.id,
        &message_id,
        state,
        Some((content_type, &receipt)),
        checked.as_ref().err().map(String::as_str),
    )
    .await?;
    Ok(Ok(match checked {
        Ok(()) => Outcome::Delivered { message_id },
        Err(why) => Outcome::Refused { message_id, why },
    }))
}

/// Whether a receipt proves delivery of what we sent: signed by the
/// partner when we asked for a signed one, for our Message-ID, processed,
/// and with our MIC when what we sent was signed.
pub fn check_receipt(
    t: &Transport,
    message_id: &str,
    mic: &Mic,
    headers: &[(String, String)],
    body: &[u8],
    signed: bool,
) -> std::result::Result<(), String> {
    let theirs =
        keys::theirs(t.their_certificate.as_deref().unwrap_or("")).map_err(|e| e.to_string())?;
    let read = mdn::read(headers, body, &theirs, signed, t.allow_legacy)
        .map_err(|e| format!("the receipt could not be read: {e}"))?;
    let r = &read.receipt;
    if !r.original_message_id.is_empty() && r.original_message_id != message_id {
        return Err(format!(
            "the receipt is for another message ({})",
            r.original_message_id
        ));
    }
    if let Some(failure) = r.failure {
        return Err(format!(
            "the partner did not process the message: {} ({})",
            failure.modifier(),
            read.disposition
        ));
    }
    match (&r.mic, signed) {
        (Some(theirs), _) if theirs.value != mic.value => Err(format!(
            "the receipt's MIC {} is not ours {}: what arrived is not what was sent",
            theirs.header(),
            mic.header()
        )),
        (None, true) => Err("the receipt carries no MIC".into()),
        _ => Ok(()),
    }
}

/// How the receipt of a message we sent ended.
pub async fn record(
    conn: &mut PgConnection,
    transport_id: Uuid,
    message_id: &str,
    state: &str,
    receipt: Option<(Option<String>, &[u8])>,
    error: Option<&str>,
) -> Result<()> {
    let (content_type, bytes) = match receipt {
        Some((c, b)) => (c, Some(b.to_vec())),
        None => (None, None),
    };
    sqlx::query(
        "UPDATE edi_as2_message SET mdn_state = $3,
             mdn_content_type = COALESCE($4, mdn_content_type), mdn = COALESCE($5, mdn),
             error = $6, receipt_at = CASE WHEN $5::bytea IS NULL THEN receipt_at ELSE now() END
         WHERE transport_id = $1 AND direction = 'out' AND message_id = $2",
    )
    .bind(transport_id)
    .bind(message_id)
    .bind(state)
    .bind(content_type)
    .bind(bytes)
    .bind(error)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
