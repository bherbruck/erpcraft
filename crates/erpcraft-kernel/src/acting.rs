//! The acting person: who works at a shared device.
//!
//! A device (a tablet at a station, a bridge to machines) is a service
//! principal: a user of its own, with roles, attributes, a client policy
//! and tokens its owner issues and revokes. Several people use it. Each
//! request can name the person at the device, by sending that person's own
//! credential beside the device's:
//!
//! ```text
//! Authorization: Bearer <the device's token>
//! Erpcraft-Acting-Person: <the person's token>
//! ```
//!
//! The person's credential is checked as any credential is (by the
//! [`crate::Authenticator`]), so a revoked or expired one is refused. A
//! badge is such a credential: a token the person makes for themselves
//! (`auth.create_token`, with scopes and an expiry), written to a card or
//! a code the device reads. Signing in with a PIN is the identity
//! module's to offer; what it hands the device is again a credential.
//!
//! **Rights are the intersection.** The actor is the device, carrying the
//! person in [`Actor::acting`]. Every check asks both: a permission, a
//! record's rule, a field, a row filter, a command the client policy
//! allows, the size of a page. Neither can do more than both may, so:
//!
//! - a person cannot use a device to reach what the device may not (a
//!   station's tablet stays limited to its station by its own attributes
//!   and row rules, whoever stands at it);
//! - a device cannot use a person to reach what the person may not (an
//!   operator's tablet does not post what the operator may not post);
//! - the device keeps its own client policy (rate, addresses, commands),
//!   and the person's policy, if they have one, applies too.
//!
//! Only a service principal acts for someone, and only for a person: no
//! person speaks for another, and no chain forms. The audit log names the
//! device in `user_id` and the person in `acting_user_id`. Records the
//! device creates are the device's (`created_by`); the audit log says who
//! stood at it.
//!
//! A client policy can require a person (`require_acting_person`): the
//! device then changes nothing without one. It still reads.

use erpcraft_core::{Error, Result};

use crate::command::CommandMeta;
use crate::{Actor, Kernel};

/// The request header that names the person a device acts for.
pub const HEADER: &str = "erpcraft-acting-person";

/// The device `device`, acting for the person whose credential is
/// `credential`. Refused unless the device is a service principal that
/// acts for nobody yet, and the credential is a person's. A credential that
/// is not valid is [`Error::Unauthorized`], as the device's own would be.
pub async fn act_for(kernel: &Kernel, mut device: Actor, credential: &str) -> Result<Actor> {
    if !device.principal.is_service() {
        return Err(Error::forbidden(
            "only a service principal, such as a shared device, names the person it acts for",
        ));
    }
    if device.acting.is_some() {
        return Err(Error::forbidden("the device already acts for a person"));
    }
    let credential = credential.trim();
    let credential = credential
        .strip_prefix("Bearer ")
        .unwrap_or(credential)
        .trim();
    if credential.is_empty() {
        return Err(Error::Unauthorized);
    }
    let person = kernel.authenticate(credential).await?;
    if person.principal.is_service() || person.acting.is_some() {
        return Err(Error::forbidden(
            "a device acts only for a person, not for another service principal",
        ));
    }
    device.acting = Some(Box::new(person));
    Ok(device)
}

/// Refuse a command that changes something when the actor's client policy
/// requires an acting person and none was named.
pub(crate) fn require_person(actor: &Actor, meta: &CommandMeta) -> Result<()> {
    let required = actor
        .client
        .as_ref()
        .is_some_and(|policy| policy.require_acting_person == Some(true));
    if required && !meta.read_only && actor.acting.is_none() {
        return Err(Error::forbidden(format!(
            "this client changes nothing without naming the person it acts for: send {} with \
             their credential to run {}",
            "the Erpcraft-Acting-Person header", meta.name
        )));
    }
    Ok(())
}
