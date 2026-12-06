//! Rendering (spec 7.3): an internal object, read through a view, to the Stripe JSON of the
//! view's API version. Each type's `render.rs` holds one renderer per distinct shape.

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use serde_json::Value;

use crate::registry::{DeleteStyle, Object, ObjectType, descriptor};
use crate::types::customer;
use crate::view::{Obj, View};

/// Stripe expands at most this many levels.
const MAX_DEPTH: usize = 4;

/// The `expand[]` paths of one request, as a tree keyed by the type's expand paths.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct ExpandTree {
    children: BTreeMap<String, ExpandTree>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ExpandError {
    /// The path names no expandable field.
    Unknown(String),
    /// The path is more than four levels deep.
    TooDeep(String),
}

impl ExpandTree {
    /// Parses `expand[]` values for an object of type `ty`. With `list`, the paths are for
    /// a list response and must start with `data.`. Depth counts the dot-separated segments
    /// after any `data.`.
    pub fn parse(ty: ObjectType, paths: &[String], list: bool) -> Result<ExpandTree, ExpandError> {
        let mut tree = ExpandTree::default();
        for path in paths {
            let unknown = || ExpandError::Unknown(path.clone());
            let rest = if list {
                path.strip_prefix("data.").ok_or_else(unknown)?
            } else {
                path.as_str()
            };
            let segments: Vec<&str> = rest.split('.').collect();
            if segments.len() > MAX_DEPTH {
                return Err(ExpandError::TooDeep(path.clone()));
            }
            let (mut node, mut ty, mut i) = (&mut tree, ty, 0);
            while i < segments.len() {
                let step = descriptor(ty)
                    .expand
                    .iter()
                    .find(|e| segments[i..].starts_with(&e.path.split('.').collect::<Vec<_>>()))
                    .ok_or_else(unknown)?;
                i += step.path.split('.').count();
                node = node.children.entry(step.path.to_owned()).or_default();
                ty = step.target;
            }
        }
        Ok(tree)
    }

    /// The subtree for the expand path `field`, if the request expands it.
    pub fn child(&self, field: &str) -> Option<&ExpandTree> {
        self.children.get(field)
    }
}

/// The object as the view's API version renders it.
pub fn render(view: &View, obj: &Obj, expand: &ExpandTree) -> Value {
    match obj.state() {
        Object::Customer(c) => customer::render::render(view, c, expand),
    }
}

/// The `deleted: true` stub of the object; `None` unless its type deletes to a stub.
pub fn render_deleted(view: &View, obj: &Obj) -> Option<Value> {
    if descriptor(obj.key().ty).delete != DeleteStyle::Stub {
        return None;
    }
    Some(match obj.state() {
        Object::Customer(c) => customer::render::render_deleted(view, c),
    })
}

/// Whether the default rendering (nothing expanded or included) carries a field.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Presence {
    /// Present, with a value.
    Present,
    /// Present, with value `null`.
    Null,
    Absent,
}

/// Every field of the type's schema at `version`, with its presence (spec 13.2).
pub fn field_presence(ty: ObjectType, version: ApiVersion) -> &'static [(&'static str, Presence)] {
    match ty {
        ObjectType::Customer => customer::fields::field_presence(version),
        _ => panic!("object type {ty:?} has no renderer yet"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(paths: &[&str], list: bool) -> Result<ExpandTree, ExpandError> {
        let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
        ExpandTree::parse(ObjectType::Customer, &paths, list)
    }

    #[test]
    fn no_paths_parse_to_the_empty_tree() {
        assert_eq!(parse(&[], false), Ok(ExpandTree::default()));
        assert_eq!(parse(&[], true), Ok(ExpandTree::default()));
        assert!(ExpandTree::default().child("customer").is_none());
    }

    #[test]
    fn unknown_paths_are_rejected() {
        let unknown = |p: &str| Err(ExpandError::Unknown(p.to_owned()));
        assert_eq!(parse(&["discount"], false), unknown("discount"));
        assert_eq!(parse(&[""], false), unknown(""));
        // A list's paths must start with `data.`.
        assert_eq!(parse(&["discount"], true), unknown("discount"));
        assert_eq!(parse(&["data"], true), unknown("data"));
        assert_eq!(parse(&["data.discount"], true), unknown("data.discount"));
    }

    #[test]
    fn paths_deeper_than_four_levels_are_rejected() {
        let deep = "a.b.c.d.e";
        assert_eq!(
            parse(&[deep], false),
            Err(ExpandError::TooDeep(deep.to_owned()))
        );
        let deep = "data.a.b.c.d.e";
        assert_eq!(
            parse(&[deep], true),
            Err(ExpandError::TooDeep(deep.to_owned()))
        );
        // Four levels pass the depth check and fail on the first unknown segment.
        assert_eq!(
            parse(&["a.b.c.d"], false),
            Err(ExpandError::Unknown("a.b.c.d".to_owned()))
        );
    }
}
