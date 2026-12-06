//! `expand[]` (spec 9.2, Expansion): the query forms, and the world's errors as 400s.

use ductkit_stripe_world::{ExpandError, ExpandTree, ObjectType};

use crate::api::error::ApiError;

/// Decoded query pairs.
type Pairs = Vec<(String, String)>;

/// Splits the `expand` values off the decoded query pairs: `expand[]=a` and `expand[0]=a`
/// are values, in request order; a bare `expand=a` is a 400. The other pairs are returned
/// as they came.
pub(crate) fn split(pairs: Pairs) -> Result<(Vec<String>, Pairs), ApiError> {
    let mut paths = Vec::new();
    let mut rest = Vec::new();
    for (key, value) in pairs {
        if key == "expand" {
            return Err(ApiError::invalid_value(
                "expand",
                "Invalid array: expand must be given as expand[]=<path>.".to_string(),
            ));
        }
        match key.strip_prefix("expand[") {
            None => rest.push((key, value)),
            Some(index) => {
                let index = index
                    .strip_suffix(']')
                    .filter(|i| i.bytes().all(|b| b.is_ascii_digit()));
                if index.is_none() {
                    return Err(ApiError::invalid_value(
                        "expand",
                        format!("Invalid array: {key} is not expand[] or expand[<index>]."),
                    ));
                }
                paths.push(value);
            }
        }
    }
    Ok((paths, rest))
}

/// The tree for `paths` on an object (or, with `list`, the items of a list) of type `ty`.
pub(crate) fn tree(ty: ObjectType, paths: &[String], list: bool) -> Result<ExpandTree, ApiError> {
    ExpandTree::parse(ty, paths, list).map_err(|e| match e {
        ExpandError::Unknown(path) if list && !path.starts_with("data.") => {
            ApiError::invalid_value(
                "expand",
                format!("Invalid expand path: {path}. Paths on a list start with `data.`."),
            )
        }
        ExpandError::Unknown(path) => ApiError::invalid_value(
            "expand",
            format!("Invalid expand path: {path}. It is not an expandable field here."),
        ),
        ExpandError::TooDeep(path) => ApiError::invalid_value(
            "expand",
            format!("Invalid expand path: {path}. You cannot expand more than 4 levels deep."),
        ),
    })
}
