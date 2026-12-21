//! Authorization, and the directory of users it applies to.
//!
//! The kernel knows who exists and what they may do. How someone proves who
//! they are (passwords, tokens, single sign-on) is not the kernel's
//! business: an [`Authenticator`] supplied by a module turns a credential
//! into an [`Actor`].
//!
//! - `actor`: the actor, its rules, and every permission check.
//! - `access`: what an actor could do, described for an interface.
//! - `directory`: the users, and loading an actor from their roles.
//! - `client`: persons and service principals, and client policies.

mod access;
mod actor;
mod client;
mod delegate;
mod directory;

pub use access::{Access, EntityAccess, FieldReach};
pub use actor::{
    Actor, Effect, FieldAccess, Grant, PermissionRule, Reach, RowScope, Target, TokenRef,
};
pub use actor::permission_matches;
pub use client::{
    ClientPolicy, Gate, Permit, Principal, PrincipalKind, Refusal, TRUSTED_PROXIES,
    check_command_pattern, command_matches, parse_trusted_proxies,
};
pub use directory::{Authenticator, User, create_user, load_actor};
