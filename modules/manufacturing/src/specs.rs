//! Recipe specifications (manufacturing migration 17).
//!
//! A specification is for one product and a batch size. It limits the
//! properties of the mixed result (`recipe_spec_property`: a minimum
//! and/or maximum of an item property, of the average of the ingredients'
//! values weighted by how much of each goes in) and how much of each
//! ingredient may go in (`recipe_spec_ingredient`: a share of the batch
//! and/or a quantity per batch). A formulation module works a least-cost
//! recipe out against it and writes the result as a bill version
//! (`bom.create_version`), which names the specification. Shared by all
//! companies, as bills are.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, JsonSchema,
    Result, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) fn entities() -> Vec<EntityMeta> {
    let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
    let spec = || {
        FieldMeta::new("spec_id", "Specification", FieldType::link("recipe_spec"))
            .required()
            .immutable()
    };
    vec![
        EntityMeta::new("recipe_spec", "Recipe specification")
            .field(
                FieldMeta::new("item_id", "Product", FieldType::link("item"))
                    .required()
                    .help("The product the recipe makes."),
            )
            .field(FieldMeta::new("code", "Code", FieldType::Text).required())
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(
                FieldMeta::new("batch_size", "Batch size", FieldType::Decimal)
                    .quantity()
                    .help(
                        "How much one batch makes, in the product's stock unit; 1 when left \
                         out. Ingredients are measured in the same measure.",
                    ),
            )
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["code"])
            .search(&["code", "name"])
            .active_field("active"),
        EntityMeta::new("recipe_spec_property", "Property limit")
            .field(spec())
            .field(
                FieldMeta::new("property_id", "Property", FieldType::link("item_property"))
                    .required(),
            )
            .field(
                FieldMeta::new("min_value", "Minimum", FieldType::Decimal)
                    .quantity()
                    .help("The least the mixed result may have; no minimum when empty."),
            )
            .field(
                FieldMeta::new("max_value", "Maximum", FieldType::Decimal)
                    .quantity()
                    .help("The most the mixed result may have; no maximum when empty."),
            )
            .field(created())
            .order_by(&["spec_id", "created_at", "id"])
            .display(&["property_id"])
            .child_of("recipe_spec", "spec_id"),
        EntityMeta::new("recipe_spec_ingredient", "Ingredient limit")
            .field(spec())
            .field(FieldMeta::new("item_id", "Ingredient", FieldType::link("item")).required())
            .field(
                FieldMeta::new("min_share", "Least share", FieldType::Decimal)
                    .quantity()
                    .help("The least share of the batch, from 0 to 1 (0.25 for a quarter)."),
            )
            .field(
                FieldMeta::new("max_share", "Most share", FieldType::Decimal)
                    .quantity()
                    .help("The most share of the batch, from 0 to 1."),
            )
            .field(
                FieldMeta::new("min_qty", "Least quantity", FieldType::Decimal)
                    .quantity()
                    .help("The least quantity in one batch, in the ingredient's stock unit."),
            )
            .field(
                FieldMeta::new("max_qty", "Most quantity", FieldType::Decimal)
                    .quantity()
                    .help("The most quantity in one batch, in the ingredient's stock unit."),
            )
            .field(created())
            .order_by(&["spec_id", "created_at", "id"])
            .display(&["item_id"])
            .child_of("recipe_spec", "spec_id"),
    ]
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetInput {
    /// The specification.
    id: Uuid,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PropertyLimit {
    pub property_id: Uuid,
    pub code: String,
    pub name: String,
    pub unit: Option<String>,
    pub min_value: Option<Decimal>,
    pub max_value: Option<Decimal>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct IngredientLimit {
    pub item_id: Uuid,
    pub item_code: String,
    pub uom: String,
    pub min_share: Option<Decimal>,
    pub max_share: Option<Decimal>,
    pub min_qty: Option<Decimal>,
    pub max_qty: Option<Decimal>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct SpecHeader {
    pub id: Uuid,
    pub item_id: Uuid,
    pub item_code: String,
    pub uom: String,
    pub code: String,
    pub name: String,
    pub batch_size: Decimal,
    pub active: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SpecView {
    #[serde(flatten)]
    pub spec: SpecHeader,
    pub properties: Vec<PropertyLimit>,
    pub ingredients: Vec<IngredientLimit>,
}

pub(crate) struct Get;

#[async_trait]
impl Command for Get {
    type Input = GetInput;
    type Output = SpecView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "recipe_spec.get",
            "A recipe specification with its limits: per property of the mixed result (by the \
             property's code, with its unit) and per ingredient (share of the batch, quantity \
             per batch), as a formulation reads it.",
        )
        .permission("recipe_spec:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GetInput) -> Result<SpecView> {
        ctx.actor.require_global("recipe_spec:read")?;
        let spec: Option<SpecHeader> = sqlx::query_as(
            "SELECT s.id, s.item_id, i.code AS item_code, i.uom, s.code, s.name, s.batch_size,
                    s.active, s.created_at
             FROM recipe_spec s JOIN item i ON i.id = s.item_id WHERE s.id = $1",
        )
        .bind(input.id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let spec = spec.ok_or_else(|| Error::not_found("recipe_spec"))?;
        let properties = sqlx::query_as(
            "SELECT l.property_id, p.code, p.name, p.unit, l.min_value, l.max_value
             FROM recipe_spec_property l JOIN item_property p ON p.id = l.property_id
             WHERE l.spec_id = $1 ORDER BY l.created_at, l.id",
        )
        .bind(input.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let ingredients = sqlx::query_as(
            "SELECT l.item_id, i.code AS item_code, i.uom, l.min_share, l.max_share, l.min_qty,
                    l.max_qty
             FROM recipe_spec_ingredient l JOIN item i ON i.id = l.item_id
             WHERE l.spec_id = $1 ORDER BY l.created_at, l.id",
        )
        .bind(input.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(SpecView {
            spec,
            properties,
            ingredients,
        })
    }
}
