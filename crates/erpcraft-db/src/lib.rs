//! Postgres pool and module-scoped migrations.

use erpcraft_core::{Error, Result};
use sqlx::Connection;
use sqlx::postgres::PgPoolOptions;

pub use sqlx::{PgConnection, PgPool};

/// Arbitrary constant; serializes migration runs across server instances.
const MIGRATION_LOCK: i64 = 0x6572_7063_7261_6674;

pub async fn connect(url: &str) -> Result<PgPool> {
    Ok(PgPoolOptions::new()
        .max_connections(16)
        .connect(url)
        .await?)
}

/// One SQL script. Versions are per module and applied in ascending order.
///
/// A script that needs another module's migration says so in its leading
/// comment, one line per migration it needs:
///
/// ```sql
/// -- erpcraft:requires kernel 34
/// ```
///
/// Until that module's migration of at least that version has run, the
/// script and the rest of its module's migrations wait: they run at the
/// end of the same migration run, once the other module has caught up. A
/// database whose modules are ahead of its kernel gets its migrations in
/// an order that works, without the scripts knowing about it.
#[derive(Debug, Clone)]
pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// How a migration's leading comment names a migration it needs.
const REQUIRES: &str = "-- erpcraft:requires ";

impl Migration {
    /// The migrations of other modules this one needs, as (module, least
    /// version), from the `-- erpcraft:requires <module> <version>` lines
    /// of its leading comment.
    pub fn requires(&self) -> Result<Vec<(String, i32)>> {
        let mut needs = vec![];
        for line in self.sql.lines().map(str::trim) {
            if line.is_empty() {
                continue;
            }
            if !line.starts_with("--") {
                break;
            }
            let Some(rest) = line.strip_prefix(REQUIRES) else {
                continue;
            };
            let mut words = rest.split_whitespace();
            match (
                words.next(),
                words.next().and_then(|v| v.parse::<i32>().ok()),
                words.next(),
            ) {
                (Some(module), Some(version), None) if version > 0 => {
                    needs.push((module.to_owned(), version));
                }
                _ => {
                    return Err(Error::Internal(format!(
                        "migration {} ({}): '{line}' is not '{REQUIRES}<module> <version>'",
                        self.version, self.name
                    )));
                }
            }
        }
        Ok(needs)
    }
}

/// The migrations one module owns.
#[derive(Debug, Clone)]
pub struct MigrationSet {
    pub module: String,
    pub migrations: Vec<Migration>,
}

/// Apply every migration not yet recorded. Sets run in the order given, so a
/// module may reference tables of the modules registered before it. Returns
/// the number of migrations applied.
pub async fn migrate(pool: &PgPool, sets: &[MigrationSet]) -> Result<usize> {
    let mut conn = pool.acquire().await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_LOCK)
        .execute(&mut *conn)
        .await?;
    let result = run(&mut conn, sets).await;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK)
        .execute(&mut *conn)
        .await?;
    result
}

/// A migration as the database records it, or as the binary knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub module: String,
    pub version: i32,
    pub name: String,
}

/// Where the database stands against the binary's migrations.
#[derive(Debug, Clone, Default)]
pub struct Status {
    /// Known to the binary and not applied yet: applied by the next start
    /// (or `--migrate-only`).
    pub pending: Vec<Recorded>,
    /// Applied to the database and not known to the binary: the database
    /// was migrated by a newer binary (or one with other modules). Running
    /// against it is refused.
    pub unknown: Vec<Recorded>,
    /// Applied under a module and version the binary knows, but recorded
    /// with another name (as the database has it, and the binary's name):
    /// a migration renumbered or replaced, whose script in this binary
    /// never ran. Running against it is refused until a person looks.
    pub renamed: Vec<(Recorded, String)>,
    /// Applied and known.
    pub applied: usize,
}

impl Status {
    pub fn is_current(&self) -> bool {
        self.pending.is_empty() && self.unknown.is_empty() && self.renamed.is_empty()
    }
}

/// Compare the migrations the database records with `sets`, changing
/// nothing. A database never migrated has every migration pending.
pub async fn status(pool: &PgPool, sets: &[MigrationSet]) -> Result<Status> {
    let mut conn = pool.acquire().await?;
    status_on(&mut conn, sets).await
}

async fn status_on(conn: &mut PgConnection, sets: &[MigrationSet]) -> Result<Status> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('erpcraft_migration') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    let recorded: Vec<(String, i32, String)> = if exists {
        sqlx::query_as(
            "SELECT module, version, name FROM erpcraft_migration ORDER BY module, version",
        )
        .fetch_all(&mut *conn)
        .await?
    } else {
        vec![]
    };
    let known = |module: &str, version: i32| {
        sets.iter()
            .filter(|s| s.module == module)
            .flat_map(|s| s.migrations.iter())
            .find(|m| m.version == version)
            .map(|m| m.name)
    };
    let mut status = Status::default();
    for (module, version, name) in &recorded {
        if let Some(ours) = known(module, *version) {
            if ours == name {
                status.applied += 1;
            } else {
                status.renamed.push((
                    Recorded {
                        module: module.clone(),
                        version: *version,
                        name: name.clone(),
                    },
                    ours.to_owned(),
                ));
            }
        } else {
            status.unknown.push(Recorded {
                module: module.clone(),
                version: *version,
                name: name.clone(),
            });
        }
    }
    for set in sets {
        let mut migrations = set.migrations.clone();
        migrations.sort_by_key(|m| m.version);
        for m in migrations {
            if !recorded
                .iter()
                .any(|(module, version, _)| *module == set.module && *version == m.version)
            {
                status.pending.push(Recorded {
                    module: set.module.clone(),
                    version: m.version,
                    name: m.name.to_owned(),
                });
            }
        }
    }
    Ok(status)
}

/// The refusal for a database that has migrations this binary does not know.
pub fn downgrade_error(unknown: &[Recorded]) -> Error {
    let listed: Vec<String> = unknown
        .iter()
        .take(10)
        .map(|r| format!("{} {} ({})", r.module, r.version, r.name))
        .collect();
    Error::state(format!(
        "the database has {} migration(s) this binary does not know: {}{}. It was migrated by a \
         newer erpcraft (or one with other modules); run that version, or restore a backup \
         taken before the upgrade. Running an older binary against it is refused.",
        unknown.len(),
        listed.join(", "),
        if unknown.len() > 10 { ", ..." } else { "" }
    ))
}

/// The refusal for a database whose migrations are recorded under other
/// names than the binary's for the same module and version.
pub fn renamed_error(renamed: &[(Recorded, String)]) -> Error {
    let listed: Vec<String> = renamed
        .iter()
        .take(10)
        .map(|(r, ours)| {
            format!(
                "{} {} is {} here, {} in the database",
                r.module, r.version, ours, r.name
            )
        })
        .collect();
    Error::state(format!(
        "the database records {} migration(s) under another name than this binary's: {}{}. \
         The binary's migration of that number never ran there: it was renumbered or replaced \
         on another branch. Find out which schema the database has before running against it.",
        renamed.len(),
        listed.join(", "),
        if renamed.len() > 10 { ", ..." } else { "" }
    ))
}

async fn run(conn: &mut PgConnection, sets: &[MigrationSet]) -> Result<usize> {
    // Never apply anything to a database a newer binary has migrated, or
    // one whose migrations are not this binary's.
    let status = status_on(conn, sets).await?;
    if !status.unknown.is_empty() {
        return Err(downgrade_error(&status.unknown));
    }
    if !status.renamed.is_empty() {
        return Err(renamed_error(&status.renamed));
    }
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS erpcraft_migration (
            module text NOT NULL,
            version integer NOT NULL,
            name text NOT NULL,
            applied_at timestamptz NOT NULL DEFAULT now(),
            PRIMARY KEY (module, version)
        )",
    )
    .execute(&mut *conn)
    .await?;

    // Every module a migration needs must be one the binary has.
    for set in sets {
        for migration in &set.migrations {
            for (module, _) in migration.requires()? {
                if module == set.module || !sets.iter().any(|s| s.module == module) {
                    return Err(Error::Internal(format!(
                        "migration {} {} ({}) requires the module '{module}', which is {}",
                        set.module,
                        migration.version,
                        migration.name,
                        if module == set.module {
                            "its own"
                        } else {
                            "not registered"
                        }
                    )));
                }
            }
        }
    }

    let mut applied = 0;
    // The sets whose next migration needs one that has not run yet, with
    // the migrations they have left. They run after the others.
    let mut waiting: Vec<(&MigrationSet, Vec<Migration>)> = vec![];
    for set in sets {
        let mut migrations = set.migrations.clone();
        migrations.sort_by_key(|m| m.version);
        let left = apply_set(conn, &set.module, migrations, &mut applied).await?;
        if !left.is_empty() {
            waiting.push((set, left));
        }
    }
    while !waiting.is_empty() {
        let mut progressed = false;
        let mut still = vec![];
        for (set, left) in waiting {
            let before = left.len();
            let left = apply_set(conn, &set.module, left, &mut applied).await?;
            progressed |= left.len() < before;
            if !left.is_empty() {
                still.push((set, left));
            }
        }
        waiting = still;
        if !progressed {
            break;
        }
    }
    // What still waits needs a migration this run was not given (a run
    // over some modules' older versions): it stays pending for the next.
    for (set, left) in &waiting {
        let first = &left[0];
        tracing::warn!(
            module = %set.module,
            version = first.version,
            name = first.name,
            "migration waits for a migration of another module that has not run"
        );
    }
    Ok(applied)
}

/// Apply a module's migrations in order, those not recorded yet, until one
/// needs another module's migration that has not run. Returns the
/// migrations left from that one on.
async fn apply_set(
    conn: &mut PgConnection,
    module: &str,
    migrations: Vec<Migration>,
    applied: &mut usize,
) -> Result<Vec<Migration>> {
    for (at, migration) in migrations.iter().enumerate() {
        let done: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM erpcraft_migration WHERE module = $1 AND version = $2)",
        )
        .bind(module)
        .bind(migration.version)
        .fetch_one(&mut *conn)
        .await?;
        if done {
            continue;
        }
        for (needed, version) in migration.requires()? {
            let ready: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM erpcraft_migration
                                WHERE module = $1 AND version >= $2)",
            )
            .bind(&needed)
            .bind(version)
            .fetch_one(&mut *conn)
            .await?;
            if !ready {
                return Ok(migrations[at..].to_vec());
            }
        }
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(migration.sql).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO erpcraft_migration (module, version, name) VALUES ($1, $2, $3)")
            .bind(module)
            .bind(migration.version)
            .bind(migration.name)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        tracing::info!(
            module,
            version = migration.version,
            name = migration.name,
            "applied migration"
        );
        *applied += 1;
    }
    Ok(vec![])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migration(sql: &'static str) -> Migration {
        Migration {
            version: 3,
            name: "views",
            sql,
        }
    }

    #[test]
    fn a_migration_names_what_it_requires_in_its_leading_comment() {
        let m = migration(
            "-- Views.\n--\n-- erpcraft:requires kernel 34\n-- erpcraft:requires gl 2\n\nCREATE VIEW v AS SELECT 1;\n-- erpcraft:requires late 9\n",
        );
        assert_eq!(
            m.requires().unwrap(),
            vec![("kernel".to_owned(), 34), ("gl".to_owned(), 2)]
        );
        assert!(
            migration("CREATE TABLE t ();")
                .requires()
                .unwrap()
                .is_empty()
        );
        assert!(migration("-- erpcraft:requires kernel").requires().is_err());
        assert!(
            migration("-- erpcraft:requires kernel x")
                .requires()
                .is_err()
        );
        assert!(
            migration("-- erpcraft:requires kernel 3 4")
                .requires()
                .is_err()
        );
    }
}
