//! `expand[]` (spec 9.2, Expansion): the query forms, and the world's errors as 400s.

use ductkit_stripe_world::{ExpandError, ExpandTree, LineItemExpand, ObjectType};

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

/// What `paths` expand on each item of the sub-list of a Checkout session's line items.
/// Each path is `data.price` (the price is always whole) or a path below it, such as
/// `data.price.product`, or `data.discounts` or `data.taxes` (each an includable list), or a
/// path below one of these two.
/// A path below `data.` that names no field of an item is refused as Stripe refuses it
/// (calibration T.28). Other paths are refused as `tree` refuses them.
pub(crate) fn line_items_tree(paths: &[String]) -> Result<LineItemExpand, ApiError> {
    let mut expand = LineItemExpand::default();
    let mut below = Vec::new();
    for path in paths {
        let Some(rest) = path.strip_prefix("data.") else {
            return Err(unknown(path, true));
        };
        if rest.split('.').count() > MAX_DEPTH {
            return Err(too_deep(path));
        }
        // The first segment names the field; a path below `discounts` or `taxes` is
        // accepted and expands nothing, as the lists are empty (the session judges it so).
        let (field, sub) = match rest.split_once('.') {
            Some((field, sub)) => (field, Some(sub)),
            None => (rest, None),
        };
        match (field, sub) {
            ("discounts", _) => expand.discounts = true,
            ("taxes", _) => expand.taxes = true,
            ("price", None) => {}
            ("price", Some(sub)) => below.push(sub.to_owned()),
            _ => return Err(not_expandable(path)),
        }
    }
    expand.price = ExpandTree::parse(ObjectType::Price, &below, false).map_err(|e| match e {
        ExpandError::Unknown(sub) => unknown(&format!("data.price.{sub}"), true),
        ExpandError::TooDeep(sub) => too_deep(&format!("data.price.{sub}")),
    })?;
    Ok(expand)
}

/// Stripe expands at most this many levels, counted after a list's `data.`.
const MAX_DEPTH: usize = 4;

/// Stripe's error on the line items sub-list for a path that names no field of an item
/// (calibration T.28): 400 with no code and no param.
fn not_expandable(path: &str) -> ApiError {
    ApiError::invalid_request(
        axum::http::StatusCode::BAD_REQUEST,
        format!("This property cannot be expanded ({path})."),
    )
}

/// The error for a path that names no expandable field.
fn unknown(path: &str, list: bool) -> ApiError {
    if list && !path.starts_with("data.") {
        return ApiError::invalid_value(
            "expand",
            format!("Invalid expand path: {path}. Paths on a list start with `data.`."),
        );
    }
    ApiError::invalid_value(
        "expand",
        format!("Invalid expand path: {path}. It is not an expandable field here."),
    )
}

/// The error for a path more than `MAX_DEPTH` levels deep.
fn too_deep(path: &str) -> ApiError {
    ApiError::invalid_value(
        "expand",
        format!("Invalid expand path: {path}. You cannot expand more than 4 levels deep."),
    )
}

/// The tree for `paths` on an object (or, with `list`, the items of a list) of type `ty`.
pub(crate) fn tree(ty: ObjectType, paths: &[String], list: bool) -> Result<ExpandTree, ApiError> {
    ExpandTree::parse(ty, paths, list).map_err(|e| match e {
        ExpandError::Unknown(path) => unknown(&path, list),
        ExpandError::TooDeep(path) => too_deep(&path),
    })
}
