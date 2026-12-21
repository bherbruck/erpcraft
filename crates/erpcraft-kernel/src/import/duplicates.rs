//! Duplicate suggestions: units of an import that may be a record that
//! exists already, or another unit of the same file.
//!
//! A check that ends looks at the units it found `new` whose command
//! creates a record of an entity, and compares what they would write with
//! the records of that entity the person may read, and with each other:
//!
//! - the name, normalized: case, accents' base letters aside, punctuation,
//!   the order of the words and common legal-form words (`inc`, `ltd`,
//!   `gmbh`, ...) do not count;
//! - a tax identifier (a text field whose name says `tax_id`, `tax_number`,
//!   `vat` or `registration`), letters and digits only;
//! - the domain of an email address, unless it is a mailbox provider's
//!   that many people share;
//! - the code: the same once case, punctuation and leading zeros are left
//!   out, or one character apart for codes of five characters or more.
//!
//! The fields are found by their names, on the entity and among its custom
//! fields, so the same check serves customers, vendors, items or any
//! record type that has them. What it finds is kept with the unit and
//! shown by `import.get`: a suggestion for a person, never merged.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use erpcraft_core::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::read::Sheet;
use super::{JobRow, Mapping, mapping::Unit};
use crate::command::Ctx;
use crate::registry::{EntityMeta, FieldType};
use crate::{Actor, Kernel};

/// What matched, by place in an index, with the reasons.
type Matches = Vec<(usize, Vec<&'static str>)>;

/// The most existing records that share a key with the file's units
/// compared with.
const MAX_EXISTING: i64 = 100_000;
/// The most matches kept for one unit.
const MAX_MATCHES: usize = 10;

/// A unit that may be a duplicate.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DuplicateRow {
    /// The unit, from 0, in the order of the file.
    pub unit: i32,
    /// The lines of the file it was made of.
    pub lines: Vec<i32>,
    pub matches: Vec<DuplicateMatch>,
}

/// What a unit may duplicate.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DuplicateMatch {
    /// `record`: a record that exists; `row`: an earlier unit of the file.
    pub kind: String,
    /// The record, for `record`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<Uuid>,
    /// What the record is known by: its code and name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    /// The earlier unit, for `row`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<i32>,
    /// The lines of the file of the earlier unit, for `row`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<i32>>,
    /// Why: `name`, `tax_id`, `email_domain`, `code`.
    pub reasons: Vec<String>,
}

/// The units the last check of an import found may be duplicates, first
/// units first, as the reader may see them: a record they may not read
/// is left out, and what records are known by is read with their rights.
pub(super) async fn listed(
    ctx: &mut Ctx<'_>,
    job: &JobRow,
    limit: i64,
) -> Result<Vec<DuplicateRow>> {
    let rows: Vec<(i32, Vec<i32>, Value)> = sqlx::query_as(
        "SELECT unit, lines, duplicates FROM import_row
         WHERE job_id = $1 AND duplicates IS NOT NULL ORDER BY unit LIMIT $2",
    )
    .bind(job.id)
    .bind(limit)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let mut rows: Vec<DuplicateRow> = rows
        .into_iter()
        .map(|(unit, lines, matches)| DuplicateRow {
            unit,
            lines,
            matches: serde_json::from_value(matches).unwrap_or_default(),
        })
        .collect();
    let ids: Vec<Uuid> = rows
        .iter()
        .flat_map(|r| r.matches.iter().filter_map(|m| m.record_id))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(rows);
    }
    let registry = ctx.kernel.registry();
    let meta = super::mapping_of(job)
        .ok()
        .and_then(|mapping| mapping.created_resource(registry))
        .and_then(|resource| registry.entity(&resource).ok());
    let (readable, display) = match meta {
        Some(meta) => {
            let readable = crate::entity::readable_ids(ctx, &meta.name, &ids).await?;
            let display = display_of(ctx, meta, &readable).await?;
            (readable, display)
        }
        None => (BTreeSet::new(), HashMap::new()),
    };
    for row in &mut rows {
        row.matches
            .retain(|m| m.record_id.is_none_or(|id| readable.contains(&id)));
        for m in &mut row.matches {
            if let Some(id) = m.record_id {
                m.display = display.get(&id).cloned();
            }
        }
    }
    rows.retain(|r| !r.matches.is_empty());
    Ok(rows)
}

/// Where a field's value is: a field of the entity, or a custom field.
#[derive(Debug, Clone)]
struct Source {
    name: String,
    custom: bool,
    /// The SQL that reads it from the table, as `t`.
    sql: String,
}

/// The fields that tell whether two records are one.
#[derive(Debug, Default)]
struct Roles {
    name: Option<Source>,
    code: Option<Source>,
    tax: Vec<Source>,
    email: Vec<Source>,
}

impl Roles {
    fn is_empty(&self) -> bool {
        self.name.is_none() && self.code.is_none() && self.tax.is_empty() && self.email.is_empty()
    }

    fn all(&self) -> Vec<&Source> {
        self.name
            .iter()
            .chain(self.code.iter())
            .chain(self.tax.iter())
            .chain(self.email.iter())
            .collect()
    }
}

fn is_tax(name: &str) -> bool {
    ["tax_id", "tax_number", "tax_no", "vat", "registration"]
        .iter()
        .any(|word| name.contains(word))
}

fn is_email(name: &str) -> bool {
    name.contains("email")
}

fn is_code(name: &str) -> bool {
    name == "code" || name.ends_with("_code") || name == "sku" || name == "number"
}

/// The fields of an entity, and of its custom fields, that play a role,
/// as far as the actor may read them.
fn roles(ctx: &Ctx<'_>, meta: &EntityMeta, defs: &crate::custom_field::Defs) -> Roles {
    let permission = format!("{}:read", meta.name);
    let mut roles = Roles::default();
    let mut text: Vec<Source> = meta
        .fields
        .iter()
        .filter(|f| matches!(f.ty, FieldType::Text))
        .filter(|f| !ctx.actor.may_withhold(&permission, &f.name))
        .map(|f| Source {
            name: f.name.clone(),
            custom: false,
            sql: format!("t.{}", f.name),
        })
        .collect();
    text.extend(
        defs.shown(&meta.name, None)
            .into_iter()
            .filter(|d| d.kind == crate::custom_field::Kind::Text)
            .filter(|d| crate::custom_field::may_query(ctx.actor, d, &permission))
            .map(|d| Source {
                name: d.name.clone(),
                custom: true,
                sql: d.sql("t"),
            }),
    );
    let find = |pick: &dyn Fn(&str) -> bool| text.iter().find(|s| pick(&s.name)).cloned();
    roles.name = find(&|n| n == "name")
        .or_else(|| find(&|n| n == "legal_name" || n == "trading_name"))
        .or_else(|| find(&|n| n.ends_with("_name")));
    roles.code = find(&|n| n == "code").or_else(|| find(&is_code));
    roles.tax = text.iter().filter(|s| is_tax(&s.name)).cloned().collect();
    roles.email = text.iter().filter(|s| is_email(&s.name)).cloned().collect();
    roles
}

/// A value a unit's input gives a field: under `data` (as `entity.create`
/// takes it) or at the top, a custom field under `custom` of either.
fn value_in(input: &Value, source: &Source) -> Option<String> {
    let places: [&Value; 2] = [&input["data"], input];
    places.into_iter().find_map(|place| {
        let value = if source.custom {
            &place[crate::custom_field::KEY][&source.name]
        } else {
            &place[&source.name]
        };
        value
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

/// Words that say a business's legal form, not who it is.
const LEGAL_FORMS: &[&str] = &[
    "inc",
    "incorporated",
    "corp",
    "corporation",
    "co",
    "company",
    "ltd",
    "limited",
    "llc",
    "llp",
    "lp",
    "plc",
    "gmbh",
    "ag",
    "kg",
    "ohg",
    "ug",
    "sa",
    "sas",
    "sarl",
    "srl",
    "spa",
    "bv",
    "nv",
    "oy",
    "ab",
    "as",
    "aps",
    "pty",
    "pte",
    "kk",
    "the",
    "and",
];

/// A name as it is compared: lowercase words of letters and digits,
/// without legal-form words, sorted. Empty when nothing is left.
pub(crate) fn normalize_name(name: &str) -> String {
    let lower = name.to_lowercase().replace('&', " and ");
    let mut words: Vec<String> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(fold)
        .filter(|w| !LEGAL_FORMS.contains(&w.as_str()))
        .collect();
    words.sort();
    words.dedup();
    words.join(" ")
}

/// Letters with an accent, compared as their base letter.
const FOLDS: &[(&str, char)] = &[
    ("àáâãäå", 'a'),
    ("ç", 'c'),
    ("èéêë", 'e'),
    ("ìíîï", 'i'),
    ("ñ", 'n'),
    ("òóôõöø", 'o'),
    ("ùúûü", 'u'),
    ("ýÿ", 'y'),
];

/// Letters with an accent compared as their base letter.
fn fold(word: &str) -> String {
    word.chars()
        .map(|c| {
            FOLDS
                .iter()
                .find(|(accented, _)| accented.contains(c))
                .map_or(c, |(_, base)| *base)
        })
        .collect()
}

/// The arguments of SQL's `translate` that fold accented letters, of
/// either case, to their lowercase base letter.
fn fold_sql() -> (String, String) {
    let (mut from, mut to) = (String::new(), String::new());
    for (accented, base) in FOLDS {
        for c in accented.chars() {
            for variant in std::iter::once(c).chain(c.to_uppercase()) {
                if !from.contains(variant) {
                    from.push(variant);
                    to.push(*base);
                }
            }
        }
    }
    (from, to)
}

/// SQL for a name as [`normalize_name`] compares it; the legal-form words
/// are `$legal`.
fn name_sql(value: &str, legal: &str) -> String {
    let (from, to) = fold_sql();
    format!(
        "(SELECT string_agg(w, ' ' ORDER BY w COLLATE \"C\")
          FROM (SELECT DISTINCT w FROM regexp_split_to_table(
                    lower(translate(replace({value}, '&', ' and '), '{from}', '{to}')),
                    '[^[:alnum:]]+') AS w
                WHERE w <> '' AND w <> ALL({legal})) s)"
    )
}

/// SQL for letters and digits only, uppercase, as [`alnum`].
fn alnum_sql(value: &str) -> String {
    format!("upper(regexp_replace({value}, '[^A-Za-z0-9]', '', 'g'))")
}

/// SQL for a code as [`normalize_code`] compares it.
fn code_sql(value: &str) -> String {
    format!(
        "regexp_replace({}, '(^|[^0-9])0+([0-9])', '\\1\\2', 'g')",
        alnum_sql(value)
    )
}

/// SQL for the domain of an email address, as [`email_domain`] reads it
/// (shared providers are left out of what it is compared with).
fn domain_sql(value: &str) -> String {
    format!("lower(rtrim(btrim(substring(btrim({value}) from '@([^@]*)$')), '.'))")
}

/// A code or tax identifier as compared: letters and digits, uppercase.
fn alnum(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// A code as compared: letters and digits, uppercase, each number in it
/// without leading zeros (`C-0042` as `C42`).
pub(crate) fn normalize_code(code: &str) -> String {
    let mut out = String::new();
    let mut digits = String::new();
    let flush = |digits: &mut String, out: &mut String| {
        let trimmed = digits.trim_start_matches('0');
        out.push_str(if trimmed.is_empty() && !digits.is_empty() {
            "0"
        } else {
            trimmed
        });
        digits.clear();
    };
    for c in alnum(code).chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out);
            out.push(c);
        }
    }
    flush(&mut digits, &mut out);
    out
}

/// Mailbox providers whose domain many unrelated people share.
const SHARED_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "yahoo.com",
    "ymail.com",
    "icloud.com",
    "me.com",
    "aol.com",
    "proton.me",
    "protonmail.com",
    "gmx.com",
    "gmx.net",
    "gmx.de",
    "web.de",
    "mail.com",
    "zoho.com",
    "yandex.com",
    "qq.com",
    "163.com",
];

/// The domain of an email address, unless it is a shared provider's.
pub(crate) fn email_domain(email: &str) -> Option<String> {
    let (_, domain) = email.trim().rsplit_once('@')?;
    let domain = domain.trim().trim_end_matches('.').to_lowercase();
    if domain.is_empty() || !domain.contains('.') {
        return None;
    }
    let shared = SHARED_DOMAINS.contains(&domain.as_str())
        || domain.starts_with("yahoo.")
        || domain.starts_with("hotmail.")
        || domain.starts_with("outlook.");
    (!shared).then_some(domain)
}

/// The keys of one record or unit, as compared.
#[derive(Debug, Default, Clone)]
struct Keys {
    name: Option<String>,
    code: Option<String>,
    tax: Vec<String>,
    domains: Vec<String>,
}

impl Keys {
    fn of(roles: &Roles, value: &dyn Fn(&Source) -> Option<String>) -> Keys {
        Keys {
            name: roles
                .name
                .as_ref()
                .and_then(value)
                .map(|n| normalize_name(&n))
                .filter(|n| !n.is_empty()),
            code: roles
                .code
                .as_ref()
                .and_then(value)
                .map(|c| normalize_code(&c))
                .filter(|c| !c.is_empty()),
            tax: roles
                .tax
                .iter()
                .filter_map(value)
                .map(|t| alnum(&t))
                .filter(|t| t.len() >= 4)
                .collect(),
            domains: roles
                .email
                .iter()
                .filter_map(value)
                .filter_map(|e| email_domain(&e))
                .collect(),
        }
    }
}

/// Every string one deletion away from a code, and the code itself: two
/// codes one edit apart share one of them.
fn variants(code: &str) -> Vec<String> {
    let chars: Vec<char> = code.chars().collect();
    let mut out = vec![code.to_owned()];
    if chars.len() >= 5 {
        for i in 0..chars.len() {
            let mut v = chars.clone();
            v.remove(i);
            out.push(v.into_iter().collect());
        }
    }
    out
}

/// Whether two codes are one edit apart (or the same).
fn close(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a == b {
        return true;
    }
    if a.len().abs_diff(b.len()) > 1 || a.len().min(b.len()) < 4 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
            continue;
        }
        edits += 1;
        if edits > 1 {
            return false;
        }
        match a.len().cmp(&b.len()) {
            std::cmp::Ordering::Greater => i += 1,
            std::cmp::Ordering::Less => j += 1,
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    edits + (a.len() - i) + (b.len() - j) <= 1
}

/// Records or units, indexed by each key.
#[derive(Default)]
struct Index {
    name: HashMap<String, Vec<usize>>,
    code: HashMap<String, Vec<usize>>,
    tax: HashMap<String, Vec<usize>>,
    domain: HashMap<String, Vec<usize>>,
    keys: Vec<Keys>,
}

impl Index {
    fn add(&mut self, keys: Keys) -> usize {
        let at = self.keys.len();
        if let Some(name) = &keys.name {
            self.name.entry(name.clone()).or_default().push(at);
        }
        if let Some(code) = &keys.code {
            for v in variants(code) {
                self.code.entry(v).or_default().push(at);
            }
        }
        for tax in &keys.tax {
            self.tax.entry(tax.clone()).or_default().push(at);
        }
        for domain in &keys.domains {
            self.domain.entry(domain.clone()).or_default().push(at);
        }
        self.keys.push(keys);
        at
    }

    /// What in the index matches `keys`, with the reasons, in order.
    fn matches(&self, keys: &Keys) -> BTreeMap<usize, BTreeSet<&'static str>> {
        let mut found: BTreeMap<usize, BTreeSet<&'static str>> = BTreeMap::new();
        let mut note = |hits: Option<&Vec<usize>>, reason: &'static str| {
            for &hit in hits.into_iter().flatten() {
                found.entry(hit).or_default().insert(reason);
            }
        };
        if let Some(name) = &keys.name {
            note(self.name.get(name), "name");
        }
        for tax in &keys.tax {
            note(self.tax.get(tax), "tax_id");
        }
        for domain in &keys.domains {
            note(self.domain.get(domain), "email_domain");
        }
        if let Some(code) = &keys.code {
            let mut near = BTreeSet::new();
            for v in variants(code) {
                for &hit in self.code.get(&v).into_iter().flatten() {
                    if self.keys[hit]
                        .code
                        .as_deref()
                        .is_some_and(|c| close(c, code))
                    {
                        near.insert(hit);
                    }
                }
            }
            for hit in near {
                found.entry(hit).or_default().insert("code");
            }
        }
        found
    }
}

/// Find the units of a checked import that may be duplicates, and keep
/// what was found with them. Nothing for an import whose command does not
/// create a record of an entity with a name, code, tax identifier or
/// email.
pub(super) async fn find(
    kernel: &Kernel,
    actor: &Actor,
    job: &JobRow,
    mapping: &Mapping,
    sheet: &Sheet,
    units: &[Unit],
) -> Result<()> {
    let mut conn = kernel.pool().acquire().await?;
    sqlx::query("UPDATE import_row SET duplicates = NULL WHERE job_id = $1")
        .bind(job.id)
        .execute(&mut *conn)
        .await?;
    let Some(resource) = mapping.created_resource(kernel.registry()) else {
        return Ok(());
    };
    let Ok(meta) = kernel.registry().entity(&resource) else {
        return Ok(());
    };
    let defs = crate::custom_field::defs(kernel, &mut conn).await?;
    let mut ctx = Ctx::internal(&mut conn, actor, kernel, "import.check");
    let roles = roles(&ctx, meta, &defs);
    if roles.is_empty() {
        return Ok(());
    }

    // The units the check found new: those a key did not already tie to a
    // record.
    let fresh: Vec<(i32, Vec<i32>)> = sqlx::query_as(
        "SELECT unit, lines FROM import_row WHERE job_id = $1 AND checked = 'new' ORDER BY unit",
    )
    .bind(job.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    if fresh.is_empty() {
        return Ok(());
    }
    let mut file = Index::default();
    let mut file_units: Vec<(i32, Vec<i32>)> = vec![];
    for (unit, lines) in &fresh {
        let Some(u) = units.get(*unit as usize) else {
            continue;
        };
        let Ok((input, _)) = mapping.build(sheet, u) else {
            continue;
        };
        let keys = Keys::of(&roles, &|source| value_in(&input, source));
        file.add(keys);
        file_units.push((*unit, lines.clone()));
    }

    // The records that exist (of the import's company, for a record of a
    // company) that share a key with a unit, compared in the database on
    // the keys as normalized, then again here as below.
    let mut names = BTreeSet::new();
    let mut codes = BTreeSet::new();
    let mut taxes = BTreeSet::new();
    let mut domains = BTreeSet::new();
    for keys in &file.keys {
        names.extend(keys.name.clone());
        if let Some(code) = &keys.code {
            codes.extend(variants(code));
        }
        taxes.extend(keys.tax.iter().cloned());
        domains.extend(keys.domains.iter().cloned());
    }
    let sources = roles.all();
    let columns: Vec<String> = sources
        .iter()
        .map(|s| format!("({})::text", s.sql))
        .collect();
    let text = |s: &Source| format!("({})::text", s.sql);
    let mut any = vec![];
    if let Some(name) = &roles.name
        && !names.is_empty()
    {
        any.push(format!("{} = ANY($1)", name_sql(&text(name), "$5")));
    }
    if let Some(code) = &roles.code
        && !codes.is_empty()
    {
        let c = code_sql(&text(code));
        any.push(format!(
            "({c} = ANY($2) OR (length({c}) >= 5 AND EXISTS (
                 SELECT 1 FROM generate_series(1, length({c})) AS i
                 WHERE overlay({c} placing '' from i for 1) = ANY($2))))"
        ));
    }
    if !taxes.is_empty() {
        any.extend(
            roles
                .tax
                .iter()
                .map(|t| format!("{} = ANY($3)", alnum_sql(&text(t)))),
        );
    }
    if !domains.is_empty() {
        any.extend(
            roles
                .email
                .iter()
                .map(|e| format!("{} = ANY($4)", domain_sql(&text(e)))),
        );
    }
    let company = match (&meta.company_field, job.company_id) {
        (Some(field), Some(company)) if field != "id" => Some((field, company)),
        _ => None,
    };
    let rows = if any.is_empty() {
        vec![]
    } else {
        let sql = format!(
            "SELECT t.id, ARRAY[{}]::text[] FROM {} t WHERE ({}) {} ORDER BY t.id LIMIT {MAX_EXISTING}",
            columns.join(", "),
            meta.table,
            any.join(" OR "),
            company.map_or(String::new(), |(field, _)| format!("AND t.{field} = $6")),
        );
        let legal: Vec<&str> = LEGAL_FORMS.to_vec();
        let mut query = sqlx::query_as::<_, (Uuid, Vec<Option<String>>)>(&sql)
            .bind(names.into_iter().collect::<Vec<_>>())
            .bind(codes.into_iter().collect::<Vec<_>>())
            .bind(taxes.into_iter().collect::<Vec<_>>())
            .bind(domains.into_iter().collect::<Vec<_>>())
            .bind(legal);
        if let Some((_, company)) = company {
            query = query.bind(company);
        }
        query.fetch_all(&mut *ctx.conn).await?
    };
    let mut existing = Index::default();
    let mut ids = vec![];
    for (id, values) in rows {
        let at: HashMap<&str, Option<String>> = sources
            .iter()
            .map(|s| s.name.as_str())
            .zip(values)
            .collect();
        let keys = Keys::of(&roles, &|source| {
            at.get(source.name.as_str()).cloned().flatten()
        });
        existing.add(keys);
        ids.push(id);
    }

    // What each unit may duplicate.
    let mut found: Vec<(usize, Matches, Matches)> = vec![];
    let mut candidates = BTreeSet::new();
    for (n, keys) in file.keys.iter().enumerate() {
        let records: Vec<(usize, Vec<&'static str>)> = existing
            .matches(keys)
            .into_iter()
            .map(|(at, reasons)| (at, reasons.into_iter().collect()))
            .take(MAX_MATCHES)
            .collect();
        let earlier: Vec<(usize, Vec<&'static str>)> = file
            .matches(keys)
            .into_iter()
            .filter(|(at, _)| *at < n)
            .map(|(at, reasons)| (at, reasons.into_iter().collect()))
            .take(MAX_MATCHES)
            .collect();
        candidates.extend(records.iter().map(|(at, _)| ids[*at]));
        if !records.is_empty() || !earlier.is_empty() {
            found.push((n, records, earlier));
        }
    }
    // Only records the person may read are named.
    let candidates: Vec<Uuid> = candidates.into_iter().collect();
    let readable = crate::entity::readable_ids(&mut ctx, &resource, &candidates).await?;
    let display = display_of(&mut ctx, meta, &readable).await?;

    for (n, records, earlier) in found {
        let mut matches: Vec<DuplicateMatch> = records
            .into_iter()
            .filter(|(at, _)| readable.contains(&ids[*at]))
            .map(|(at, reasons)| DuplicateMatch {
                kind: "record".into(),
                record_id: Some(ids[at]),
                display: display.get(&ids[at]).cloned(),
                unit: None,
                lines: None,
                reasons: reasons.into_iter().map(str::to_owned).collect(),
            })
            .collect();
        matches.extend(earlier.into_iter().map(|(at, reasons)| DuplicateMatch {
            kind: "row".into(),
            record_id: None,
            display: None,
            unit: Some(file_units[at].0),
            lines: Some(file_units[at].1.clone()),
            reasons: reasons.into_iter().map(str::to_owned).collect(),
        }));
        if matches.is_empty() {
            continue;
        }
        matches.truncate(MAX_MATCHES);
        sqlx::query("UPDATE import_row SET duplicates = $3 WHERE job_id = $1 AND unit = $2")
            .bind(job.id)
            .bind(file_units[n].0)
            .bind(json!(matches))
            .execute(&mut *ctx.conn)
            .await?;
    }
    Ok(())
}

/// What a person knows records by: their display fields, joined.
async fn display_of(
    ctx: &mut Ctx<'_>,
    meta: &EntityMeta,
    ids: &BTreeSet<Uuid>,
) -> Result<HashMap<Uuid, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let permission = format!("{}:read", meta.name);
    let fields: Vec<&String> = meta
        .display
        .iter()
        .filter(|f| meta.fields.iter().any(|m| &m.name == *f))
        .filter(|f| !ctx.actor.may_withhold(&permission, f))
        .collect();
    if fields.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<Uuid> = ids.iter().copied().collect();
    let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(&format!(
        "SELECT t.id, concat_ws(' ', {}) FROM {} t WHERE t.id = ANY($1)",
        fields
            .iter()
            .map(|f| format!("t.{f}::text"))
            .collect::<Vec<_>>()
            .join(", "),
        meta.table
    ))
    .bind(&ids)
    .fetch_all(&mut *ctx.conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, text)| text.map(|t| (id, t)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_compare_without_case_punctuation_order_or_legal_form() {
        assert_eq!(
            normalize_name("Smith & Jones, Ltd."),
            normalize_name("jones smith limited")
        );
        assert_eq!(normalize_name("Société Générale SA"), "generale societe");
        assert_ne!(
            normalize_name("North Supply"),
            normalize_name("South Supply")
        );
        assert_eq!(normalize_name("Inc."), "");
    }

    #[test]
    fn codes_compare_without_zeros_and_by_one_edit() {
        assert_eq!(normalize_code("c-0042"), "C42");
        assert_eq!(normalize_code("000"), "0");
        assert_eq!(normalize_code("A-007-B10"), "A7B10");
        assert!(!close("ITEM1234", "ITEM1243"));
        assert!(close("ITEM1234", "ITEM124"));
        assert!(close("ITEM1234", "ITEM1235"));
        assert!(!close("AB1", "AB2"));
    }

    #[test]
    fn shared_mail_domains_say_nothing() {
        assert_eq!(email_domain("a@Example.org"), Some("example.org".into()));
        assert_eq!(email_domain("someone@gmail.com"), None);
        assert_eq!(email_domain("no-at-sign"), None);
    }
}
