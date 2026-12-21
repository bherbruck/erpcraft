//! `POST /edi/as2`: what partners send us, and their asynchronous
//! receipts for what we sent them. Not a command: the body is a MIME
//! message and the caller has no token. Who it is comes from the message
//! itself, bound through every layer:
//!
//! 1. `AS2-From` and `AS2-To` name one active AS2 transport;
//! 2. the signature must verify against that transport's partner
//!    certificate (and the message must be signed and encrypted as the
//!    transport says);
//! 3. the interchange inside is handed to `edi.receive` with that
//!    transport, as its run-as user, and is taken only from a partner of
//!    that transport.
//!
//! What fails any step is answered with a receipt that says why, and
//! nothing is stored. A `Message-ID` seen before is answered with the
//! receipt it got, and nothing is done twice.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine;
use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::command::{self, Options};
use erpcraft_kernel::{Error, Kernel};
use serde_json::json;
use uuid::Uuid;

use super::cms::Digest;
use super::message::{Mic, Opening, receipt_options, unpack};
use super::{As2Error, Failure, MAX_REQUEST, as2_id, keys, mdn, mime, quote_id};
use crate::segment::MAX_BYTES;
use crate::transport::{self, Transport};

/// The AS2 endpoint, to mount beside the API.
pub fn router(kernel: Kernel) -> Router {
    Router::new()
        .route("/edi/as2", post(receive))
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .with_state(kernel)
}

fn text(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        message.to_owned(),
    )
        .into_response()
}

async fn receive(State(kernel): State<Kernel>, headers: HeaderMap, body: Bytes) -> Response {
    let h: Vec<(String, String)> = headers
        .iter()
        .map(|(n, v)| {
            (
                n.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let get = |name: &str| mime::header(&h, name).map(str::to_owned);
    let (Some(from), Some(to)) = (
        get("as2-from").as_deref().and_then(as2_id),
        get("as2-to").as_deref().and_then(as2_id),
    ) else {
        return text(
            StatusCode::BAD_REQUEST,
            "an AS2 message names its sender and receiver in AS2-From and AS2-To",
        );
    };
    let transport = match find(&kernel, &from, &to).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            tracing::info!(from, to, "an AS2 message for no transport was refused");
            return text(
                StatusCode::FORBIDDEN,
                "no AS2 partner is set up with these identifiers",
            );
        }
        Err(error) => {
            tracing::error!(%error, "an AS2 message could not be looked up");
            return text(StatusCode::SERVICE_UNAVAILABLE, "try again later");
        }
    };
    let result = if is_receipt(&h, &body) {
        receipt(&kernel, &transport, &h, &body).await
    } else {
        message(&kernel, &transport, &h, &body).await
    };
    match result {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, transport = %transport.code, "an AS2 message failed");
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the message could not be processed",
            )
        }
    }
}

async fn find(kernel: &Kernel, from: &str, to: &str) -> erpcraft_kernel::Result<Option<Transport>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM edi_transport
         WHERE kind = 'as2' AND active AND their_as2_id = $1 AND our_as2_id = $2",
    )
    .bind(from)
    .bind(to)
    .fetch_optional(kernel.pool())
    .await?;
    match id {
        Some(id) => {
            let mut conn = kernel.pool().acquire().await?;
            Ok(Some(transport::load(&mut conn, id).await?))
        }
        None => Ok(None),
    }
}

/// An asynchronous receipt rather than a message: a `multipart/report`,
/// or a signed one.
fn is_receipt(headers: &[(String, String)], body: &[u8]) -> bool {
    let media = mime::header(headers, "content-type")
        .map(mime::media_type)
        .unwrap_or_default();
    if media == "multipart/report" {
        return true;
    }
    if media != "multipart/signed" {
        return false;
    }
    let raw = mime::write(
        &[(
            "Content-Type",
            mime::header(headers, "content-type")
                .unwrap_or("")
                .to_owned(),
        )],
        body,
    );
    mime::Entity::parse(&raw)
        .and_then(|e| e.parts())
        .ok()
        .and_then(|parts| parts.first().map(|p| p.media_type()))
        .is_some_and(|m| m == "multipart/report")
}

// --------------------------------------------------------------- receipts

async fn receipt(
    kernel: &Kernel,
    t: &Transport,
    h: &[(String, String)],
    body: &[u8],
) -> erpcraft_kernel::Result<Response> {
    let certificates = keys::theirs(t.their_certificate.as_deref().unwrap_or(""))?;
    let read = match mdn::read(
        h,
        body,
        &certificates,
        t.sign_algorithm.is_some(),
        t.allow_legacy,
    ) {
        Ok(read) => read,
        Err(e) => return Ok(text(StatusCode::BAD_REQUEST, &e.to_string())),
    };
    let mut tx = kernel.pool().begin().await?;
    let sent: Option<(Uuid, Option<String>, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT id, mic, interchange_id, mdn_state FROM edi_as2_message
         WHERE transport_id = $1 AND direction = 'out' AND message_id = $2 FOR UPDATE",
    )
    .bind(t.id)
    .bind(&read.receipt.original_message_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, mic, interchange, state)) = sent else {
        return Ok(text(
            StatusCode::BAD_REQUEST,
            "the receipt names no message we sent this partner",
        ));
    };
    if state != "pending" {
        // A receipt sent twice: the first one stands.
        return Ok(text(StatusCode::OK, "the receipt was taken before"));
    }
    let expected = mic.as_deref().and_then(Mic::parse);
    let problem = if let Some(f) = read.receipt.failure {
        Some(format!(
            "the partner did not process the message: {} ({})",
            f.modifier(),
            read.disposition
        ))
    } else {
        match (&read.receipt.mic, &expected, t.sign_algorithm.is_some()) {
            (Some(theirs), Some(ours), _) if theirs.value != ours.value => Some(format!(
                "the receipt's MIC {} is not ours {}",
                theirs.header(),
                ours.header()
            )),
            (None, _, true) => Some("the receipt carries no MIC".to_owned()),
            _ => None,
        }
    };
    sqlx::query(
        "UPDATE edi_as2_message SET mdn_state = $2, mdn_content_type = $3, mdn = $4, error = $5,
             receipt_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(if problem.is_some() {
        "failed"
    } else {
        "received"
    })
    .bind(mime::header(h, "content-type"))
    .bind(body)
    .bind(&problem)
    .execute(&mut *tx)
    .await?;
    if let (Some(why), Some(interchange)) = (&problem, interchange) {
        sqlx::query(
            "UPDATE edi_interchange SET state = 'failed', error = $2 WHERE id = $1 AND state = 'sent'",
        )
        .bind(interchange)
        .bind(why)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(text(StatusCode::OK, "the receipt was taken"))
}

// --------------------------------------------------------------- messages

async fn message(
    kernel: &Kernel,
    t: &Transport,
    h: &[(String, String)],
    body: &[u8],
) -> erpcraft_kernel::Result<Response> {
    let get = |name: &str| mime::header(h, name).map(str::to_owned);
    let message_id: String = get("message-id")
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(998)
        .collect();
    if message_id.trim().len() < 3 {
        return Ok(text(
            StatusCode::BAD_REQUEST,
            "an AS2 message carries a Message-ID",
        ));
    }
    let wants_receipt = get("disposition-notification-to").is_some();
    let (wants_signed, digests) = receipt_options(
        get("disposition-notification-options").as_deref(),
        t.allow_legacy,
    );
    let async_url = get("receipt-delivery-option").filter(|u| !u.trim().is_empty());

    // The same Message-ID again: the receipt it got, and nothing more.
    let before: Option<(Option<String>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT mdn_content_type, mdn FROM edi_as2_message
         WHERE transport_id = $1 AND direction = 'in' AND message_id = $2",
    )
    .bind(t.id)
    .bind(&message_id)
    .fetch_optional(kernel.pool())
    .await?;
    if let Some((content_type, receipt)) = before {
        return Ok(match (content_type, receipt, &async_url) {
            (Some(content_type), Some(receipt), None) => {
                receipt_response(t, &content_type, receipt)
            }
            _ => text(StatusCode::OK, "the message was received before"),
        });
    }

    let mut conn = kernel.pool().acquire().await?;
    let ours = keys::ours(kernel, &mut conn, t).await?;
    let theirs = keys::theirs(t.their_certificate.as_deref().unwrap_or(""))?;
    drop(conn);
    let opened = unpack(
        h,
        body,
        &Opening {
            keys: &ours,
            partner: &theirs,
            allow_legacy: t.allow_legacy,
            require_signed: t.sign_algorithm.is_some(),
            require_encrypted: t.encrypt_algorithm.is_some(),
            limit: MAX_BYTES,
            mic_digests: &digests,
        },
    );
    let (failure, why, mic, interchanges) = match opened {
        Err(e) => (Some(e.failure), e.message, None, vec![]),
        Ok(opened) => {
            let name = opened
                .filename
                .clone()
                .unwrap_or_else(|| message_id.clone());
            match deliver(kernel, t, &opened.payload, &name).await {
                Ok(ids) => (
                    None,
                    "The message was received and stored.".to_owned(),
                    Some(opened.mic),
                    ids,
                ),
                Err(why) => (Some(Failure::Unexpected), why, Some(opened.mic), vec![]),
            }
        }
    };
    if let Some(f) = failure {
        tracing::info!(transport = %t.code, failure = f.modifier(), why, "an AS2 message was refused");
    }

    // The receipt, signed with our newest key when the sender asked.
    let receipt = mdn::Receipt {
        recipient: t.our_as2_id.clone().unwrap_or_default(),
        original_message_id: message_id.clone(),
        failure,
        text: if failure.is_some() {
            format!("The message was not processed: {why}")
        } else {
            why.clone()
        },
        mic,
    };
    let digest = digests
        .first()
        .copied()
        .or(t.sign_algorithm.as_deref().and_then(Digest::from_name))
        .unwrap_or(Digest::Sha256);
    let signer = if wants_signed { ours.first() } else { None };
    let layer = mdn::build(&receipt, signer.map(|k| (k, digest)))
        .map_err(|e| Error::internal(e.to_string()))?;
    let content_type = layer.content_type().to_owned();
    let state = if !wants_receipt {
        "not_requested"
    } else if failure.is_some() {
        "failed"
    } else {
        "sent"
    };
    sqlx::query(
        "INSERT INTO edi_as2_message (id, transport_id, direction, message_id, interchange_id,
             mic, mdn_state, mdn_content_type, mdn, error, receipt_at)
         VALUES ($1, $2, 'in', $3, $4, $5, $6, $7, $8, $9, now())
         ON CONFLICT (transport_id, direction, message_id) DO NOTHING",
    )
    .bind(erpcraft_kernel::new_id())
    .bind(t.id)
    .bind(&message_id)
    .bind(interchanges.first())
    .bind(receipt.mic.as_ref().map(Mic::header))
    .bind(state)
    .bind(wants_receipt.then_some(&content_type))
    .bind(wants_receipt.then_some(&layer.body))
    .bind(failure.map(|_| &why))
    .execute(kernel.pool())
    .await?;
    if !wants_receipt {
        return Ok(text(StatusCode::OK, "received"));
    }
    if let Some(url) = async_url {
        let t = t.clone();
        let body = layer.body.clone();
        tokio::spawn(async move {
            if let Err(error) = post_receipt(&t, &url, &content_type, body).await {
                tracing::warn!(transport = %t.code, %error, "an asynchronous AS2 receipt was not delivered");
            }
        });
        return Ok(text(StatusCode::OK, "received; the receipt follows"));
    }
    Ok(receipt_response(t, &content_type, layer.body))
}

/// Hand the payload to `edi.receive`, each interchange in it, as the
/// transport's run-as user and with the transport, so only a partner of
/// it may have sent it. Returns the interchanges stored.
async fn deliver(
    kernel: &Kernel,
    t: &Transport,
    payload: &[u8],
    name: &str,
) -> std::result::Result<Vec<Uuid>, String> {
    let Some(user) = t.run_as_user_id else {
        return Err(format!(
            "transport {} takes nothing: it has no run-as user",
            t.code
        ));
    };
    let actor = load_actor(kernel.pool(), user, None)
        .await
        .map_err(|_| format!("transport {}'s run-as user is not active", t.code))?;
    let mut ids = Vec::new();
    for piece in transport::split(payload) {
        let input = json!({
            "content_base64": base64::engine::general_purpose::STANDARD.encode(piece),
            "company_id": t.company_id,
            "transport_id": t.id,
            "remote_name": name,
        });
        let received = command::execute(kernel, &actor, "edi.receive", input, Options::default())
            .await
            .map_err(|e| e.to_string())?;
        match received["interchange"]["state"].as_str() {
            Some("unroutable") => {
                return Err("the interchange names no partner of this transport".into());
            }
            Some("unreadable") => return Err("the interchange cannot be read as EDI".into()),
            _ => {}
        }
        if let Some(id) = received["interchange"]["id"]
            .as_str()
            .and_then(|s| s.parse().ok())
        {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn receipt_response(t: &Transport, content_type: &str, body: Vec<u8>) -> Response {
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    let mut set = |name: &'static str, value: String| {
        if let Ok(v) = HeaderValue::from_str(&value) {
            headers.insert(name, v);
        }
    };
    set("content-type", content_type.to_owned());
    set("as2-version", "1.2".into());
    set("as2-from", quote_id(t.our_as2_id.as_deref().unwrap_or("")));
    set("as2-to", quote_id(t.their_as2_id.as_deref().unwrap_or("")));
    set("message-id", super::new_message_id("erpcraft"));
    set("mime-version", "1.0".into());
    response
}

/// POST a receipt to the address the sender gave, as AS2.
async fn post_receipt(
    t: &Transport,
    url: &str,
    content_type: &str,
    body: Vec<u8>,
) -> std::result::Result<(), As2Error> {
    let fail = |m: String| As2Error::new(Failure::Unexpected, m);
    let url = super::client::check_url(url).map_err(|e| fail(e.to_string()))?;
    let response = super::client::http()
        .map_err(|e| fail(e.to_string()))?
        .post(url)
        .header("Content-Type", content_type)
        .header("AS2-Version", "1.2")
        .header("AS2-From", quote_id(t.our_as2_id.as_deref().unwrap_or("")))
        .header("AS2-To", quote_id(t.their_as2_id.as_deref().unwrap_or("")))
        .header("Message-ID", super::new_message_id("erpcraft"))
        .header("MIME-Version", "1.0")
        .body(body)
        .send()
        .await
        .map_err(|e| fail(e.to_string()))?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(fail(format!(
            "the partner answered HTTP {}",
            response.status()
        )))
    }
}
