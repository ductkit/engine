//! The internal account.

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

/// A connected account: what the mock keeps of it. Rendered as a Standard account.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Account {
    pub id: String,
    pub created: SimTime,
    pub email: Option<String>,
    /// A two-letter country code.
    pub country: String,
    pub business_name: Option<String>,
}

impl From<Account> for Object {
    fn from(a: Account) -> Object {
        Object::Account(a)
    }
}

impl Model for Account {
    const TYPE: ObjectType = ObjectType::Account;

    fn of(o: &Object) -> Option<&Account> {
        match o {
            Object::Account(a) => Some(a),
            _ => None,
        }
    }
}
