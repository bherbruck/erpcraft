//! The touch screens for receiving, putting away and picking, and the
//! floor map (`location_detail.map`).

use erpcraft_kernel::block::Block;
use erpcraft_kernel::screen::{OpenTo, ScreenKind, ScreenSpec};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, JsonSchema, Result, Uuid, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::Map as JsonMap;

use crate::ask::Locations;
use crate::{PUT_AWAY, READ, WORK};

fn text(text: &str) -> Block {
    Block::Text { text: text.into() }
}

fn scan(command: &str, field: &str, label: &str) -> Block {
    Block::Scan {
        command: command.into(),
        field: field.into(),
        label: Some(label.into()),
        input: JsonMap::new(),
    }
}

fn list(resource: &str, filters: &[(&str, &str)], columns: &[&str], title: &str) -> Block {
    Block::List {
        resource: resource.into(),
        filters: filters
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        columns: columns.iter().map(|c| c.to_string()).collect(),
        title: Some(title.into()),
        count_only: false,
    }
}

pub(crate) fn screens() -> Vec<ScreenSpec> {
    vec![
        ScreenSpec::new("receive", "Receive", ScreenKind::Station)
            .permission(PUT_AWAY)
            .open_to(OpenTo::Anyone)
            .block(text(
                "Scan what came in: a pallet's label or an item. The screen says where it goes.",
            ))
            .block(scan("scan.resolve", "raw", "Scan a label"))
            .block(scan("putaway.suggest", "code", "Where does it go?")),
        ScreenSpec::new("putaway", "Put away", ScreenKind::Station)
            .permission(PUT_AWAY)
            .open_to(OpenTo::Anyone)
            .block(text(
                "Take the goods to the location suggested, scan the location, then the goods.",
            ))
            .block(scan("scan.resolve", "raw", "Scan"))
            .block(list(
                "putaway",
                &[],
                &[
                    "created_at",
                    "item_id",
                    "to_location_id",
                    "suggested_location_id",
                ],
                "Put away lately",
            )),
        ScreenSpec::new("pick", "Pick", ScreenKind::Station)
            .permission(WORK)
            .open_to(OpenTo::Anyone)
            .block(text(
                "Scan the wave to start. Walk in the order shown: scan the location, the item \
                 and the lot. A wrong scan says what was expected.",
            ))
            .block(scan("scan.resolve", "raw", "Scan"))
            .block(list(
                "pick_wave",
                &[("status", "open")],
                &["code", "created_at"],
                "Waves to pick",
            ))
            .block(list(
                "warehouse_task",
                &[("status", "open")],
                &[
                    "seq",
                    "from_location_code",
                    "item_code",
                    "lot",
                    "qty",
                    "order_number",
                ],
                "Open tasks",
            )),
    ]
}

// --------------------------------------------------------------------- map

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MapInput {
    /// The company whose floor is shown.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// Only the locations inside this warehouse.
    warehouse_id: Option<Uuid>,
    /// Only this floor.
    floor: Option<String>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct MapRow {
    location_id: Uuid,
    kind: String,
    capacity: Option<Decimal>,
    map_x: Option<Decimal>,
    map_y: Option<Decimal>,
    floor: Option<String>,
    walk_seq: Option<i32>,
    photo_attachment_id: Option<Uuid>,
    /// Open tasks that take goods from here.
    open_tasks: i64,
    /// Filled in from the stock ledger's locations, as the caller may read
    /// them.
    #[sqlx(skip)]
    code: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct MapOutput {
    /// In walking order.
    rows: Vec<MapRow>,
}

pub struct Map;

#[async_trait]
impl Command for Map {
    type Input = MapInput;
    type Output = MapOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "location_detail.map",
            "The floor map: each location with details, its kind, position, walking order, \
             photo and how many open tasks take goods from it, in walking order.",
        )
        .permission(READ)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: MapInput) -> Result<MapOutput> {
        ctx.require(READ, input.company_id)?;
        let locations = Locations::load(ctx, input.company_id).await?;
        let mut rows: Vec<MapRow> = sqlx::query_as(
            "SELECT d.location_id, d.kind, d.capacity, d.map_x, d.map_y, d.floor, d.walk_seq,
                    d.photo_attachment_id,
                    (SELECT count(*) FROM warehouse_task t
                     WHERE t.from_location_id = d.location_id AND t.status = 'open')
                        AS open_tasks
             FROM location_detail d
             WHERE d.company_id = $1 AND ($2::text IS NULL OR d.floor = $2)
             ORDER BY d.walk_seq NULLS LAST, d.created_at",
        )
        .bind(input.company_id)
        .bind(&input.floor)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let inside: Option<Vec<Uuid>> = input
            .warehouse_id
            .map(|w| locations.below(w).iter().map(|l| l.id).chain([w]).collect());
        rows.retain(|r| inside.as_ref().is_none_or(|i| i.contains(&r.location_id)));
        for row in &mut rows {
            row.code = locations
                .by_id
                .get(&row.location_id)
                .map(|l| l.code.clone());
        }
        Ok(MapOutput { rows })
    }
}
