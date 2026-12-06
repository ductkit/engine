//! Rendering (spec 7.3): an internal object, read through a view, to the Stripe JSON of the
//! view's API version. Each type's `render.rs` holds one renderer per distinct shape.

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use serde_json::Value;

use crate::registry::{DeleteStyle, ExpandPath, Object, ObjectType, descriptor};
use crate::types::{customer, price, product};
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
        ExpandTree::parse_with(|ty| descriptor(ty).expand, ty, paths, list)
    }

    /// `parse`, with each type's expand paths read from `expand_of`. Where two of a type's
    /// paths match (`a` and `a.b`), the longer one is taken.
    fn parse_with(
        expand_of: impl Fn(ObjectType) -> &'static [ExpandPath],
        ty: ObjectType,
        paths: &[String],
        list: bool,
    ) -> Result<ExpandTree, ExpandError> {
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
                let (step, len) = expand_of(ty)
                    .iter()
                    .map(|e| (e, e.path.split('.').collect::<Vec<_>>()))
                    .filter(|(_, p)| segments[i..].starts_with(p))
                    .map(|(e, p)| (e, p.len()))
                    .max_by_key(|&(_, len)| len)
                    .ok_or_else(unknown)?;
                i += len;
                node = node.children.entry(step.path.to_owned()).or_default();
                // A field the mock never sets: nothing further to check or expand.
                let Some(target) = step.target else { break };
                ty = target;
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
        Object::Product(p) => product::render::render(view, p, expand),
        Object::Price(p) => price::render::render(view, p, expand),
    }
}

/// The `deleted: true` stub of the object; `None` unless its type deletes to a stub.
pub fn render_deleted(view: &View, obj: &Obj) -> Option<Value> {
    if descriptor(obj.key().ty).delete != DeleteStyle::Stub {
        return None;
    }
    Some(match obj.state() {
        Object::Customer(c) => customer::render::render_deleted(view, c),
        Object::Product(_) | Object::Price(_) => {
            unreachable!("products answer 404 once deleted; prices are never deleted")
        }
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
        ObjectType::Product => product::fields::field_presence(version),
        ObjectType::Price => price::fields::field_presence(version),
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

    /// Synthetic expand tables, with object types standing in for made-up types: a customer
    /// has `a` (to a product), `a.b` (to a price) and `x` (to itself); then
    /// product `c` → subscription `d` → invoice `e` → charge `f` → refund.
    fn synthetic(ty: ObjectType) -> &'static [ExpandPath] {
        use ObjectType::*;
        const fn p(path: &'static str, target: ObjectType) -> ExpandPath {
            ExpandPath {
                path,
                target: Some(target),
            }
        }
        static CUSTOMER: [ExpandPath; 3] = [p("a", Product), p("a.b", Price), p("x", Customer)];
        static PRODUCT: [ExpandPath; 1] = [p("c", Subscription)];
        static SUBSCRIPTION: [ExpandPath; 1] = [p("d", Invoice)];
        static INVOICE: [ExpandPath; 1] = [p("e", Charge)];
        static CHARGE: [ExpandPath; 1] = [p("f", Refund)];
        match ty {
            Customer => &CUSTOMER,
            Product => &PRODUCT,
            Subscription => &SUBSCRIPTION,
            Invoice => &INVOICE,
            Charge => &CHARGE,
            _ => &[],
        }
    }

    fn parse_synthetic(paths: &[&str], list: bool) -> Result<ExpandTree, ExpandError> {
        let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
        ExpandTree::parse_with(synthetic, ObjectType::Customer, &paths, list)
    }

    /// The tree's paths, each as its nodes' keys joined by `/`, depth first.
    fn flatten(tree: &ExpandTree) -> Vec<String> {
        let mut out = Vec::new();
        for (key, child) in &tree.children {
            out.push(key.clone());
            out.extend(flatten(child).into_iter().map(|p| format!("{key}/{p}")));
        }
        out
    }

    #[test]
    fn a_none_target_is_accepted_with_any_nested_path() {
        use ObjectType::*;
        static OWNER: [ExpandPath; 1] = [ExpandPath {
            path: "gone",
            target: None,
        }];
        let of =
            |ty: ObjectType| -> &'static [ExpandPath] { if ty == Customer { &OWNER } else { &[] } };
        let parse = |paths: &[&str], list: bool| {
            let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
            ExpandTree::parse_with(of, Customer, &paths, list)
        };
        // One segment.
        let tree = parse(&["gone"], false).unwrap();
        assert_eq!(tree.child("gone"), Some(&ExpandTree::default()));
        // Nested segments are not checked.
        let tree = parse(&["gone.anything.at_all"], false).unwrap();
        assert_eq!(flatten(&tree), ["gone"]);
        let tree = parse(&["data.gone.x"], true).unwrap();
        assert_eq!(flatten(&tree), ["gone"]);
        // The depth limit still applies.
        assert_eq!(
            parse(&["gone.a.b.c.d"], false),
            Err(ExpandError::TooDeep("gone.a.b.c.d".to_owned()))
        );
        // Other names stay unknown.
        assert_eq!(
            parse(&["other"], false),
            Err(ExpandError::Unknown("other".to_owned()))
        );
    }

    #[test]
    fn a_single_segment_path_parses() {
        let tree = parse_synthetic(&["x"], false).unwrap();
        assert_eq!(flatten(&tree), ["x"]);
        assert_eq!(tree.child("x"), Some(&ExpandTree::default()));
        assert_eq!(tree.child("a"), None);
    }

    #[test]
    fn a_multi_segment_descriptor_path_is_one_node() {
        // `a.b` is one descriptor path; it wins over its prefix `a`.
        let tree = parse_synthetic(&["a.b"], false).unwrap();
        assert_eq!(flatten(&tree), ["a.b"]);
        assert!(tree.child("a.b").is_some());
        assert!(tree.child("a").is_none());
    }

    #[test]
    fn paths_follow_the_target_type() {
        let tree = parse_synthetic(&["a.c"], false).unwrap();
        assert_eq!(flatten(&tree), ["a", "a/c"]);
        let a = tree.child("a").unwrap();
        assert_eq!(a.child("c"), Some(&ExpandTree::default()));
        assert_eq!(a.child("b"), None);
        // `c` belongs to the product, not the customer.
        assert_eq!(
            parse_synthetic(&["c"], false),
            Err(ExpandError::Unknown("c".to_owned()))
        );
        // `x` targets the customer itself, so it nests.
        let tree = parse_synthetic(&["x.x.a"], false).unwrap();
        assert_eq!(flatten(&tree), ["x", "x/x", "x/x/a"]);
    }

    #[test]
    fn paths_sharing_a_prefix_merge() {
        let tree = parse_synthetic(&["a.c.d", "a", "a.c", "x", "a.b"], false).unwrap();
        assert_eq!(flatten(&tree), ["a", "a/c", "a/c/d", "a.b", "x"]);
    }

    #[test]
    fn list_paths_need_the_data_prefix() {
        let tree = parse_synthetic(&["data.a.c", "data.x"], true).unwrap();
        assert_eq!(flatten(&tree), ["a", "a/c", "x"]);
        assert_eq!(
            parse_synthetic(&["a"], true),
            Err(ExpandError::Unknown("a".to_owned()))
        );
        // Outside a list, `data` is an ordinary (here unknown) segment.
        assert_eq!(
            parse_synthetic(&["data.a"], false),
            Err(ExpandError::Unknown("data.a".to_owned()))
        );
    }

    #[test]
    fn four_levels_parse_and_five_are_too_deep() {
        let tree = parse_synthetic(&["a.c.d.e"], false).unwrap();
        assert_eq!(flatten(&tree), ["a", "a/c", "a/c/d", "a/c/d/e"]);
        let tree = parse_synthetic(&["data.a.c.d.e"], true).unwrap();
        assert_eq!(flatten(&tree).len(), 4);
        for (path, list) in [("a.c.d.e.f", false), ("data.a.c.d.e.f", true)] {
            assert_eq!(
                parse_synthetic(&[path], list),
                Err(ExpandError::TooDeep(path.to_owned()))
            );
        }
    }
}
