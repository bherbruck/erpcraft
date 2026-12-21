//! Secrets kept encrypted: passwords, signing keys, private keys and
//! addresses that are themselves credentials.
//!
//! Envelope encryption with AES-256-GCM. A master key, from the
//! environment, wraps one data key per company (and one for the
//! installation, for rows of no company); the data keys, wrapped, are in
//! `secret_key`. A value is sealed under its company's newest data key, and
//! the stored form names that key's version: `ec1:<version>:<base64>`.
//! The additional authenticated data binds a ciphertext to its table,
//! column, row and company, so a value copied to another row or column
//! does not open.
//!
//! ```text
//! ERPCRAFT_MASTER_KEY           the master key: 32 bytes, base64. Required
//!                               in production.
//! ERPCRAFT_MASTER_KEY_PREVIOUS  earlier master keys, separated by commas,
//!                               only for opening data keys they wrapped
//!                               until `erpcraft rotate-master-key` has
//!                               rewrapped them. `development` names the
//!                               development key.
//! ERPCRAFT_MODE                 production or development. Unset: a
//!                               release build is production, a debug
//!                               build development.
//! ```
//!
//! In development without a master key, a fixed key known to everyone is
//! used, with a warning: it protects nothing. Production refuses to start
//! without a master key or with the development key as the current one,
//! never seals with the development key, and never opens a data key the
//! development key wraps: at startup ([`Secrets::check`]) such data keys,
//! left from a time the installation ran in development, are rewrapped
//! with the real master key, and the rewrap is logged.
//!
//! Before `erpcraft rotate-master-key` is run, every server must already
//! run with the new master key as current (and the old one in
//! [`MASTER_KEY_PREVIOUS`]): a server still on the old key may make a new
//! data key under it while the rotation runs. The rotation counts what is
//! left after it commits, rewraps those in a second pass, and says the old
//! key can be removed only when none is left.
//!
//! A module stores the sealed text in a column of its own and opens it
//! when it needs the value:
//!
//! ```ignore
//! let context = SecretContext::new(Some(company), "smtp_secret", "password_sealed", company);
//! let stored = ctx.kernel.secrets().seal(&context, &Secret::new(password)).await?;
//! // ... later
//! let password = kernel.secrets().open(&context, &stored).await?;
//! smtp.login(password.expose());
//! ```
//!
//! Columns that held plain text before are listed by their module
//! ([`crate::Module::secret_columns`]); [`crate::Kernel::migrate`] seals
//! what they still hold right after the SQL migrations.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use erpcraft_core::{Error, Result, Uuid, new_id};
use erpcraft_db::PgPool;
use sha2::{Digest, Sha256};
use sqlx::Connection;

/// The environment variable holding the master key.
pub const MASTER_KEY: &str = "ERPCRAFT_MASTER_KEY";
/// The environment variable holding earlier master keys.
pub const MASTER_KEY_PREVIOUS: &str = "ERPCRAFT_MASTER_KEY_PREVIOUS";
/// The environment variable that says whether this is production.
pub const MODE: &str = "ERPCRAFT_MODE";
/// How [`MASTER_KEY_PREVIOUS`] names the development key.
const DEVELOPMENT: &str = "development";
/// The prefix of the stored form.
const PREFIX: &str = "ec1";

/// A secret in memory. Its `Debug` says only that it is one; it has no
/// `Display` or `Serialize`; its bytes are overwritten when dropped. Use
/// [`Secret::expose`] where the value is actually needed.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Secret(value.into())
    }

    /// The value, for sending it where it goes. Never log or return it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.iter_mut().for_each(|b| *b = 0);
        std::hint::black_box(&bytes);
    }
}

/// What a sealed value belongs to: the company whose data key seals it
/// (`None`: the installation's), and the table, column and row it is
/// stored in. Opening takes the same context as sealing. Choose a company
/// that never changes for the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretContext {
    pub company: Option<Uuid>,
    pub table: &'static str,
    pub column: &'static str,
    pub row: String,
}

impl SecretContext {
    pub fn new(
        company: Option<Uuid>,
        table: &'static str,
        column: &'static str,
        row: impl ToString,
    ) -> Self {
        SecretContext {
            company,
            table,
            column,
            row: row.to_string(),
        }
    }

    fn aad(&self) -> Vec<u8> {
        let company = self.company.map(|c| c.to_string());
        format!(
            "erpcraft secret v1\n{}\n{}\n{}\n{}",
            self.table,
            self.column,
            self.row,
            company.as_deref().unwrap_or("-")
        )
        .into_bytes()
    }
}

/// A column of a module's table whose plain text, from before secrets
/// were sealed, is sealed at startup. The module's migration renamed the
/// old column to `legacy` (nullable) and added `sealed`. `row` and
/// `company` are SQL expressions over the table's own columns (or a
/// subquery) giving the row as text and the company as a uuid, the same
/// the module's code passes in its [`SecretContext`]; the context's column
/// is `sealed`.
#[derive(Debug, Clone)]
pub struct SecretColumn {
    pub table: &'static str,
    pub legacy: &'static str,
    pub sealed: &'static str,
    pub row: &'static str,
    pub company: &'static str,
}

struct MasterKey {
    id: String,
    key: LessSafeKey,
}

impl MasterKey {
    fn new(bytes: &[u8; 32], id: String) -> Result<Self> {
        let unbound =
            UnboundKey::new(&AES_256_GCM, bytes).map_err(|_| Error::internal("bad key"))?;
        Ok(MasterKey {
            id,
            key: LessSafeKey::new(unbound),
        })
    }

    fn from_base64(text: &str) -> Result<Self> {
        let text = text.trim();
        if text == DEVELOPMENT {
            return Self::development();
        }
        let bytes = STANDARD
            .decode(text)
            .or_else(|_| URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')))
            .map_err(|_| Error::internal("a master key is not base64"))?;
        let bytes: [u8; 32] = bytes.try_into().map_err(|_| {
            Error::internal("a master key must be 32 bytes (44 characters of base64)")
        })?;
        let digest = Sha256::new()
            .chain_update(b"erpcraft master key id\n")
            .chain_update(bytes)
            .finalize();
        let id: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        Self::new(&bytes, format!("k-{id}"))
    }

    /// The development key: derived from a public phrase, so it protects
    /// nothing. Only for development and tests.
    fn development() -> Result<Self> {
        let bytes: [u8; 32] =
            Sha256::digest(b"erpcraft development master key: public, never for production").into();
        Self::new(&bytes, DEVELOPMENT.to_owned())
    }
}

/// The master key and the earlier ones that may still open data keys.
pub struct MasterKeys {
    current: MasterKey,
    previous: Vec<MasterKey>,
    /// Production: the development key is never current and never opens
    /// a data key (see [`Secrets::check`]).
    production: bool,
}

impl fmt::Debug for MasterKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MasterKeys")
            .field("current", &self.current.id)
            .field(
                "previous",
                &self.previous.iter().map(|k| &k.id).collect::<Vec<_>>(),
            )
            .field("production", &self.production)
            .finish()
    }
}

impl MasterKeys {
    /// From the environment (see the module's documentation). Production
    /// without `ERPCRAFT_MASTER_KEY` is refused.
    pub fn from_env() -> Result<Self> {
        let production = match std::env::var(MODE).ok().as_deref().map(str::trim) {
            None | Some("") => !cfg!(debug_assertions),
            Some("production") => true,
            Some("development") => false,
            Some(other) => {
                return Err(Error::internal(format!(
                    "{MODE} is '{other}': it must be production or development"
                )));
            }
        };
        let previous = std::env::var(MASTER_KEY_PREVIOUS).unwrap_or_default();
        Self::parse(
            std::env::var(MASTER_KEY).ok().as_deref(),
            &previous,
            production,
        )
    }

    /// From the master key's text and the earlier keys', comma-separated.
    pub fn parse(current: Option<&str>, previous: &str, production: bool) -> Result<Self> {
        let current = match current.map(str::trim).filter(|t| !t.is_empty()) {
            Some(DEVELOPMENT) if production => {
                return Err(Error::internal(format!(
                    "{MASTER_KEY} is the development key, which production refuses"
                )));
            }
            Some(text) => MasterKey::from_base64(text)?,
            None if production => {
                return Err(Error::internal(format!(
                    "{MASTER_KEY} is not set: production needs a master key to keep secrets \
                     encrypted (32 random bytes, base64: openssl rand -base64 32). Set \
                     {MODE}=development to run without one"
                )));
            }
            None => {
                tracing::warn!(
                    "{MASTER_KEY} is not set: secrets are sealed with the development key, \
                     which protects nothing"
                );
                MasterKey::development()?
            }
        };
        let mut keys = MasterKeys {
            current,
            previous: vec![],
            production,
        };
        for text in previous.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            let key = MasterKey::from_base64(text)?;
            if key.id != keys.current.id && !keys.previous.iter().any(|k| k.id == key.id) {
                keys.previous.push(key);
            }
        }
        Ok(keys)
    }

    /// The development key alone, in development mode: for tests.
    pub fn development() -> Self {
        MasterKeys {
            current: MasterKey::development().expect("the development key is valid"),
            previous: vec![],
            production: false,
        }
    }

    /// Whether these keys were given for production.
    pub fn production(&self) -> bool {
        self.production
    }

    /// The id the current master key is recorded under: `development`, or
    /// `k-` and a digest of the key (never the key).
    pub fn current_id(&self) -> &str {
        &self.current.id
    }

    fn by_id(&self, id: &str) -> Option<&MasterKey> {
        // Production never opens with the development key, even when
        // ERPCRAFT_MASTER_KEY_PREVIOUS names it: only the startup rewrap
        // does (see Secrets::check).
        if self.production && id == DEVELOPMENT {
            return None;
        }
        std::iter::once(&self.current)
            .chain(&self.previous)
            .find(|k| k.id == id)
    }
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| Error::internal("no randomness"))?;
    Ok(bytes)
}

/// AES-256-GCM: nonce, then ciphertext and tag.
fn encrypt(key: &LessSafeKey, aad: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
    let nonce = random::<NONCE_LEN>()?;
    let mut body = plain.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(aad),
        &mut body,
    )
    .map_err(|_| Error::internal("a secret could not be sealed"))?;
    let mut out = nonce.to_vec();
    out.append(&mut body);
    Ok(out)
}

fn decrypt(key: &LessSafeKey, aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < NONCE_LEN {
        return None;
    }
    let (nonce, body) = sealed.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    let mut body = body.to_vec();
    let plain = key.open_in_place(nonce, Aad::from(aad), &mut body).ok()?;
    Some(plain.to_vec())
}

fn data_key_aad(company: Option<Uuid>, version: i32) -> Vec<u8> {
    let company = company.map(|c| c.to_string());
    format!(
        "erpcraft data key v1\n{}\n{version}",
        company.as_deref().unwrap_or("-")
    )
    .into_bytes()
}

/// A data key as `secret_key` holds it.
#[derive(sqlx::FromRow)]
struct Wrapped {
    id: Uuid,
    company_id: Option<Uuid>,
    version: i32,
    master_key_id: String,
    wrapped: Vec<u8>,
}

/// A data key, opened.
type DataKey = Arc<LessSafeKey>;

/// What [`Secrets::rotate_master`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Rotation {
    /// Data keys now wrapped by the current master key that were not.
    pub rewrapped: usize,
    /// Data keys that already were.
    pub unchanged: usize,
    /// Data keys made under another master key while the first pass ran
    /// (a server still running with the old key as current), rewrapped in
    /// a second pass. Included in `rewrapped`.
    pub stragglers: usize,
    /// Data keys still not wrapped by the current master key after both
    /// passes. The earlier master keys can be removed only when this is 0.
    pub remaining: usize,
}

/// The installation's secret store: on the kernel as
/// [`crate::Kernel::secrets`].
pub struct Secrets {
    pool: PgPool,
    keys: MasterKeys,
    columns: Vec<SecretColumn>,
    /// Data keys opened, by company and version.
    opened: Mutex<HashMap<(Option<Uuid>, i32), DataKey>>,
    /// The version new values of a company are sealed with.
    newest: Mutex<HashMap<Option<Uuid>, i32>>,
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secrets")
            .field("keys", &self.keys)
            .finish_non_exhaustive()
    }
}

impl Secrets {
    pub(crate) fn new(pool: PgPool, keys: MasterKeys, columns: Vec<SecretColumn>) -> Self {
        Secrets {
            pool,
            keys,
            columns,
            opened: Mutex::default(),
            newest: Mutex::default(),
        }
    }

    /// The master keys this server holds.
    pub fn master_keys(&self) -> &MasterKeys {
        &self.keys
    }

    /// Seal `value` for storing in the place `context` names. Returns the
    /// stored form. The company's data key is made, on a connection of its
    /// own, the first time; a caller's transaction may roll back freely.
    pub async fn seal(&self, context: &SecretContext, value: &Secret) -> Result<String> {
        let (version, key) = self.newest_key(context.company).await?;
        let sealed = encrypt(&key, &context.aad(), value.expose().as_bytes())?;
        Ok(format!(
            "{PREFIX}:{version}:{}",
            URL_SAFE_NO_PAD.encode(sealed)
        ))
    }

    /// Open what [`Secrets::seal`] returned for the same context. Refused
    /// when the context differs (another row, column, table or company) or
    /// the text was changed.
    pub async fn open(&self, context: &SecretContext, stored: &str) -> Result<Secret> {
        let refused = || {
            Error::internal(format!(
                "a stored secret of {}.{} could not be opened: it was not sealed for this row, \
                 or was changed",
                context.table, context.column
            ))
        };
        let mut parts = stored.splitn(3, ':');
        let (Some(PREFIX), Some(version), Some(body)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(refused());
        };
        let version: i32 = version.parse().map_err(|_| refused())?;
        let body = URL_SAFE_NO_PAD.decode(body).map_err(|_| refused())?;
        let key = self.key(context.company, version).await?;
        let plain = decrypt(&key, &context.aad(), &body).ok_or_else(refused)?;
        String::from_utf8(plain).map(Secret).map_err(|_| refused())
    }

    /// [`Secrets::open`] for an optional column.
    pub async fn open_optional(
        &self,
        context: &SecretContext,
        stored: Option<&str>,
    ) -> Result<Option<Secret>> {
        match stored {
            Some(stored) => self.open(context, stored).await.map(Some),
            None => Ok(None),
        }
    }

    async fn newest_key(&self, company: Option<Uuid>) -> Result<(i32, Arc<LessSafeKey>)> {
        let known = self.newest.lock().expect("lock").get(&company).copied();
        if let Some(version) = known {
            return Ok((version, self.key(company, version).await?));
        }
        let mut found: Option<i32> = sqlx::query_scalar(
            "SELECT max(version) FROM secret_key WHERE company_id IS NOT DISTINCT FROM $1",
        )
        .bind(company)
        .fetch_one(&self.pool)
        .await?;
        if found.is_none() {
            self.make_key(company, 1).await?;
            found = Some(1);
        }
        let version = found.expect("set above");
        let key = self.key(company, version).await?;
        self.newest.lock().expect("lock").insert(company, version);
        Ok((version, key))
    }

    /// Make a data key, unless another server made it first.
    async fn make_key(&self, company: Option<Uuid>, version: i32) -> Result<()> {
        if self.keys.current.id == DEVELOPMENT {
            if self.keys.production {
                // MasterKeys::parse refuses this; kept as a last guard.
                return Err(Error::internal(
                    "production never seals with the development key",
                ));
            }
            if !cfg!(debug_assertions) {
                tracing::warn!("sealing a secret with the development key");
            }
        }
        let mut plain = random::<32>()?;
        let wrapped = encrypt(
            &self.keys.current.key,
            &data_key_aad(company, version),
            &plain,
        )?;
        plain.iter_mut().for_each(|b| *b = 0);
        sqlx::query(
            "INSERT INTO secret_key (id, company_id, version, master_key_id, wrapped)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT DO NOTHING",
        )
        .bind(new_id())
        .bind(company)
        .bind(version)
        .bind(&self.keys.current.id)
        .bind(wrapped)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn key(&self, company: Option<Uuid>, version: i32) -> Result<Arc<LessSafeKey>> {
        // Taken out of the lock before anything is awaited.
        let cached = self
            .opened
            .lock()
            .expect("lock")
            .get(&(company, version))
            .cloned();
        if let Some(key) = cached {
            return Ok(key);
        }
        let row: Option<Wrapped> = sqlx::query_as(
            "SELECT id, company_id, version, master_key_id, wrapped FROM secret_key
             WHERE company_id IS NOT DISTINCT FROM $1 AND version = $2",
        )
        .bind(company)
        .bind(version)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Err(Error::internal(format!(
                "data key version {version} of {} is missing: a stored secret cannot be opened",
                scope_name(company)
            )));
        };
        let key = Arc::new(self.unwrap(&row)?);
        self.opened
            .lock()
            .expect("lock")
            .insert((company, version), key.clone());
        Ok(key)
    }

    fn unwrap(&self, row: &Wrapped) -> Result<LessSafeKey> {
        if self.keys.production && row.master_key_id == DEVELOPMENT {
            return Err(Error::internal(format!(
                "data key version {} of {} is wrapped by the development key, which production \
                 never opens: restart the server so that it is rewrapped with {MASTER_KEY}, and \
                 run no development server on this database",
                row.version,
                scope_name(row.company_id)
            )));
        }
        let Some(master) = self.keys.by_id(&row.master_key_id) else {
            return Err(Error::internal(format!(
                "data key version {} of {} is wrapped by master key '{}', which this server \
                 does not hold: give it in {MASTER_KEY_PREVIOUS} (and run erpcraft \
                 rotate-master-key)",
                row.version,
                scope_name(row.company_id),
                row.master_key_id
            )));
        };
        let mut plain = decrypt(
            &master.key,
            &data_key_aad(row.company_id, row.version),
            &row.wrapped,
        )
        .ok_or_else(|| {
            Error::internal(format!(
                "data key version {} of {} does not open with master key '{}'",
                row.version,
                scope_name(row.company_id),
                row.master_key_id
            ))
        })?;
        let bytes: [u8; 32] = plain
            .as_slice()
            .try_into()
            .map_err(|_| Error::internal("a data key is not 32 bytes"))?;
        plain.iter_mut().for_each(|b| *b = 0);
        let key = UnboundKey::new(&AES_256_GCM, &bytes)
            .map_err(|_| Error::internal("a data key is not usable"))?;
        Ok(LessSafeKey::new(key))
    }

    /// Check that every data key opens with the master keys held: run at
    /// startup, so a wrong or missing key stops the server instead of the
    /// first delivery. In production, data keys still wrapped by the
    /// development key (from a time the installation ran in development)
    /// are first rewrapped with the current master key, and that is
    /// logged; production never opens a data key with the development key
    /// otherwise.
    pub async fn check(&self) -> Result<()> {
        if self.keys.production {
            let development = MasterKey::development()?;
            let rewrapped = self
                .rewrap_all(Some(DEVELOPMENT), |id| {
                    (id == DEVELOPMENT).then_some(&development)
                })
                .await?
                .0;
            if rewrapped > 0 {
                tracing::warn!(
                    rewrapped,
                    master_key = %self.keys.current.id,
                    "data keys wrapped by the development key were rewrapped with the master \
                     key: secrets stored while in development are now protected by it"
                );
            }
        }
        let rows: Vec<Wrapped> = sqlx::query_as(
            "SELECT id, company_id, version, master_key_id, wrapped FROM secret_key",
        )
        .fetch_all(&self.pool)
        .await?;
        for row in &rows {
            self.unwrap(row)?;
        }
        Ok(())
    }

    /// Rewrap every data key with the current master key, so that the
    /// earlier ones can be dropped from [`MASTER_KEY_PREVIOUS`]. Values are
    /// not touched, and servers still running keep the data keys they had
    /// opened: no downtime. Safe to run again.
    ///
    /// Every server must already run with the new key as current: one
    /// still on the old key can make a data key under it while this runs.
    /// So after the first pass commits, what is not under the current key
    /// is counted and rewrapped in a second pass; [`Rotation::remaining`]
    /// says what is still left (0: the old keys can be removed).
    pub async fn rotate_master(&self) -> Result<Rotation> {
        // Production opens the development key only to rewrap it away.
        let development = MasterKey::development()?;
        let master = |id: &str| match id {
            DEVELOPMENT if self.keys.production => Some(&development),
            id => self.keys.by_id(id),
        };
        let (rewrapped, unchanged) = self.rewrap_all(None, master).await?;
        let mut rotation = Rotation {
            rewrapped,
            unchanged,
            ..Rotation::default()
        };
        if self.not_current().await? > 0 {
            let (stragglers, _) = self.rewrap_all(None, master).await?;
            rotation.stragglers = stragglers;
            rotation.rewrapped += stragglers;
            rotation.remaining = self.not_current().await?;
        }
        Ok(rotation)
    }

    /// How many data keys the current master key does not wrap.
    async fn not_current(&self) -> Result<usize> {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM secret_key WHERE master_key_id <> $1")
                .bind(&self.keys.current.id)
                .fetch_one(&self.pool)
                .await?;
        Ok(count as usize)
    }

    /// Rewrap, in one transaction, the data keys not wrapped by the current
    /// master key (only those wrapped by `only`, when given), opening each
    /// with the key `master` finds for its master key id. Returns how many
    /// were rewrapped and how many already were under the current key.
    async fn rewrap_all<'k>(
        &self,
        only: Option<&str>,
        master: impl Fn(&str) -> Option<&'k MasterKey>,
    ) -> Result<(usize, usize)> {
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin().await?;
        let rows: Vec<Wrapped> = sqlx::query_as(
            "SELECT id, company_id, version, master_key_id, wrapped FROM secret_key
             WHERE $1::text IS NULL OR master_key_id = $1
             ORDER BY id FOR UPDATE",
        )
        .bind(only)
        .fetch_all(&mut *tx)
        .await?;
        let (mut rewrapped, mut unchanged) = (0, 0);
        for row in rows {
            if row.master_key_id == self.keys.current.id {
                unchanged += 1;
                continue;
            }
            let master = master(&row.master_key_id).ok_or_else(|| {
                Error::internal(format!(
                    "data key version {} of {} is wrapped by master key '{}', which this \
                     server does not hold: give it in {MASTER_KEY_PREVIOUS}",
                    row.version,
                    scope_name(row.company_id),
                    row.master_key_id
                ))
            })?;
            let aad = data_key_aad(row.company_id, row.version);
            let mut plain = decrypt(&master.key, &aad, &row.wrapped).ok_or_else(|| {
                Error::internal(format!(
                    "data key version {} of {} does not open with master key '{}'",
                    row.version,
                    scope_name(row.company_id),
                    row.master_key_id
                ))
            })?;
            let wrapped = encrypt(&self.keys.current.key, &aad, &plain);
            plain.iter_mut().for_each(|b| *b = 0);
            sqlx::query(
                "UPDATE secret_key SET master_key_id = $2, wrapped = $3, rewrapped_at = now()
                 WHERE id = $1",
            )
            .bind(row.id)
            .bind(&self.keys.current.id)
            .bind(wrapped?)
            .execute(&mut *tx)
            .await?;
            rewrapped += 1;
        }
        tx.commit().await?;
        Ok((rewrapped, unchanged))
    }

    /// Seal what the modules' secret columns still hold as plain text (see
    /// [`SecretColumn`]). Run by [`crate::Kernel::migrate`] after the SQL
    /// migrations; returns how many values were sealed.
    pub async fn seal_legacy(&self) -> Result<usize> {
        let mut sealed = 0;
        for column in &self.columns {
            let SecretColumn {
                table,
                legacy,
                sealed: target,
                row,
                company,
            } = column;
            loop {
                let rows: Vec<(String, Option<Uuid>, String)> = sqlx::query_as(&format!(
                    "SELECT ({row})::text, ({company})::uuid, {legacy} FROM {table}
                     WHERE {legacy} IS NOT NULL LIMIT 200"
                ))
                .fetch_all(&self.pool)
                .await?;
                if rows.is_empty() {
                    break;
                }
                for (id, company, plain) in rows {
                    let plain = Secret(plain);
                    let context = SecretContext {
                        company,
                        table,
                        column: target,
                        row: id.clone(),
                    };
                    let stored = self.seal(&context, &plain).await?;
                    sqlx::query(&format!(
                        "UPDATE {table} SET {target} = $1, {legacy} = NULL
                         WHERE ({row})::text = $2 AND {legacy} IS NOT NULL"
                    ))
                    .bind(stored)
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
                    sealed += 1;
                }
            }
        }
        if sealed > 0 {
            tracing::info!(sealed, "sealed secrets that were stored as plain text");
        }
        Ok(sealed)
    }
}

fn scope_name(company: Option<Uuid>) -> String {
    match company {
        Some(company) => format!("company {company}"),
        None => "the installation".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_the_value() {
        let secret = Secret::new("hunter2-value");
        assert_eq!(format!("{secret:?}"), "Secret([redacted])");
        assert!(!format!("{:?}", Some(&secret)).contains("hunter2"));
    }

    #[test]
    fn a_value_opens_only_in_its_context() {
        let key = MasterKey::development().unwrap().key;
        let context = SecretContext::new(None, "t", "c", "row-1");
        let sealed = encrypt(&key, &context.aad(), b"value").unwrap();
        assert_eq!(decrypt(&key, &context.aad(), &sealed).unwrap(), b"value");
        let other_row = SecretContext::new(None, "t", "c", "row-2");
        assert!(decrypt(&key, &other_row.aad(), &sealed).is_none());
        let other_column = SecretContext::new(None, "t", "d", "row-1");
        assert!(decrypt(&key, &other_column.aad(), &sealed).is_none());
        let other_company = SecretContext::new(Some(Uuid::nil()), "t", "c", "row-1");
        assert!(decrypt(&key, &other_company.aad(), &sealed).is_none());
        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(decrypt(&key, &context.aad(), &changed).is_none());
    }

    #[test]
    fn production_needs_a_real_master_key() {
        assert!(MasterKeys::parse(None, "", true).is_err());
        assert!(MasterKeys::parse(Some("development"), "", true).is_err());
        assert!(MasterKeys::parse(Some("c2hvcnQ="), "", true).is_err());
        let key = STANDARD.encode([7u8; 32]);
        let keys = MasterKeys::parse(Some(&key), "development", true).unwrap();
        assert!(keys.current_id().starts_with("k-"));
        assert!(!keys.current_id().contains(&key));
        // Production holds the development key only to rewrap at startup.
        assert!(keys.by_id("development").is_none());
        assert!(!MasterKeys::development().production());
        assert_eq!(
            MasterKeys::parse(None, "", false).unwrap().current_id(),
            "development"
        );
        // The id is not the key, and does not show it in Debug.
        assert!(!format!("{keys:?}").contains(&key));
    }
}
