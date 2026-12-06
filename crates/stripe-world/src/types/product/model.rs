//! The internal product.

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Product {
    pub id: String,
    pub created: SimTime,
    /// When the product last changed.
    pub updated: SimTime,
    pub name: String,
    /// `false` once archived; an archived product stays listed.
    pub active: bool,
}

impl From<Product> for Object {
    fn from(p: Product) -> Object {
        Object::Product(p)
    }
}

impl Model for Product {
    const TYPE: ObjectType = ObjectType::Product;

    fn of(o: &Object) -> Option<&Product> {
        match o {
            Object::Product(p) => Some(p),
            _ => None,
        }
    }
}
