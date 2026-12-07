//! The account flows (spec 5.2): an account connects to the platform, or disconnects from
//! it. Both run in the platform's scope, whose object the account is, and announce it with
//! the `account.application.*` event of the account's own scope (calibration A.35: the
//! event's object is the platform's application; it has no thin twin).

use super::{Ev, FlowDecl, FlowError, Request, Run, StepDecl};
use crate::events::Subject;
use crate::id::{AccountId, new_id};
use crate::registry::ObjectType;
use crate::tags::Tag;
use crate::truth::Origin;
use crate::types::account::Account;
use crate::write::Announce;

pub(crate) static CONNECT_ACCOUNT: FlowDecl = FlowDecl {
    name: "connect_account",
    steps: &[StepDecl {
        name: "connect",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::One(AUTHORIZED)],
        tag: Tag::Calibrated("A.35"),
        otherwise: &[],
    }],
};

pub(crate) static DISCONNECT_ACCOUNT: FlowDecl = FlowDecl {
    name: "disconnect_account",
    steps: &[StepDecl {
        name: "disconnect",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::One(DEAUTHORIZED)],
        tag: Tag::Calibrated("A.35"),
        otherwise: &[],
    }],
};

const AUTHORIZED: &str = "account.application.authorized";
const DEAUTHORIZED: &str = "account.application.deauthorized";

/// A new account: `acct_` and 16 alphanumerics from the platform's `ids/account` stream,
/// never the ID of an account the world has or had (a reconnect is a new account). The
/// scope starts at once: its generator draws from now.
pub(crate) fn connect(run: &mut Run) -> Result<AccountId, FlowError> {
    let id = loop {
        let id = new_id(run.rng("ids/account"), "acct_", 16);
        if !run.world.scopes.iter().any(|s| s.as_str() == id) {
            break AccountId::parse(&id).expect("acct_ and 16 alphanumerics is an account ID");
        }
    };
    // The how-manieth account, for its fixed values.
    let n = run.world.scopes.len();
    let account = Account {
        id: id.as_str().to_owned(),
        created: run.now(),
        email: Some(format!("owner{n}@example.com")),
        country: "US".to_owned(),
        business_name: Some(format!("Connected business {n}")),
    };
    run.step(1, |s| {
        s.create(id.as_str().to_owned(), account, Announce::ScopeEvent);
        s.emit_in(&id, AUTHORIZED, Subject::Application);
    });
    run.world.add_scope(id.clone());
    Ok(id)
}

/// Disconnects a connected account: its account object is deleted, its generator and
/// queued tasks are dropped, and its objects stay. The platform, an unknown account and
/// one already disconnected are refused before anything is written.
pub(crate) fn disconnect(run: &mut Run, id: &AccountId) -> Result<(), FlowError> {
    let world = &run.world;
    if id == world.platform() {
        return Err(FlowError::Refused("the platform cannot disconnect itself"));
    }
    let rank = world
        .scopes
        .iter()
        .position(|s| s == id)
        .ok_or_else(|| FlowError::UnknownScope(id.clone()))?;
    if !world.connected[rank] {
        return Err(FlowError::Disconnected(id.clone()));
    }
    run.step(1, |s| {
        s.delete(ObjectType::Account, id.as_str(), Announce::ScopeEvent);
        s.emit_in(id, DEAUTHORIZED, Subject::Application);
    });
    run.world.drop_scope(rank);
    Ok(())
}
