//! Dated forecasts as planning reads them: the entries of the active
//! versions, placed at a warehouse, and how much of each demand entry the
//! sales orders already consume (see ARCHITECTURE.md, "Forecasts").
//!
//! A forecast says what a company expects to sell or use (demand) and to
//! have come in (supply), by item, warehouse and date. Orders that arrive
//! later are the same demand made firm: counting both would count it
//! twice. So a sales order consumes the demand forecast it falls in: the
//! entry whose period holds its date first, then entries up to the
//! version's `consume_back_days` before it (the latest first), then up to
//! `consume_forward_days` after it (the earliest first). What is left is
//! planned as demand beside the orders. Supply is not consumed: it is
//! counted as a receipt planned.
//!
//! An entry that names a site and no warehouse is planned at one warehouse
//! of the site, but the site's demand is met from any of its warehouses:
//! a sales order at any warehouse of the site consumes it.

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};
use erpcraft_kernel::{Decimal, JsonSchema, PgConnection, Result, schemars};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::mrp::Node;

/// Supply or demand.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// What is expected to come in: produced, received, harvested.
    Supply,
    /// What is expected to be sold or used.
    Demand,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Supply => "supply",
            Kind::Demand => "demand",
        }
    }

    pub fn parse(text: &str) -> Kind {
        if text == "supply" {
            Kind::Supply
        } else {
            Kind::Demand
        }
    }
}

/// One entry of an active version, at the warehouse it is planned at.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub version_id: Uuid,
    pub entry_id: Uuid,
    pub node: Node,
    /// The site the entry names when it names no warehouse: an order at
    /// any warehouse of the site consumes it. None for an entry at a
    /// warehouse, which only orders at that warehouse consume.
    pub site: Option<Uuid>,
    pub date: NaiveDate,
    pub period_end: NaiveDate,
    /// In stock units.
    pub qty: Decimal,
    pub kind: Kind,
    pub back_days: i64,
    pub forward_days: i64,
}

/// What sales orders asked for at a node on a day: delivered and still to
/// deliver, in stock units.
#[derive(Debug, Clone, PartialEq)]
pub struct Ordered {
    pub node: Node,
    /// The site of the order's warehouse.
    pub site: Option<Uuid>,
    pub date: NaiveDate,
    pub qty: Decimal,
}

/// `date` moved by `days` (back when negative); none beyond the calendar.
pub fn shift(date: NaiveDate, days: i64) -> Option<NaiveDate> {
    let by = Days::new(days.unsigned_abs());
    if days < 0 {
        date.checked_sub_days(by)
    } else {
        date.checked_add_days(by)
    }
}

/// How much of each line the orders consume, in the lines' order. Supply
/// lines consume nothing.
pub fn consume(lines: &[Line], orders: &[Ordered]) -> Vec<Decimal> {
    let mut left: Vec<Decimal> = lines
        .iter()
        .map(|l| match l.kind {
            Kind::Demand => l.qty,
            Kind::Supply => Decimal::ZERO,
        })
        .collect();
    // Entries at a warehouse by item and warehouse; entries at a site by
    // item and site.
    let mut by_node: BTreeMap<Node, Vec<usize>> = BTreeMap::new();
    let mut by_site: BTreeMap<(Uuid, Uuid), Vec<usize>> = BTreeMap::new();
    for (i, l) in lines.iter().enumerate() {
        if l.kind == Kind::Demand {
            match l.site {
                Some(site) => by_site.entry((l.node.0, site)).or_default().push(i),
                None => by_node.entry(l.node).or_default().push(i),
            }
        }
    }
    let mut orders: Vec<&Ordered> = orders.iter().collect();
    orders.sort_by_key(|o| (o.date, o.node));
    for order in orders {
        let candidates = by_node
            .get(&order.node)
            .into_iter()
            .chain(order.site.and_then(|s| by_site.get(&(order.node.0, s))))
            .flatten()
            .copied();
        let day = order.date;
        // Within the period first; then back, the latest first; then
        // forward, the earliest first.
        let mut within: Vec<usize> = vec![];
        let mut back: Vec<usize> = vec![];
        let mut forward: Vec<usize> = vec![];
        for i in candidates {
            let l = &lines[i];
            // Past the end of the calendar the window reaches every day.
            if l.date <= day && day <= l.period_end {
                within.push(i);
            } else if l.period_end < day
                && shift(l.period_end, l.back_days).is_none_or(|last| last >= day)
            {
                back.push(i);
            } else if l.date > day
                && shift(l.date, -l.forward_days).is_none_or(|first| first <= day)
            {
                forward.push(i);
            }
        }
        // Of the same day, an entry at the order's own warehouse before one
        // at its site.
        within.sort_by_key(|i| (lines[*i].date, lines[*i].site.is_some(), *i));
        back.sort_by_key(|i| {
            (
                std::cmp::Reverse(lines[*i].period_end),
                lines[*i].site.is_some(),
                *i,
            )
        });
        forward.sort_by_key(|i| (lines[*i].date, lines[*i].site.is_some(), *i));
        let mut want = order.qty;
        for i in within.into_iter().chain(back).chain(forward) {
            if want <= Decimal::ZERO {
                break;
            }
            let take = want.min(left[i]);
            left[i] -= take;
            want -= take;
        }
    }
    lines
        .iter()
        .zip(left)
        .map(|(l, rest)| match l.kind {
            Kind::Demand => (l.qty - rest).normalize(),
            Kind::Supply => Decimal::ZERO,
        })
        .collect()
}

/// The entries of the company's active versions, of these items (all when
/// `None`), placed at a warehouse (only those placed at `warehouse`, when
/// given); entries whose site has no warehouse to place them at are left
/// out. With the sales orders that may consume them.
pub async fn active(
    conn: &mut PgConnection,
    company: Uuid,
    items: Option<&[Uuid]>,
    warehouse: Option<Uuid>,
) -> Result<(Vec<Line>, Vec<Ordered>)> {
    #[derive(sqlx::FromRow)]
    struct Row {
        version_id: Uuid,
        id: Uuid,
        item_id: Uuid,
        warehouse_id: Option<Uuid>,
        site_id: Option<Uuid>,
        date: NaiveDate,
        period_end: NaiveDate,
        qty: Decimal,
        kind: String,
        consume_back_days: i32,
        consume_forward_days: i32,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT * FROM (
             SELECT f.version_id, f.id, f.item_id,
                    forecast_warehouse(f.company_id, f.item_id, f.warehouse_id, f.site_id)
                        AS warehouse_id,
                    CASE WHEN f.warehouse_id IS NULL THEN f.site_id END AS site_id,
                    f.date, f.period_end, f.qty, f.kind, v.consume_back_days,
                    v.consume_forward_days
             FROM forecast_entry f
             JOIN forecast_version v ON v.id = f.version_id AND v.company_id = f.company_id
             WHERE v.company_id = $1 AND v.status = 'active' AND f.qty > 0
               AND ($2::uuid[] IS NULL OR f.item_id = ANY($2))
         ) t
         WHERE $3::uuid IS NULL OR t.warehouse_id = $3
         ORDER BY t.date, t.id",
    )
    .bind(company)
    .bind(items)
    .bind(warehouse)
    .fetch_all(&mut *conn)
    .await?;
    let lines: Vec<Line> = rows
        .into_iter()
        .filter_map(|r| {
            Some(Line {
                version_id: r.version_id,
                entry_id: r.id,
                node: (r.item_id, r.warehouse_id?),
                site: r.site_id,
                date: r.date,
                period_end: r.period_end,
                qty: r.qty,
                kind: Kind::parse(&r.kind),
                back_days: r.consume_back_days.into(),
                forward_days: r.consume_forward_days.into(),
            })
        })
        .collect();
    let demand: Vec<&Line> = lines.iter().filter(|l| l.kind == Kind::Demand).collect();
    if demand.is_empty() {
        return Ok((lines, vec![]));
    }
    // Entries are dated within 1900 to 9999 (the table says so), so the
    // windows stay within what the database stores.
    let from = demand
        .iter()
        .map(|l| shift(l.date, -l.forward_days).unwrap_or(NaiveDate::MIN))
        .min()
        .unwrap_or(NaiveDate::MIN)
        .max(EARLIEST);
    let to = demand
        .iter()
        .map(|l| shift(l.period_end, l.back_days).unwrap_or(NaiveDate::MAX))
        .max()
        .unwrap_or(NaiveDate::MAX)
        .min(LATEST);
    let demand_items: Vec<Uuid> = demand
        .iter()
        .map(|l| l.node.0)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let ordered = ordered(conn, company, &demand_items, from, to).await?;
    Ok((lines, ordered))
}

/// The earliest day an order is looked for on.
const EARLIEST: NaiveDate = NaiveDate::from_ymd_opt(1800, 1, 1).unwrap();
/// The latest.
const LATEST: NaiveDate = NaiveDate::from_ymd_opt(10_100, 12, 31).unwrap();

/// What sales orders (open and closed) asked for per item, warehouse and
/// requested date (the line's, else the order's, else the order's date), between two
/// days: on an open order the larger of what was ordered and what was
/// delivered, on a closed one what was delivered. Net of returns, in
/// stock units.
pub async fn ordered(
    conn: &mut PgConnection,
    company: Uuid,
    items: &[Uuid],
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<Ordered>> {
    let rows: Vec<(Uuid, Uuid, Option<Uuid>, NaiveDate, Decimal)> = sqlx::query_as(
        "SELECT l.item_id, l.warehouse_id, w.site_id,
                COALESCE(l.requested_date, o.requested_date, d.doc_date),
                sum(CASE WHEN d.status = 'open'
                         THEN GREATEST(l.qty, COALESCE(p.qty_delivered - p.qty_returned, 0))
                         ELSE GREATEST(COALESCE(p.qty_delivered - p.qty_returned, 0), 0)
                    END * l.factor)
         FROM sales_order_line l
         JOIN sales_order o ON o.document_id = l.document_id
         JOIN document d ON d.id = l.document_id
         JOIN warehouse w ON w.id = l.warehouse_id
         LEFT JOIN sales_order_progress p ON p.line_id = l.id
         WHERE d.company_id = $1 AND d.status IN ('open', 'closed')
           AND l.item_id = ANY($2)
           AND COALESCE(l.requested_date, o.requested_date, d.doc_date) BETWEEN $3 AND $4
         GROUP BY 1, 2, 3, 4",
    )
    .bind(company)
    .bind(items)
    .bind(from)
    .bind(to)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|r| r.4 > Decimal::ZERO)
        .map(|(item, warehouse, site, date, qty)| Ordered {
            node: (item, warehouse),
            site,
            date,
            qty,
        })
        .collect())
}

/// Per item and warehouse: the demand forecast left once orders consume
/// it, and the supply forecast, of entries not wholly before `from` and
/// starting by `until` (any day when `None`); of one item and one
/// warehouse when given.
pub async fn open_totals(
    conn: &mut PgConnection,
    company: Uuid,
    from: NaiveDate,
    until: Option<NaiveDate>,
    (item, warehouse): (Option<Uuid>, Option<Uuid>),
) -> Result<BTreeMap<Node, (Decimal, Decimal)>> {
    let items = item.map(|i| vec![i]);
    let (lines, ordered) = active(conn, company, items.as_deref(), warehouse).await?;
    let consumed = consume(&lines, &ordered);
    let mut out: BTreeMap<Node, (Decimal, Decimal)> = BTreeMap::new();
    for (line, used) in lines.iter().zip(consumed) {
        if line.period_end < from || until.is_some_and(|u| line.date > u) {
            continue;
        }
        let entry = out.entry(line.node).or_default();
        match line.kind {
            Kind::Demand => entry.0 += line.qty - used,
            Kind::Supply => entry.1 += line.qty,
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2027, 1, d).unwrap()
    }

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    const NODE: Node = (Uuid::from_u128(1), Uuid::from_u128(2));

    fn line(n: u128, from: u32, to: u32, qty: &str, back: i64, fwd: i64) -> Line {
        Line {
            version_id: Uuid::from_u128(9),
            entry_id: Uuid::from_u128(n),
            node: NODE,
            site: None,
            date: day(from),
            period_end: day(to),
            qty: dec(qty),
            kind: Kind::Demand,
            back_days: back,
            forward_days: fwd,
        }
    }

    fn order(d: u32, qty: &str) -> Ordered {
        Ordered {
            node: NODE,
            site: None,
            date: day(d),
            qty: dec(qty),
        }
    }

    #[test]
    fn an_order_consumes_its_own_period_first() {
        // Weeks: 1-7 forecast 100, 8-14 forecast 100.
        let lines = [line(1, 1, 7, "100", 7, 7), line(2, 8, 14, "100", 7, 7)];
        let used = consume(&lines, &[order(3, "30"), order(10, "120")]);
        // 30 from the first week; the second week's 120 takes its own 100,
        // then 20 back from the first.
        assert_eq!(used, vec![dec("50"), dec("100")]);
    }

    #[test]
    fn outside_the_window_nothing_is_consumed() {
        let lines = [line(1, 10, 10, "40", 2, 0)];
        // Two days after: consumed (back 2). Three days after: not. Before,
        // with no forward days: not.
        let used = consume(&lines, &[order(12, "5"), order(13, "7"), order(9, "9")]);
        assert_eq!(used, vec![dec("5")]);
        let lines = [line(1, 10, 10, "40", 0, 3)];
        let used = consume(&lines, &[order(7, "9"), order(6, "100")]);
        assert_eq!(used, vec![dec("9")]);
    }

    #[test]
    fn supply_and_other_nodes_are_not_consumed() {
        let mut supply = line(1, 1, 31, "500", 0, 0);
        supply.kind = Kind::Supply;
        let mut elsewhere = line(2, 1, 31, "50", 0, 0);
        elsewhere.node = (Uuid::from_u128(1), Uuid::from_u128(3));
        let used = consume(&[supply, elsewhere], &[order(5, "20")]);
        assert_eq!(used, vec![Decimal::ZERO, Decimal::ZERO]);
    }

    #[test]
    fn backward_takes_the_latest_period_first() {
        let lines = [line(1, 1, 1, "10", 10, 0), line(2, 3, 3, "10", 10, 0)];
        let used = consume(&lines, &[order(5, "15")]);
        assert_eq!(used, vec![dec("5"), dec("10")]);
    }

    #[test]
    fn an_order_anywhere_on_the_site_consumes_a_site_entry() {
        let site = Uuid::from_u128(7);
        let mut at_site = line(1, 1, 7, "100", 0, 0);
        at_site.site = Some(site);
        // Placed at warehouse 2, ordered from warehouse 3 of the same site,
        // and from warehouse 4 of another.
        let mut there = order(3, "30");
        there.node = (NODE.0, Uuid::from_u128(3));
        there.site = Some(site);
        let mut elsewhere = order(4, "5");
        elsewhere.node = (NODE.0, Uuid::from_u128(4));
        elsewhere.site = Some(Uuid::from_u128(8));
        // A warehouse entry is consumed only by orders at its warehouse.
        let mut warehouse_line = line(2, 1, 7, "50", 0, 0);
        warehouse_line.node = (NODE.0, Uuid::from_u128(3));
        let used = consume(
            &[at_site.clone(), warehouse_line],
            &[there.clone(), elsewhere],
        );
        // Warehouse 3's 30 from its own entry first; warehouse 4 is of
        // another site.
        assert_eq!(used, vec![dec("0"), dec("30")]);
        let used = consume(&[at_site], &[there]);
        assert_eq!(used, vec![dec("30")]);
    }

    #[test]
    fn windows_at_the_ends_of_the_calendar_do_not_overflow() {
        let mut late = line(1, 1, 1, "10", 366, 366);
        late.date = NaiveDate::MAX;
        late.period_end = NaiveDate::MAX;
        let mut early = line(2, 1, 1, "10", 366, 366);
        early.date = NaiveDate::MIN;
        early.period_end = NaiveDate::MIN;
        let mut o1 = order(1, "3");
        o1.date = NaiveDate::MAX;
        let mut o2 = order(1, "4");
        o2.date = NaiveDate::MIN;
        let used = consume(&[late, early], &[o1, o2, order(5, "1")]);
        assert_eq!(used, vec![dec("3"), dec("4")]);
        assert_eq!(shift(NaiveDate::MAX, 1), None);
        assert_eq!(shift(NaiveDate::MIN, -1), None);
    }
}
