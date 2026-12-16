//! HTTP API.
//!
//! Every route runs a registered command through the kernel. The
//! `/api/commands/{name}` route reaches all of them; the entity and
//! document routes are REST-shaped shortcuts for the generic ones.
//!
//! Signing in is not here: the module that authenticates users serves its
//! own routes.

use axum::body::Bytes;
use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use erpcraft_kernel::authz::{Permit, Refusal};
use erpcraft_kernel::command::{self, Options, Origin, Outcome, View};
use erpcraft_kernel::tabular::{self, Format};
use erpcraft_kernel::{Actor, Error, Kernel};
use serde::Deserialize;
use serde_json::{Map, Value, json};

mod events;
mod ext;

/// The API with a JSON index at `/` and a JSON "not found" for every
/// other path.
pub fn router(kernel: Kernel) -> Router {
    routes(kernel).route("/", get(index)).fallback(not_found)
}

/// The API routes alone, for a server that answers `/` and unknown paths
/// itself, for example with a user interface. It should still answer
/// unknown paths under `/api` with [`not_found`].
pub fn routes(kernel: Kernel) -> Router {
    // Each command's own limit is checked in `run_command`; the route
    // takes the largest any command declares.
    let largest = kernel
        .registry()
        .commands()
        .map(|c| c.meta.max_input_bytes)
        .max()
        .unwrap_or(command::DEFAULT_MAX_INPUT_BYTES);
    Router::new()
        .route(
            "/healthz",
            get(|| async { Json(json!({ "status": "ok" })) }),
        )
        .route("/api/auth/me", get(me))
        .route("/api/meta", get(meta))
        .route("/api/events/stream", get(events::stream))
        .route(
            "/api/batch",
            post(run_batch).layer(axum::extract::DefaultBodyLimit::max(
                command::MAX_BATCH_BYTES,
            )),
        )
        .route(
            "/api/commands/{name}",
            post(run_command).layer(axum::extract::DefaultBodyLimit::max(largest)),
        )
        .route(
            "/api/entities/{entity}",
            get(entity_list).post(entity_create),
        )
        .route(
            "/api/entities/{entity}/{id}",
            get(entity_get).patch(entity_update).delete(entity_delete),
        )
        .route(
            "/api/documents/{doc_type}",
            get(document_list).post(document_create),
        )
        .route(
            "/api/documents/{doc_type}/{id}",
            get(document_get)
                .patch(document_update)
                .delete(document_delete),
        )
        .route("/ext/{module}", axum::routing::any(ext_route))
        .route("/ext/{module}/{*rest}", axum::routing::any(ext_route))
        .layer(axum::Extension(std::sync::Arc::new(
            ext::PublicLimits::default(),
        )))
        .layer(axum::middleware::from_fn_with_state(
            kernel.clone(),
            translate_errors,
        ))
        .with_state(kernel)
}

/// A module's route under `/ext/<module>`; see [`erpcraft_kernel::route`].
async fn ext_route(
    State(kernel): State<Kernel>,
    axum::Extension(limits): axum::Extension<std::sync::Arc<ext::PublicLimits>>,
    request: axum::extract::Request,
) -> Response {
    ext::handle(kernel, limits, request).await
}

/// An error's message in the caller's language: `?locale=` or the
/// Accept-Language header, as for `/api/meta`. The code, field and line
/// stay as they are, so a client still tells errors apart by them; only
/// the text is translated, where a catalogue has it.
async fn translate_errors(
    State(kernel): State<Kernel>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let asked = request
        .uri()
        .query()
        .and_then(|q| {
            q.split('&')
                .find_map(|pair| pair.strip_prefix("locale="))
                .map(str::to_owned)
        })
        .or_else(|| {
            request
                .headers()
                .get(axum::http::header::ACCEPT_LANGUAGE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        });
    let response = next.run(request).await;
    let catalogues = kernel.registry().catalogues();
    let Some(locale) = asked.as_deref().and_then(|a| catalogues.negotiate(a)) else {
        return response;
    };
    if response.status().is_success() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "").into_response();
    };
    let mut value: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Response::from_parts(parts, axum::body::Body::from(bytes)),
    };
    if let Some(Value::String(message)) = value.pointer_mut("/error/message")
        && let Some(translated) = catalogues.translate_message(&locale, message)
    {
        *message = translated;
    }
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    parts.headers.insert(
        axum::http::header::CONTENT_LANGUAGE,
        axum::http::HeaderValue::from_str(&locale)
            .unwrap_or(axum::http::HeaderValue::from_static("de")),
    );
    Response::from_parts(parts, axum::body::Body::from(value.to_string()))
}

/// The answer to a path that is not a route.
pub async fn not_found() -> Response {
    ApiError(Error::not_found("route")).into_response()
}

/// Where to go from the root. Needs no token.
pub async fn index() -> Json<Value> {
    Json(json!({
        "name": "erpcraft",
        "version": env!("CARGO_PKG_VERSION"),
        "endpoints": {
            "health": "GET /healthz",
            "login": "POST /api/auth/login {email, password}",
            "describe": "GET /api/meta",
            "run_command": "POST /api/commands/{name}",
            "batch": "POST /api/batch {items: [{command, input}], stop_on_error}",
            "events": "GET /api/events/stream (server-sent events)",
            "entities": "/api/entities/{entity}",
            "documents": "/api/documents/{doc_type}",
            "mcp": "POST /mcp",
        },
        "note": "Every endpoint except health and login needs 'Authorization: Bearer <token>'.",
    }))
}

// ------------------------------------------------------------------- errors

pub struct ApiError(pub Error);

impl From<Error> for ApiError {
    fn from(err: Error) -> Self {
        ApiError(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = status_of(&self.0);
        // Internal details go to the log, not to the caller.
        if let Error::Internal(detail) = &self.0 {
            tracing::error!(%detail, "internal error");
        }
        (status, Json(json!({ "error": self.0.to_json() }))).into_response()
    }
}

/// The HTTP status an error is answered with.
pub fn status_of(error: &Error) -> StatusCode {
    match error {
        Error::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
        Error::NotFound(_) => StatusCode::NOT_FOUND,
        // Busy, not wrong: the same request again is expected to work.
        e @ Error::Conflict(_) if e.is_retry() => StatusCode::SERVICE_UNAVAILABLE,
        Error::Conflict(_) => StatusCode::CONFLICT,
        Error::Forbidden(_) => StatusCode::FORBIDDEN,
        Error::Unauthorized => StatusCode::UNAUTHORIZED,
        Error::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub type ApiResult = Result<Response, ApiError>;

pub fn ok(value: Value) -> ApiResult {
    Ok(Json(value).into_response())
}

/// What a create answers: 201 with the record it created; 202 when it
/// waits for approval and created nothing; 200 with the header
/// `Erpcraft-Existing: true` when its `$external_key` named a record that
/// exists, which it returns instead.
fn created(outcome: Outcome) -> ApiResult {
    if outcome.pending_approval {
        Ok((StatusCode::ACCEPTED, Json(outcome.output)).into_response())
    } else if outcome.existing {
        Ok(existing(Json(outcome.output).into_response()))
    } else {
        Ok((StatusCode::CREATED, Json(outcome.output)).into_response())
    }
}

/// The header that says a create returned a record that existed.
pub const EXISTING_HEADER: &str = "erpcraft-existing";

fn existing(mut response: Response) -> Response {
    response.headers_mut().insert(
        EXISTING_HEADER,
        axum::http::HeaderValue::from_static("true"),
    );
    response
}

// --------------------------------------------------------------- extraction

pub fn bearer(headers: &HeaderMap) -> Result<&str, Error> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or(Error::Unauthorized)
}

/// The caller a request's headers name: the bearer token's user, and,
/// when that user is a shared device (a service principal) and the request
/// sends `Erpcraft-Acting-Person` with a person's credential, that person
/// with it, the two holding only the rights both hold (see
/// [`erpcraft_kernel::acting`]).
pub async fn authenticate(kernel: &Kernel, headers: &HeaderMap) -> Result<Actor, Error> {
    let actor = kernel.authenticate(bearer(headers)?).await?;
    match headers.get(erpcraft_kernel::acting::HEADER) {
        None => Ok(actor),
        Some(value) => {
            let credential = value.to_str().map_err(|_| Error::Unauthorized)?;
            erpcraft_kernel::acting::act_for(kernel, actor, credential).await
        }
    }
}

/// The authenticated caller, let in under its client policy's limits at
/// the cost of one request. The permit is held while the request runs.
struct Auth(Actor, Permit);

impl FromRequestParts<Kernel> for Auth {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, kernel: &Kernel) -> Result<Self, Response> {
        let Signed(actor) = Signed::from_request_parts(parts, kernel)
            .await
            .map_err(IntoResponse::into_response)?;
        let permit = admit(kernel, &actor, client_address(kernel, parts), 1).await?;
        Ok(Auth(actor, permit))
    }
}

/// The authenticated caller, not yet let in: for a route that knows its
/// cost only from its body.
struct Signed(Actor);

impl FromRequestParts<Kernel> for Signed {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, kernel: &Kernel) -> Result<Self, ApiError> {
        Ok(Signed(authenticate(kernel, &parts.headers).await?))
    }
}

/// Where the request came from, as [`client_address`] says.
struct Address(Option<IpAddr>);

impl FromRequestParts<Kernel> for Address {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        kernel: &Kernel,
    ) -> Result<Self, Self::Rejection> {
        Ok(Address(client_address(kernel, parts)))
    }
}

/// The address a request came from: its peer, or what a trusted proxy
/// says in `X-Forwarded-For` (`ERPCRAFT_TRUSTED_PROXIES`). `None` when the
/// server was not given the peer's address.
pub fn client_address(kernel: &Kernel, parts: &Parts) -> Option<IpAddr> {
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip());
    // Several headers are one list, in order.
    let forwarded: Vec<&str> = parts
        .headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    let forwarded = (!forwarded.is_empty()).then(|| forwarded.join(","));
    kernel.client_address(peer, forwarded.as_deref())
}

/// Let `actor` in at `cost`, or answer 429 with `Retry-After`, or 403 for
/// an address.
pub async fn admit(
    kernel: &Kernel,
    actor: &Actor,
    address: Option<IpAddr>,
    cost: u32,
) -> Result<Permit, Response> {
    kernel.admit(actor, address, cost).await.map_err(refused)
}

/// The answer to a request refused by a client policy's limits.
pub fn refused(refusal: Refusal) -> Response {
    let message = refusal.message();
    match refusal {
        Refusal::TooMany { retry_after, .. } => {
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({ "error": { "code": "too_many_requests", "message": message } })),
            )
                .into_response();
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(retry_after),
            );
            response
        }
        Refusal::Address { .. } => ApiError(Error::forbidden(message)).into_response(),
    }
}

/// Parse a JSON body, treating an empty body as `{}`.
pub fn parse_body(body: &Bytes) -> Result<Value, Error> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(body)
        .map_err(|e| Error::validation(format!("the request body is not valid JSON: {e}")))
}

fn parse_object(body: &Bytes) -> Result<Map<String, Value>, Error> {
    match parse_body(body)? {
        Value::Object(map) => Ok(map),
        _ => Err(Error::validation("the request body must be a JSON object")),
    }
}

fn idempotency_key(headers: &HeaderMap) -> Option<String> {
    headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

type Fields = Map<String, Value>;

/// Split the parameters every list takes (`limit`, `offset`, `q`, `where`,
/// `params`, `time_zone`, `sort`)
/// from the rest of a query string. `sort` is a comma-separated list.
fn paging(query: Vec<(String, String)>) -> Result<(Fields, Fields), Error> {
    let (mut page, mut rest) = (Map::new(), Map::new());
    for (key, value) in query {
        match key.as_str() {
            "limit" | "offset" => {
                let number: i64 = value
                    .parse()
                    .map_err(|_| Error::validation(format!("'{key}' must be a whole number")))?;
                page.insert(key, json!(number));
            }
            "q" | "where" | "time_zone" => {
                page.insert(key, json!(value));
            }
            // The values a condition reads as `params.<name>`, as a JSON object.
            "params" => {
                let params: Value = serde_json::from_str(&value).map_err(|e| {
                    Error::validation(format!("'params' must be a JSON object: {e}"))
                })?;
                if !params.is_object() {
                    return Err(Error::validation("'params' must be a JSON object"));
                }
                page.insert(key, params);
            }
            "active_only" => {
                page.insert(key, json!(value == "true"));
            }
            "sort" => {
                let fields: Vec<&str> = value
                    .split(',')
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                    .collect();
                page.insert(key, json!(fields));
            }
            _ => {
                rest.insert(key, json!(value));
            }
        }
    }
    Ok((page, rest))
}

async fn run(
    kernel: &Kernel,
    actor: &Actor,
    name: &str,
    input: Value,
    headers: &HeaderMap,
) -> Result<Value, Error> {
    let options = Options {
        idempotency_key: idempotency_key(headers),
        preview: false,
        view: View::Full,
        origin: Origin::Api,
    };
    command::execute(kernel, actor, name, input, options).await
}

/// Like [`run`], and say how the output came about.
async fn run_with(
    kernel: &Kernel,
    actor: &Actor,
    name: &str,
    input: Value,
    headers: &HeaderMap,
) -> Result<Outcome, Error> {
    let options = Options {
        idempotency_key: idempotency_key(headers),
        preview: false,
        view: View::Full,
        origin: Origin::Api,
    };
    command::execute_with(kernel, actor, name, input, options).await
}

// ----------------------------------------------------------------- handlers

async fn me(Auth(actor, _permit): Auth) -> ApiResult {
    ok(json!(actor))
}

#[derive(Deserialize)]
struct MetaQuery {
    module: Option<String>,
    /// The language to describe in; else the Accept-Language header.
    locale: Option<String>,
}

async fn meta(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Query(query): Query<MetaQuery>,
    headers: HeaderMap,
) -> ApiResult {
    ok(run(
        &kernel,
        &actor,
        "meta.describe",
        json!({
            "module": query.module,
            "locale": query.locale.or_else(|| headers
                .get(axum::http::header::ACCEPT_LANGUAGE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)),
        }),
        &headers,
    )
    .await?)
}

#[derive(Deserialize)]
struct CommandQuery {
    #[serde(default)]
    preview: bool,
    /// `header`: a command that returns a document returns its header and
    /// summary only, without body, postings and links.
    #[serde(default)]
    view: View,
    /// `csv` or `xlsx`: return the rows of the result as a file; the same
    /// as `format` in the body.
    format: Option<String>,
}

async fn run_command(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path(name): Path<String>,
    Query(query): Query<CommandQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let limit = kernel.registry().command(&name)?.meta.max_input_bytes;
    if body.len() > limit {
        // As the route's own limit answers a body larger than any
        // command takes.
        let error = Error::validation(format!(
            "the request is {} bytes; {name} takes at most {limit}",
            body.len()
        ));
        return Ok((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": error.to_json() })),
        )
            .into_response());
    }
    let options = Options {
        idempotency_key: idempotency_key(&headers),
        preview: query.preview,
        view: query.view,
        origin: Origin::Api,
    };
    let mut input = parse_body(&body)?;
    if let (Some(format), Some(object)) = (&query.format, input.as_object_mut()) {
        object.entry("format").or_insert(json!(format));
    }
    let meta = &kernel.registry().command(&name)?.meta;
    let format = tabular::take_format(meta, &mut input)?;
    if format.is_some() && query.preview {
        return Err(Error::field("format", "a preview is not returned as a file").into());
    }
    let outcome = command::execute_with(&kernel, &actor, &name, input, options).await?;
    if let Some(format) = format {
        return file(tabular::render(meta, &outcome.output, format)?);
    }
    let found = outcome.existing;
    let mut output = outcome.output;
    if query.view == View::Header
        && let Some(document) = output.as_object_mut()
        && document.contains_key("doc_type")
    {
        for left_out in ["body", "postings", "links"] {
            document.remove(left_out);
        }
    }
    if query.preview {
        ok(json!({ "preview": true, "result": output }))
    } else if erpcraft_kernel::approval::is_pending(&output) {
        // The command did not run: it waits for approval.
        Ok((StatusCode::ACCEPTED, Json(output)).into_response())
    } else if found {
        Ok(existing(Json(output).into_response()))
    } else {
        ok(output)
    }
}

async fn entity_list(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path(entity): Path<String>,
    Query(mut query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
) -> ApiResult {
    let format = take_query_format(&mut query)?;
    let (mut input, filters) = paging(query)?;
    input.insert("entity".into(), json!(entity));
    input.insert("filters".into(), Value::Object(filters));
    list_answer(
        &kernel,
        "entity.list",
        run(
            &kernel,
            &actor,
            "entity.list",
            Value::Object(input),
            &headers,
        )
        .await?,
        format,
    )
}

/// Take `format` out of a list's query string.
fn take_query_format(query: &mut Vec<(String, String)>) -> Result<Option<Format>, Error> {
    let Some(at) = query.iter().position(|(key, _)| key == "format") else {
        return Ok(None);
    };
    let (_, value) = query.remove(at);
    Format::parse(&json!(value)).map(Some)
}

/// A list's rows as JSON, or as a file in the format asked for.
fn list_answer(kernel: &Kernel, command: &str, output: Value, format: Option<Format>) -> ApiResult {
    match format {
        None => ok(output),
        Some(format) => file(tabular::render(
            &kernel.registry().command(command)?.meta,
            &output,
            format,
        )?),
    }
}

/// A report written as a file, to download.
fn file(rendered: tabular::Rendered) -> ApiResult {
    use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
    Ok((
        [
            (CONTENT_TYPE, rendered.content_type.to_owned()),
            (
                CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", rendered.filename),
            ),
        ],
        rendered.bytes,
    )
        .into_response())
}

async fn entity_create(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path(entity): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut data = parse_body(&body)?;
    // The key the record is to be known by belongs to the create, not to
    // the record's fields.
    let key = data
        .as_object_mut()
        .and_then(|fields| fields.remove("$external_key"));
    let mut input = json!({ "entity": entity, "data": data });
    if let Some(key) = key {
        input["$external_key"] = key;
    }
    created(run_with(&kernel, &actor, "entity.create", input, &headers).await?)
}

async fn entity_get(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path((entity, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    ok(run(
        &kernel,
        &actor,
        "entity.get",
        json!({ "entity": entity, "id": id }),
        &headers,
    )
    .await?)
}

async fn entity_update(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path((entity, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    // A record sent back as it was read carries its version token.
    let mut data = parse_object(&body)?;
    let version = data.remove("_version");
    let input = json!({ "entity": entity, "id": id, "data": data, "version": version });
    ok(run(&kernel, &actor, "entity.update", input, &headers).await?)
}

#[derive(Deserialize)]
struct VersionQuery {
    version: Option<String>,
}

async fn entity_delete(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path((entity, id)): Path<(String, String)>,
    Query(query): Query<VersionQuery>,
    headers: HeaderMap,
) -> ApiResult {
    let input = json!({ "entity": entity, "id": id, "version": query.version });
    ok(run(&kernel, &actor, "entity.delete", input, &headers).await?)
}

async fn document_list(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path(doc_type): Path<String>,
    Query(mut query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
) -> ApiResult {
    let format = take_query_format(&mut query)?;
    let (mut input, filters) = paging(query)?;
    // `summary.vendor_id=...` filters by a field of the type's summary.
    // `custom.priority=high` by a custom field of the header.
    let mut summary = Map::new();
    let mut custom = Map::new();
    for (key, value) in filters {
        if let Some(field) = key.strip_prefix("summary.") {
            summary.insert(field.to_owned(), value);
        } else if let Some(field) = key.strip_prefix("custom.") {
            custom.insert(field.to_owned(), value);
        } else {
            input.insert(key, value);
        }
    }
    input.insert("summary".into(), Value::Object(summary));
    input.insert("custom".into(), Value::Object(custom));
    input.insert("doc_type".into(), json!(doc_type));
    list_answer(
        &kernel,
        "document.list",
        run(
            &kernel,
            &actor,
            "document.list",
            Value::Object(input),
            &headers,
        )
        .await?,
        format,
    )
}

async fn document_create(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path(doc_type): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut input = parse_object(&body)?;
    input.insert("doc_type".into(), json!(doc_type));
    created(
        run_with(
            &kernel,
            &actor,
            "document.create",
            Value::Object(input),
            &headers,
        )
        .await?,
    )
}

async fn document_get(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path((doc_type, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    ok(run(
        &kernel,
        &actor,
        "document.get",
        json!({ "doc_type": doc_type, "id": id }),
        &headers,
    )
    .await?)
}

async fn document_update(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path((doc_type, id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut input = parse_object(&body)?;
    input.insert("doc_type".into(), json!(doc_type));
    input.insert("id".into(), json!(id));
    ok(run(
        &kernel,
        &actor,
        "document.update",
        Value::Object(input),
        &headers,
    )
    .await?)
}

async fn document_delete(
    State(kernel): State<Kernel>,
    Auth(actor, _permit): Auth,
    Path((doc_type, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    ok(run(
        &kernel,
        &actor,
        "document.delete",
        json!({ "doc_type": doc_type, "id": id }),
        &headers,
    )
    .await?)
}

// -------------------------------------------------------------------- batch

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchRequest {
    items: Vec<command::BatchItem>,
    #[serde(default)]
    stop_on_error: bool,
}

/// Run commands one after the other, each in its own transaction, and
/// answer 200 with what became of each, in order. The request counts as
/// one request per item against the caller's rate. With an
/// `Idempotency-Key` header, an item without a key of its own has the key
/// `<key>#<index>`, so the same batch sent again runs nothing twice.
async fn run_batch(
    State(kernel): State<Kernel>,
    Signed(actor): Signed,
    Address(address): Address,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Response> {
    let request: BatchRequest = serde_json::from_slice(&body).map_err(|e| {
        ApiError(Error::validation(format!("the batch is not readable: {e}"))).into_response()
    })?;
    if request.items.len() > command::MAX_BATCH_ITEMS {
        let error = Error::field(
            "items",
            format!(
                "holds {} items; a batch holds at most {}",
                request.items.len(),
                command::MAX_BATCH_ITEMS
            ),
        );
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": error.to_json() })),
        )
            .into_response());
    }
    let cost = u32::try_from(request.items.len())
        .unwrap_or(u32::MAX)
        .max(1);
    let _permit = admit(&kernel, &actor, address, cost).await?;
    let options = command::BatchOptions {
        stop_on_error: request.stop_on_error,
        idempotency_key: idempotency_key(&headers),
    };
    let results = command::execute_batch(&kernel, &actor, request.items, options)
        .await
        .map_err(|e| ApiError(e).into_response())?;
    let (mut succeeded, mut failed, mut skipped) = (0, 0, 0);
    let items: Vec<Value> = results
        .into_iter()
        .map(|item| match item.result {
            None => {
                skipped += 1;
                json!({ "index": item.index, "ok": false, "skipped": true })
            }
            Some(Ok(outcome)) => {
                succeeded += 1;
                let status = if outcome.pending_approval {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::OK
                };
                json!({
                    "index": item.index,
                    "ok": true,
                    "status": status.as_u16(),
                    "output": outcome.output,
                    "existing": outcome.existing,
                    "replayed": outcome.replayed,
                    "pending_approval": outcome.pending_approval,
                })
            }
            Some(Err(error)) => {
                failed += 1;
                if let Error::Internal(detail) = &error {
                    tracing::error!(%detail, index = item.index, "internal error in a batch");
                }
                json!({
                    "index": item.index,
                    "ok": false,
                    "status": status_of(&error).as_u16(),
                    "error": error.to_json(),
                })
            }
        })
        .collect();
    Ok(Json(json!({
        "items": items,
        "succeeded": succeeded,
        "failed": failed,
        "skipped": skipped,
    }))
    .into_response())
}
