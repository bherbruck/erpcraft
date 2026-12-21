//! Our keys for an AS2 transport and the partner's certificates: made,
//! loaded, rolled over. A private key is returned by nothing.

use chrono::{DateTime, Utc};
use erpcraft_kernel::Kernel;
use erpcraft_kernel::secret::{Secret, SecretContext};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;
use x509_cert::Certificate;

use super::cert;
use super::cms::{self, OwnKey};
use crate::transport::{self, MANAGE};

/// How long a certificate made here is valid: two years.
const DAYS: u32 = 730;

/// Make a key and its certificate off the async threads: RSA key
/// generation takes a while.
async fn make(as2_id: &str) -> Result<cert::Made> {
    let name = as2_id.to_owned();
    tokio::task::spawn_blocking(move || cert::make(&name, DAYS))
        .await
        .map_err(Error::internal)?
        .map_err(|e| Error::internal(e.to_string()))
}

/// Where one of our private keys is sealed.
fn key_context(company: Uuid, key: Uuid) -> SecretContext {
    SecretContext::new(Some(company), "edi_as2_key", "private_key_sealed", key)
}

async fn insert(
    kernel: &Kernel,
    conn: &mut PgConnection,
    transport_id: Uuid,
    company: Uuid,
    made: &cert::Made,
) -> Result<Uuid> {
    let id = new_id();
    let sealed = kernel
        .secrets()
        .seal(
            &key_context(company, id),
            &Secret::new(made.key_pem.clone()),
        )
        .await?;
    sqlx::query(
        "INSERT INTO edi_as2_key (id, transport_id, certificate, private_key_sealed,
             fingerprint, not_after)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(transport_id)
    .bind(&made.certificate_pem)
    .bind(&sealed)
    .bind(cert::fingerprint(&made.certificate))
    .bind(cert::not_after(&made.certificate))
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// Give a transport a key of ours if it has none in use.
pub async fn ensure(
    kernel: &Kernel,
    conn: &mut PgConnection,
    transport_id: Uuid,
    company: Uuid,
    as2_id: Option<&str>,
) -> Result<()> {
    let has: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM edi_as2_key WHERE transport_id = $1 AND retired_at IS NULL)",
    )
    .bind(transport_id)
    .fetch_one(&mut *conn)
    .await?;
    if !has {
        let made = make(as2_id.unwrap_or("erpcraft")).await?;
        insert(kernel, conn, transport_id, company, &made).await?;
    }
    Ok(())
}

/// Our keys in use, the newest first: it signs, every one decrypts.
pub async fn ours(
    kernel: &Kernel,
    conn: &mut PgConnection,
    transport: &transport::Transport,
) -> Result<Vec<OwnKey>> {
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, certificate, private_key_sealed FROM edi_as2_key
         WHERE transport_id = $1 AND retired_at IS NULL
         ORDER BY created_at DESC, id DESC",
    )
    .bind(transport.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut keys = Vec::with_capacity(rows.len());
    for (id, certificate, sealed) in rows {
        let key = kernel
            .secrets()
            .open(&key_context(transport.company_id, id), &sealed)
            .await?;
        keys.push(
            OwnKey::from_pem(&certificate, key.expose())
                .map_err(|e| Error::internal(e.to_string()))?,
        );
    }
    Ok(keys)
}

/// The partner's certificates from their PEM.
pub fn theirs(pem: &str) -> Result<Vec<Certificate>> {
    let all = Certificate::load_pem_chain(pem.trim().as_bytes()).map_err(|_| {
        Error::field(
            "their_certificate",
            "is not one or more certificates in PEM",
        )
    })?;
    for c in &all {
        if c.tbs_certificate().subject_public_key_info().algorithm.oid
            != der::asn1::ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1")
        {
            return Err(Error::field(
                "their_certificate",
                "holds a certificate whose key is not RSA",
            ));
        }
    }
    Ok(all)
}

/// The partner's certificate to encrypt for: the one valid longest.
pub fn encrypt_for(certificates: &[Certificate]) -> Option<&Certificate> {
    certificates.iter().max_by_key(|c| cert::not_after(c))
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct OurCertificate {
    pub id: Uuid,
    /// The certificate in PEM: what to give the partner.
    pub certificate: String,
    /// SHA-256 of the certificate, for checking it over the telephone.
    pub fingerprint: String,
    pub not_after: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    /// The newest: what we sign with and what the partner should encrypt
    /// for.
    pub current: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Certificates {
    pub transport_id: Uuid,
    pub certificates: Vec<OurCertificate>,
}

async fn list(conn: &mut PgConnection, transport_id: Uuid) -> Result<Certificates> {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(Uuid, String, String, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT id, certificate, fingerprint, not_after, created_at FROM edi_as2_key
         WHERE transport_id = $1 AND retired_at IS NULL
         ORDER BY created_at DESC, id DESC",
    )
    .bind(transport_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Certificates {
        transport_id,
        certificates: rows
            .into_iter()
            .enumerate()
            .map(
                |(i, (id, certificate, fingerprint, not_after, created_at))| OurCertificate {
                    id,
                    certificate,
                    fingerprint,
                    not_after,
                    created_at,
                    current: i == 0,
                },
            )
            .collect(),
    })
}

async fn as2_transport(ctx: &mut Ctx<'_>, id: Uuid) -> Result<transport::Transport> {
    let t = transport::load(&mut *ctx.conn, id).await?;
    if t.kind != "as2" {
        return Err(Error::validation(format!(
            "transport {} is {}, not as2",
            t.code, t.kind
        )));
    }
    Ok(t)
}

pub struct CertificateOf;

#[async_trait]
impl Command for CertificateOf {
    type Input = transport::TransportRef;
    type Output = Certificates;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "as2.certificate",
            "Our certificates for an AS2 transport, to give the partner: the current one (we \
             sign with it, and the partner should encrypt for it) and any older one still in \
             use, each in PEM with its SHA-256 fingerprint and when it expires.",
        )
        .permission(MANAGE)
        .label("AS2 certificate")
        .resource("edi_transport")
        .target(true)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: transport::TransportRef) -> Result<Certificates> {
        ctx.actor.require_global(MANAGE)?;
        let t = as2_transport(ctx, input.id).await?;
        list(&mut *ctx.conn, t.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RotateInput {
    /// The AS2 transport.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "edi_transport", "key": "id" }))]
    pub id: Uuid,
    /// A certificate of our own (PEM), such as one from a CA, to use
    /// instead of one made here. Give it with its private_key.
    pub certificate: Option<String>,
    /// The private key of `certificate`, unencrypted PEM (PKCS #8 or
    /// RSA). Never returned.
    #[schemars(extend("writeOnly" = true))]
    pub private_key: Option<String>,
    /// Retire every older key: it no longer decrypts. Do this once the
    /// partner encrypts for the new certificate.
    #[serde(default)]
    pub retire_older: bool,
}

pub struct Rotate;

#[async_trait]
impl Command for Rotate {
    type Input = RotateInput;
    type Output = Certificates;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "as2.rotate",
            "Add a key and certificate for an AS2 transport before the current one expires: \
             made here (RSA 3072, self-signed, two years), or one of your own with its private \
             key. The new one signs from now on; the older ones still decrypt until retired \
             (retire_older), so the partner can change over at its own pace. Returns our \
             certificates, to give the partner.",
        )
        .permission(MANAGE)
        .label("Rotate AS2 certificate")
        .resource("edi_transport")
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RotateInput) -> Result<Certificates> {
        ctx.actor.require_global(MANAGE)?;
        let t = as2_transport(ctx, input.id).await?;
        ctx.touch("edi_transport", t.id);
        let made = match (input.certificate, input.private_key) {
            (Some(certificate), Some(key)) => {
                let own = OwnKey::from_pem(&certificate, &key)
                    .map_err(|e| Error::field("private_key", e.message))?;
                cert::Made {
                    certificate_pem: cms::certificate_to_pem(&own.certificate),
                    key_pem: key,
                    certificate: own.certificate,
                }
            }
            (None, None) => make(t.our_as2_id.as_deref().unwrap_or("erpcraft")).await?,
            _ => {
                return Err(Error::field(
                    "private_key",
                    "give a certificate and its private key together, or neither",
                ));
            }
        };
        if cert::not_after(&made.certificate) <= Utc::now() {
            return Err(Error::field("certificate", "has expired"));
        }
        let new = insert(ctx.kernel, &mut *ctx.conn, t.id, t.company_id, &made).await?;
        if input.retire_older {
            sqlx::query(
                "UPDATE edi_as2_key SET retired_at = now()
                 WHERE transport_id = $1 AND id <> $2 AND retired_at IS NULL",
            )
            .bind(t.id)
            .bind(new)
            .execute(&mut *ctx.conn)
            .await?;
        }
        list(&mut *ctx.conn, t.id).await
    }
}

/// What `edi_transport.test` checks of an AS2 transport.
pub async fn check(
    kernel: &Kernel,
    conn: &mut PgConnection,
    t: &transport::Transport,
) -> Result<()> {
    super::client::check_target(t.as2_url.as_deref().unwrap_or("")).await?;
    let ours = ours(kernel, conn, t).await?;
    let current = ours.first().ok_or_else(|| {
        Error::validation("we have no key for this transport: as2.rotate makes one")
    })?;
    if cert::not_after(&current.certificate) <= Utc::now() {
        return Err(Error::validation(
            "our certificate has expired: as2.rotate makes a new one",
        ));
    }
    let partner = theirs(t.their_certificate.as_deref().unwrap_or(""))?;
    match encrypt_for(&partner) {
        Some(c) if cert::not_after(c) > Utc::now() => Ok(()),
        Some(_) => Err(Error::validation("the partner's certificate has expired")),
        None => Err(Error::validation("the partner's certificate is missing")),
    }
}

/// A certificate that expires soon: ours or a partner's.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Expiring {
    pub transport_id: Uuid,
    pub transport_code: String,
    /// `ours` or `theirs`.
    pub whose: String,
    pub fingerprint: String,
    pub not_after: DateTime<Utc>,
}

/// The certificates of a company's AS2 transports that expire within 30
/// days (or have expired), for `edi.pending`.
pub async fn expiring(conn: &mut PgConnection, company_id: Uuid) -> Result<Vec<Expiring>> {
    let soon = Utc::now() + chrono::Duration::days(30);
    let mut out: Vec<Expiring> = sqlx::query_as::<_, (Uuid, String, String, DateTime<Utc>)>(
        "SELECT t.id, t.code, k.fingerprint, k.not_after FROM edi_as2_key k
         JOIN edi_transport t ON t.id = k.transport_id
         WHERE t.company_id = $1 AND t.active AND k.retired_at IS NULL AND k.not_after < $2
           AND NOT EXISTS (SELECT 1 FROM edi_as2_key n WHERE n.transport_id = t.id
                             AND n.retired_at IS NULL AND n.not_after >= $2)
         ORDER BY k.not_after",
    )
    .bind(company_id)
    .bind(soon)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(
        |(transport_id, transport_code, fingerprint, not_after)| Expiring {
            transport_id,
            transport_code,
            whose: "ours".into(),
            fingerprint,
            not_after,
        },
    )
    .collect();
    let partners: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, code, their_certificate FROM edi_transport
         WHERE company_id = $1 AND kind = 'as2' AND active AND their_certificate IS NOT NULL",
    )
    .bind(company_id)
    .fetch_all(&mut *conn)
    .await?;
    for (transport_id, code, pem) in partners {
        let Ok(certificates) = theirs(&pem) else {
            continue;
        };
        if let Some(c) = encrypt_for(&certificates)
            && cert::not_after(c) < soon
        {
            out.push(Expiring {
                transport_id,
                transport_code: code,
                whose: "theirs".into(),
                fingerprint: cert::fingerprint(c),
                not_after: cert::not_after(c),
            });
        }
    }
    Ok(out)
}
