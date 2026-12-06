//! Expandable references: an ID, or the expanded object.

use serde::{Deserialize, Serialize};

/// A field that holds an object's ID, or the object itself when the request expanded it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum Expandable<T> {
    Id(String),
    Object(Box<T>),
}
