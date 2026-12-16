//! `/ext/<module>/...`: the HTTP routes modules declare
//! ([`erpcraft_kernel::route`]). Who may call is the route's to say:
//! a bearer token through the client-policy gate, a signature checked
//! against a binding's secret, or anyone within a rate per address.
//!
//! A signature route is held to a rate per address too
//! ([`route::SIGNED_PER_MINUTE`]) before any signature is checked, so that
//! nobody can make the server hash for free. A timestamped signature is
//! refused when it is stale, and when its binding took it before.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use erpcraft_kernel::route::{self, RouteAuth, RouteCall, RouteRequest, RouteSpec};
use erpcraft_kernel::{Error, Kernel, Uuid};
use serde_json::json;

use crate::ApiError;

/// A public route's bucket: module, route and the caller's address.
type BucketKey = (String, String, Option<IpAddr>);

/// The requests a minute public and signature routes have taken, per
/// route and address.
#[derive(Default)]
pub(crate) struct PublicLimits {
    buckets: Mutex<HashMap<BucketKey, (f64, Instant)>>,
}

/// Buckets idle this long are dropped.
const IDLE: Duration = Duration::from_secs(600);

impl PublicLimits {
    /// Take one request, or say in how many seconds there is one.
    fn take(&self, key: BucketKey, per_minute: u32) -> Result<(), u64> {
        let now = Instant::now();
        let capacity = f64::from(per_minute.max(1));
        let rate = capacity / 60.0;
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if buckets.len() > 10_000 {
            buckets.retain(|_, (_, at)| now.saturating_duration_since(*at) < IDLE);
        }
        let (tokens, at) = buckets.entry(key).or_insert((capacity, now));
        *tokens = (*tokens + now.saturating_duration_since(*at).as_secs_f64() * rate).min(capacity);
        *at = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            Ok(())
        } else {
            Err((((1.0 - *tokens) / rate).ceil() as u64).max(1))
        }
    }
}

fn error(status: StatusCode, error: Error) -> Response {
    (status, Json(json!({ "error": error.to_json() }))).into_response()
}

/// 429 with when to try again.
fn too_many(per_minute: u32, retry_after: u64) -> Response {
    let mut response = error(
        StatusCode::TOO_MANY_REQUESTS,
        Error::validation(format!(
            "this route takes {per_minute} requests a minute from one address; try again in \
             {retry_after} seconds"
        )),
    );
    response.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        HeaderValue::from(retry_after),
    );
    response
}

/// Whether `module` is a silo-zone module turned off for `company`.
async fn off(kernel: &Kernel, module: &str, company: Uuid) -> Result<bool, Error> {
    let mut conn = kernel.pool().acquire().await?;
    erpcraft_kernel::zone::is_off(kernel.registry(), &mut conn, module, company).await
}

pub(crate) async fn handle(
    kernel: Kernel,
    limits: Arc<PublicLimits>,
    request: Request,
) -> Response {
    match serve(kernel, limits, request).await {
        Ok(response) => response,
        Err(error) => ApiError(error).into_response(),
    }
}

async fn serve(
    kernel: Kernel,
    limits: Arc<PublicLimits>,
    request: Request,
) -> Result<Response, Error> {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_owned();
    let Some(rest) = path.strip_prefix("/ext/") else {
        return Err(Error::not_found("route"));
    };
    let (module, below) = match rest.split_once('/') {
        Some((module, below)) => (module.to_owned(), format!("/{below}")),
        None => (rest.to_owned(), "/".to_owned()),
    };
    let method = route::Method::parse(parts.method.as_str());
    let registry = kernel.registry();
    let ours: Vec<&RouteSpec> = registry
        .routes()
        .filter(|(m, _)| *m == module)
        .map(|(_, r)| r)
        .collect();
    let Some((spec, params)) = ours
        .iter()
        .filter(|r| Some(r.method) == method)
        .find_map(|r| r.matches(&below).map(|params| (*r, params)))
    else {
        if ours.iter().any(|r| r.matches(&below).is_some()) {
            return Ok(error(
                StatusCode::METHOD_NOT_ALLOWED,
                Error::validation(format!("{} is not answered here", parts.method)),
            ));
        }
        return Err(Error::not_found("route"));
    };

    // The body, refused unread when it says it is too large.
    let declared = parts
        .headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    let too_large = || {
        error(
            StatusCode::PAYLOAD_TOO_LARGE,
            Error::validation(format!("this route takes at most {} bytes", spec.max_body)),
        )
    };
    if declared.is_some_and(|n| n > spec.max_body) {
        return Ok(too_large());
    }
    let Ok(body) = axum::body::to_bytes(body, spec.max_body).await else {
        return Ok(too_large());
    };

    let address = crate::client_address(&kernel, &parts);
    let request = RouteRequest {
        method: spec.method,
        path: below,
        uri: parts
            .uri
            .path_and_query()
            .map_or_else(|| path.clone(), |p| p.as_str().to_owned()),
        params,
        query: axum::extract::Query::<Vec<(String, String)>>::try_from_uri(&parts.uri)
            .map(|q| q.0)
            .map_err(|_| Error::validation("the query string cannot be read"))?,
        headers: parts
            .headers
            .iter()
            .map(|(n, v)| {
                (
                    n.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body: body.to_vec(),
        address,
    };

    let (actor, binding, _permit) = match &spec.auth {
        RouteAuth::Bearer => {
            let actor = crate::authenticate(&kernel, &parts.headers).await?;
            let permit = match crate::admit(&kernel, &actor, address, 1).await {
                Ok(permit) => permit,
                Err(response) => return Ok(response),
            };
            (Some(actor), None, Some(permit))
        }
        RouteAuth::Signature(verifier) => {
            // Counted before anything is hashed.
            let key = (module.clone(), spec.name.clone(), address);
            if let Err(retry_after) = limits.take(key, route::SIGNED_PER_MINUTE) {
                return Ok(too_many(route::SIGNED_PER_MINUTE, retry_after));
            }
            let fresh = verifier.freshness(&request);
            if let Some(fresh) = &fresh
                && !route::is_fresh(fresh.at, verifier.tolerance())
            {
                return Err(Error::Unauthorized);
            }
            let Some((binding, actor)) = route::verify(&kernel, &module, spec, &request).await?
            else {
                return Err(Error::Unauthorized);
            };
            if let Some(fresh) = &fresh
                && !route::take_nonce(&kernel, binding.id, &fresh.nonce).await?
            {
                return Ok(error(
                    StatusCode::CONFLICT,
                    Error::state(
                        "this signed request was taken before; sign the next one afresh, with \
                         the time it is sent",
                    ),
                ));
            }
            let permit = match crate::admit(&kernel, &actor, address, 1).await {
                Ok(permit) => permit,
                Err(response) => return Ok(response),
            };
            (Some(actor), Some(binding), Some(permit))
        }
        RouteAuth::Public { per_minute } => {
            let key = (module.clone(), spec.name.clone(), address);
            if let Err(retry_after) = limits.take(key, *per_minute) {
                return Ok(too_many(*per_minute, retry_after));
            }
            (None, None, None)
        }
    };

    // A module turned off for the company the request is of answers as if
    // it had no such route.
    let company = binding.as_ref().and_then(|b| b.company_id).or_else(|| {
        request
            .query("company_id")
            .and_then(|c| Uuid::parse_str(c).ok())
    });
    if let Some(company) = company
        && off(&kernel, &module, company).await?
    {
        return Err(Error::not_found("route"));
    }

    let call = RouteCall {
        kernel: kernel.clone(),
        module,
        request,
        actor,
        binding,
    };
    let answer = spec.handler.handle(call).await?;
    let mut response = Response::new(Body::from(answer.body));
    *response.status_mut() =
        StatusCode::from_u16(answer.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    for (name, value) in answer.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    Ok(response)
}
