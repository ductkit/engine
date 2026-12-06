//! One module per object type: its internal model and its descriptor (spec 6.2).

pub(crate) mod customer;
pub(crate) mod price;
pub(crate) mod product;

/// A boolean list filter value; `None` for anything but `true` and `false`.
pub(crate) fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
