//! Crews and shifts. They are kept by another module (a workforce module)
//! that this one never imports: it is asked through its published query
//! commands, by name, as the caller, when the registry has them
//! (`Registry::has_command`) and the module is on for the task's company.
//! Without it, a task for a crew or a shift is refused with the reason.

use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::{Ctx, Error, Result};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::Task;

/// Who is on a shift at a moment, or is a given person.
pub(crate) const ON_SHIFT: &str = "workforce.on_shift";
/// A crew's people, or a person's crews.
pub(crate) const MEMBERS: &str = "workforce.members";
/// Who leads a crew, a shift or a person.
pub(crate) const LEAD_OF: &str = "workforce.lead_of";

/// Whether crews and shifts can be asked about at all.
fn installed(ctx: &Ctx<'_>) -> bool {
    let registry = ctx.kernel.registry();
    registry.has_command(ON_SHIFT) && registry.has_command(MEMBERS)
}

/// Why a crew or a shift cannot be used in `company`, if it cannot.
async fn unavailable(ctx: &mut Ctx<'_>, company: Uuid) -> Result<Option<String>> {
    if !installed(ctx) {
        return Ok(Some(
            "a task goes to a crew or a shift only through a module that keeps crews and \
             shifts (workforce.on_shift, workforce.members), and none is installed"
                .into(),
        ));
    }
    let registry = ctx.kernel.registry();
    let module = registry.command(ON_SHIFT)?.meta.module.clone();
    if erpcraft_kernel::zone::is_off(registry, ctx.conn, &module, company).await? {
        return Ok(Some(format!(
            "the module '{module}', which keeps crews and shifts, is turned off for this \
             company: a task for a crew or a shift cannot be given or worked on until it is \
             on again, or the task is reassigned"
        )));
    }
    Ok(None)
}

/// Refuse, with the reason, unless crews and shifts can be used in
/// `company`: as an error of the input's `field` when given, else as the
/// state of things.
pub(crate) async fn require(ctx: &mut Ctx<'_>, company: Uuid, field: Option<&str>) -> Result<()> {
    match (unavailable(ctx, company).await?, field) {
        (Some(why), Some(field)) => Err(Error::field(field, why)),
        (Some(why), None) => Err(Error::state(why)),
        (None, _) => Ok(()),
    }
}

/// Run a query command as the caller.
async fn ask(ctx: &Ctx<'_>, command: &str, input: Value) -> Result<Value> {
    execute(
        ctx.kernel,
        ctx.actor,
        command,
        input,
        Options {
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
}

/// The `field` of each row of an answer's items.
fn ids(answer: &Value, field: &str) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = answer["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row[field].as_str()?.parse().ok())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Who a crew or shift task's people are, as far as can be told now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Told {
    /// These people (perhaps nobody, for now).
    People(Vec<Uuid>),
    /// Not now: crews and shifts cannot be asked about (the module is
    /// missing or turned off), the caller has no standing to ask, or
    /// asking failed. Asked again later.
    Unknown,
    /// The crew or shift the task goes to is not there any more: asking
    /// again will not help until the task goes to someone else.
    Gone(&'static str),
}

/// Whether an answer confirms the task's crew or shift (`what`) is not in
/// its company: the module that keeps them answers not found naming the
/// crew or the shift itself, to a caller with standing in the company (one
/// without has a refusal). Any other not found (a command, a record the
/// module reads along the way) is not a confirmation and is asked again.
fn confirmed_gone(error: &Error, what: &str) -> bool {
    matches!(error, Error::NotFound(subject) if subject == what)
}

/// A query that answers nothing the caller may know: a crew or shift
/// gone, or not theirs to ask about.
fn nothing(error: &Error) -> bool {
    matches!(error, Error::NotFound(_) | Error::Forbidden(_))
}

/// Check the crew a task goes to: one of the task's company.
pub(crate) async fn check_crew(ctx: &mut Ctx<'_>, company: Uuid, crew: Uuid) -> Result<()> {
    require(ctx, company, Some("assign_to")).await?;
    match ask(
        ctx,
        MEMBERS,
        json!({ "company_id": company, "crew_id": crew }),
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(e) if nothing(&e) => Err(Error::field(
            "assign_to",
            "must be a crew of the task's company",
        )),
        Err(e) => Err(e),
    }
}

/// Check the shift a task goes to: one of the task's company.
pub(crate) async fn check_shift(ctx: &mut Ctx<'_>, company: Uuid, shift: Uuid) -> Result<()> {
    require(ctx, company, Some("assign_to")).await?;
    match ask(
        ctx,
        ON_SHIFT,
        json!({ "company_id": company, "shift_id": shift }),
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(e) if nothing(&e) => Err(Error::field(
            "assign_to",
            "must be a shift of the task's company",
        )),
        Err(e) => Err(e),
    }
}

/// Whether `user` is a member of the crew, now. Refused, with the reason,
/// when crews cannot be asked about in the company.
pub(crate) async fn in_crew(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    crew: Uuid,
    user: Uuid,
) -> Result<bool> {
    require(ctx, company, None).await?;
    let input = json!({ "company_id": company, "crew_id": crew, "user_id": user });
    match ask(ctx, MEMBERS, input).await {
        Ok(answer) => Ok(!ids(&answer, "user_id").is_empty()),
        Err(e) if nothing(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `user` is on the shift now. Refused, with the reason, when
/// shifts cannot be asked about in the company.
pub(crate) async fn on_shift(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    shift: Uuid,
    user: Uuid,
) -> Result<bool> {
    require(ctx, company, None).await?;
    let input = json!({ "company_id": company, "shift_id": shift, "user_id": user });
    match ask(ctx, ON_SHIFT, input).await {
        Ok(answer) => Ok(!ids(&answer, "user_id").is_empty()),
        Err(e) if nothing(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The people a crew or shift task goes to now: the crew's members, or
/// who is on the shift. [`Told::Unknown`] when that cannot be told now;
/// the caller tries again later rather than taking it for nobody.
/// [`Told::Gone`] only when the module confirms the crew or shift is not
/// in the task's company (see [`confirmed_gone`]); any other failure,
/// a not found of something else included, is [`Told::Unknown`].
pub(crate) async fn people(ctx: &mut Ctx<'_>, task: &Task) -> Result<Told> {
    if unavailable(ctx, task.company_id).await?.is_some() {
        return Ok(Told::Unknown);
    }
    let (command, input, what) = match (task.assignee_crew_id, task.assignee_shift_id) {
        (Some(crew), _) => (
            MEMBERS,
            json!({ "company_id": task.company_id, "crew_id": crew }),
            "crew",
        ),
        (None, Some(shift)) => (
            ON_SHIFT,
            json!({ "company_id": task.company_id, "shift_id": shift }),
            "shift",
        ),
        _ => return Ok(Told::People(vec![])),
    };
    match ask(ctx, command, input).await {
        Ok(answer) => Ok(Told::People(ids(&answer, "user_id"))),
        Err(e) if confirmed_gone(&e, what) => Ok(Told::Gone(what)),
        Err(e) => {
            untold(task, command, &e);
            Ok(Told::Unknown)
        }
    }
}

/// Note why who to tell of a task could not be learnt.
fn untold(task: &Task, command: &str, error: &Error) {
    tracing::warn!(
        task_id = %task.id,
        command,
        %error,
        "who to tell of a task could not be asked; trying again later"
    );
}

/// Whether "the assignee's lead" can be asked for.
pub(crate) fn leads_known(ctx: &Ctx<'_>) -> bool {
    ctx.kernel.registry().has_command(LEAD_OF)
}

/// The leads of a task's assignee, as the workforce module names them:
/// of its crew, of the crews on its shift, or of its person's crews (the
/// claimer's, once claimed). Nobody for a role, or when no module names
/// leads.
///
/// [`Told::Unknown`] when they cannot be told now, and [`Told::Gone`]
/// when the task's crew or shift is not found, as for [`people`].
pub(crate) async fn leads(ctx: &mut Ctx<'_>, task: &Task) -> Result<Told> {
    if !leads_known(ctx) {
        return Ok(Told::People(vec![]));
    }
    if unavailable(ctx, task.company_id).await?.is_some() {
        return Ok(Told::Unknown);
    }
    let mut input = json!({ "company_id": task.company_id });
    let mut what = None;
    if let Some(crew) = task.assignee_crew_id {
        input["crew_id"] = json!(crew);
        what = Some("crew");
    } else if let Some(shift) = task.assignee_shift_id {
        input["shift_id"] = json!(shift);
        what = Some("shift");
    } else if let Some(user) = task.claimed_by.or(task.assignee_id) {
        input["user_id"] = json!(user);
    } else {
        return Ok(Told::People(vec![]));
    }
    match ask(ctx, LEAD_OF, input).await {
        Ok(answer) => Ok(Told::People(
            answer["leads"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str()?.parse().ok())
                .collect(),
        )),
        Err(e)
            if let Some(what) = what
                && confirmed_gone(&e, what) =>
        {
            Ok(Told::Gone(what))
        }
        Err(e) => {
            untold(task, LEAD_OF, &e);
            Ok(Told::Unknown)
        }
    }
}

/// The crews the caller's person belongs to and the shifts they are on
/// now, for their lists: in `company`, or every company they have
/// standing in. Nothing when crews and shifts cannot be asked about.
pub(crate) async fn mine(
    ctx: &mut Ctx<'_>,
    company: Option<Uuid>,
    me: Uuid,
) -> Result<(Vec<Uuid>, Vec<Uuid>)> {
    if !installed(ctx) {
        return Ok((vec![], vec![]));
    }
    let mut input = json!({ "user_id": me });
    if let Some(company) = company {
        input["company_id"] = json!(company);
    }
    let crews = match ask(ctx, MEMBERS, input.clone()).await {
        Ok(answer) => ids(&answer, "crew_id"),
        Err(e) if nothing(&e) => vec![],
        Err(e) => return Err(e),
    };
    let shifts = match ask(ctx, ON_SHIFT, input).await {
        Ok(answer) => ids(&answer, "shift_id"),
        Err(e) if nothing(&e) => vec![],
        Err(e) => return Err(e),
    };
    Ok((crews, shifts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_not_found_of_the_crew_or_shift_itself_is_gone() {
        assert!(confirmed_gone(&Error::not_found("crew"), "crew"));
        assert!(confirmed_gone(&Error::not_found("shift"), "shift"));
        assert!(!confirmed_gone(&Error::not_found("shift"), "crew"));
        assert!(!confirmed_gone(&Error::not_found("record"), "crew"));
        assert!(!confirmed_gone(
            &Error::not_found("command 'workforce.members'"),
            "crew"
        ));
        assert!(!confirmed_gone(&Error::forbidden("no standing"), "crew"));
    }
}
