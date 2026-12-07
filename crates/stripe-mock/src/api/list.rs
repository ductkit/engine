//! List parameters and paging (spec 9.2, Lists).
//!
//! - Newest first by creation ordinal (calibration H.1).
//! - `limit` defaults to 10 and is clamped to 1..=100 (H.1; the clamp is assumed).
//! - `starting_after` / `ending_before` name any object of the type, deleted ones included
//!   (H.4); one naming nothing is 404 `resource_missing` (E.3). The cursor object itself is
//!   never listed; `ending_before` gives the page just before the cursor, newest first.
//! - `created[gt|gte|lt|lte]` on lists whose descriptor says so (`ListEndpoint::created`),
//!   or through a descriptor filter named `created` that reads another field (invoice items'
//!   `date`); the descriptor's filters; any other parameter is 400 `parameter_unknown`. Only
//!   live objects that pass every filter are listed, default-visible ones unless a filter of
//!   the descriptor's `default_unless` is given (subscriptions' `status`, H.3): deleted ones
//!   leave lists, archived ones stay (H.2).
//! - A list that serves an embedded list (`/v1/subscription_items?subscription=`) is in that
//!   list's order; a sub-list (`/v1/invoices/{id}/lines`) is in its declared order.
//! - A child list (a sub-list, or a list requiring its parent's parameter) of a parent that
//!   does not exist is 404 `resource_missing` on the parent, `param` the parameter or, for a
//!   sub-list, the parent's object (T.8). Its cursor must name a child of the same parent.
//! - A cursor is a position, not a membership test: it may name an object that no longer
//!   passes the list's filters or default view (a subscription canceled while it is the
//!   cursor), and, in a list confined by a filter (`SubList::by`, a lookup), one that was a
//!   member at any version the view sees but left (a card detached between pages); the page
//!   continues from where it sorts (assumed, by analogy with H.4's deleted cursor). One that
//!   was never a member (a card of another customer, a refund of another charge) is 404, as
//!   one naming nothing. Telling the two apart reads the cursor object's own versions
//!   (`View::versions`), never the whole log.

use ductkit_stripe_world::{
    DeepFilter, Found, Obj, ObjectType, Order, SubList, TypeDescriptor, View, World, descriptor,
};

use crate::api::error::ApiError;

/// The longest cursor accepted.
const MAX_CURSOR: usize = 255;
const DEFAULT_LIMIT: i64 = 10;

/// A cursor: which parameter, and the ID it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Cursor {
    StartingAfter(String),
    EndingBefore(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Created {
    gt: Option<i64>,
    gte: Option<i64>,
    lt: Option<i64>,
    lte: Option<i64>,
}

impl Created {
    pub(crate) fn matches(&self, t: i64) -> bool {
        self.gt.is_none_or(|v| t > v)
            && self.gte.is_none_or(|v| t >= v)
            && self.lt.is_none_or(|v| t < v)
            && self.lte.is_none_or(|v| t <= v)
    }

    pub(crate) fn is_empty(&self) -> bool {
        *self == Created::default()
    }
}

/// The parsed parameters of one list request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListParams {
    pub(crate) limit: usize,
    pub(crate) cursor: Option<Cursor>,
    pub(crate) created: Created,
    /// The descriptor's filters, in request order.
    pub(crate) filters: Vec<(String, String)>,
}

/// The pairs of a raw query string, decoded.
pub(crate) fn decode(query: Option<&str>) -> Vec<(String, String)> {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

/// The parameters every list takes: `limit`, the cursors, and `created` on a list whose
/// items have it.
#[derive(Default)]
pub(crate) struct Paging {
    limit: Option<i64>,
    after: Option<String>,
    before: Option<String>,
    created: Created,
}

impl Paging {
    /// Takes `key` = `value` if it is a paging parameter (`created` and `created[..]` only
    /// `with_created`):
    /// `Ok(true)` if taken, `Ok(false)` if `key` is no paging parameter.
    pub(crate) fn take(
        &mut self,
        key: &str,
        value: &str,
        with_created: bool,
    ) -> Result<bool, ApiError> {
        let integer = || {
            value
                .parse::<i64>()
                .map_err(|_| ApiError::invalid_integer(key, value))
        };
        match key {
            "limit" => self.limit = Some(integer()?),
            "starting_after" => self.after = Some(cursor(key, value)?),
            "ending_before" => self.before = Some(cursor(key, value)?),
            // A bare integer means equality (calibration T.13; the specs type `created` as
            // an integer or a range object). Every bound given is kept, whatever the order:
            // a lower bound raises the lower bound, an upper one lowers the upper.
            "created" if with_created => {
                let t = integer()?;
                raise(&mut self.created.gte, t);
                lower(&mut self.created.lte, t);
            }
            "created[gt]" if with_created => raise(&mut self.created.gt, integer()?),
            "created[gte]" if with_created => raise(&mut self.created.gte, integer()?),
            "created[lt]" if with_created => lower(&mut self.created.lt, integer()?),
            "created[lte]" if with_created => lower(&mut self.created.lte, integer()?),
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The clamped limit, the one cursor and the `created` bounds.
    pub(crate) fn finish(self) -> Result<(usize, Option<Cursor>, Created), ApiError> {
        let cursor = match (self.after, self.before) {
            (Some(_), Some(_)) => {
                return Err(ApiError::invalid_value(
                    "ending_before",
                    "You may only specify one of these parameters: starting_after, ending_before."
                        .to_string(),
                ));
            }
            (Some(id), None) => Some(Cursor::StartingAfter(id)),
            (None, Some(id)) => Some(Cursor::EndingBefore(id)),
            (None, None) => None,
        };
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, 100) as usize;
        Ok((limit, cursor, self.created))
    }
}

impl Cursor {
    /// The parameter and the ID it names.
    pub(crate) fn param_and_id(&self) -> (&'static str, &str) {
        match self {
            Cursor::StartingAfter(id) => ("starting_after", id),
            Cursor::EndingBefore(id) => ("ending_before", id),
        }
    }
}

impl ListParams {
    /// Parses the query of the list of `d`'s type.
    pub(crate) fn parse(
        d: &TypeDescriptor,
        pairs: &[(String, String)],
    ) -> Result<ListParams, ApiError> {
        let (required, created, deep) = match &d.list {
            Some(list) => (list.required, list.created, list.deep),
            None => (&[][..], false, &[][..]),
        };
        ListParams::parse_with(d, d.filters, deep, required, created, pairs)
    }

    /// Parses the query of the sub-list `sub` of `d`'s type: its own filters, none
    /// required, no `created`.
    pub(crate) fn parse_sub(
        d: &TypeDescriptor,
        sub: &SubList,
        pairs: &[(String, String)],
    ) -> Result<ListParams, ApiError> {
        ListParams::parse_with(d, sub.filters, &[], &[], false, pairs)
    }

    fn parse_with(
        d: &TypeDescriptor,
        filters_taken: &[&str],
        deep: &[DeepFilter],
        required: &[&str],
        created: bool,
        pairs: &[(String, String)],
    ) -> Result<ListParams, ApiError> {
        let mut paging = Paging::default();
        let mut filters = Vec::new();
        for (key, value) in pairs {
            if paging.take(key, value, created)? {
                continue;
            }
            match key.as_str() {
                k if filters_taken.contains(&filter_name(k, deep)) => {
                    // Judged before any object is read, so an empty list refuses it too.
                    if !(d.filter_value)(key, value) {
                        return Err(bad_filter_value(key, value));
                    }
                    filters.push((key.clone(), value.clone()));
                }
                // Unknown, or listed by the spec but not implemented: never ignored.
                _ => return Err(ApiError::parameter_unknown(key)),
            }
        }
        for required in required {
            if !filters.iter().any(|(k, _)| k == required) {
                return Err(ApiError::parameter_missing(required));
            }
        }
        // A deep-object filter given any key needs its required keys (`payment[type]`).
        for f in deep {
            let given = |key: &str| {
                filters
                    .iter()
                    .any(|(k, _)| *k == format!("{}[{key}]", f.name))
            };
            if f.keys.iter().any(|k| given(k))
                && let Some(key) = f.required.iter().find(|k| !given(k))
            {
                return Err(ApiError::parameter_missing(&format!("{}[{key}]", f.name)));
            }
        }
        let (limit, cursor, created) = paging.finish()?;
        Ok(ListParams {
            limit,
            cursor,
            created,
            filters,
        })
    }
}

/// The descriptor filter a query key names: `created[gt]` names the filter `created`, and
/// `payment[type]` the deep-object filter `payment` when `type` is one of its keys. Any other
/// key with a sub-key names itself, which no filter is: a parameter the spec does not have
/// (`status[x]`) is unknown.
fn filter_name<'k>(key: &'k str, deep: &[DeepFilter]) -> &'k str {
    let Some((name, rest)) = key.split_once('[') else {
        return key;
    };
    if name == "created" {
        return name;
    }
    let sub = rest.strip_suffix(']');
    match deep.iter().find(|f| f.name == name) {
        Some(f) if sub.is_some_and(|sub| f.keys.contains(&sub)) => name,
        _ => key,
    }
}

fn bad_filter_value(param: &str, value: &str) -> ApiError {
    ApiError::invalid_value(param, format!("Invalid value for {param}: '{value}'"))
}

fn cursor(param: &str, value: &str) -> Result<String, ApiError> {
    if value.len() > MAX_CURSOR {
        return Err(ApiError::invalid_value(
            param,
            format!("Invalid {param}: must be at most {MAX_CURSOR} characters long."),
        ));
    }
    Ok(value.to_string())
}

/// The one object a list is confined to: a sub-list's path parent, a list's required parent
/// parameter (`/v1/subscription_items?subscription=`), or a parameter that must name an
/// existing object (`ListEndpoint::lookups`).
#[derive(Clone, Copy)]
pub(crate) struct ParentScope<'a> {
    pub(crate) ty: ObjectType,
    pub(crate) id: &'a str,
    /// What an error names: the parameter, or for a sub-list the parent's object.
    pub(crate) param: &'a str,
    /// How a listed object belongs to it: through the list filter `by` (`SubList::by`), or,
    /// when `None`, as its child.
    pub(crate) by: Option<&'a str>,
}

impl ParentScope<'_> {
    /// 404 `resource_missing` on the parent unless `view` sees it live (calibration T.8).
    pub(crate) fn check(&self, view: &View) -> Result<(), ApiError> {
        match view.find(self.ty, self.id) {
            Some(Found::Live(_)) => Ok(()),
            Some(Found::Deleted(_)) | None => Err(ApiError::resource_missing(
                descriptor(self.ty).object,
                self.id,
                self.param,
            )),
        }
    }
}

/// One page of the list of `d`'s type as `view` sees it, in the list's order, and
/// `has_more`. A list that requires its parent's parameter is confined to that parent; a
/// lookup parameter naming no live object is 404 (`ListEndpoint::lookups`).
pub(crate) fn page<'w>(
    world: &'w World,
    view: &View<'w>,
    d: &TypeDescriptor,
    p: &ListParams,
) -> Result<(Vec<Obj<'w>>, bool), ApiError> {
    let scope = match (&d.parent, &d.list) {
        (Some(parent), Some(list)) if list.required.contains(&parent.field) => p
            .filters
            .iter()
            .find(|(k, _)| k == parent.field)
            .map(|(_, id)| ParentScope {
                ty: parent.ty,
                id,
                param: parent.field,
                by: None,
            }),
        _ => None,
    };
    let lookups = d.list.iter().flat_map(|l| l.lookups).flat_map(|lookup| {
        p.filters
            .iter()
            .filter(|(k, _)| k == lookup.param)
            .map(|(_, id)| ParentScope {
                ty: lookup.ty,
                id,
                param: lookup.param,
                by: Some(lookup.param),
            })
    });
    let scopes: Vec<ParentScope> = scope.into_iter().chain(lookups).collect();
    for scope in &scopes {
        scope.check(view)?;
    }
    page_of(
        world,
        view,
        d,
        p,
        view.all(d.ty),
        d.list_order(&p.filters),
        &scopes,
    )
}

/// One page of `objs` (all live objects of `d`'s type that the list may show, in creation
/// order), listed in `order`, and `has_more`. Within `scopes`, a cursor naming an object
/// outside any of them (a child of another parent, a refund of another charge) is refused as
/// one naming nothing.
pub(crate) fn page_of<'w>(
    world: &'w World,
    view: &View<'w>,
    d: &TypeDescriptor,
    p: &ListParams,
    objs: Vec<Obj<'w>>,
    order: Order,
    scopes: &[ParentScope],
) -> Result<(Vec<Obj<'w>>, bool), ApiError> {
    // `cut` takes the list in descending key order: oldest first is descending negated.
    let key = |o: &Obj| {
        let ordinal = i128::from(o.created_ordinal());
        match order {
            Order::NewestFirst => ordinal,
            Order::CreationAsc => -ordinal,
        }
    };
    let bound = match &p.cursor {
        None => None,
        Some(c) => {
            let (param, id) = c.param_and_id();
            let found = view
                .find(d.ty, id)
                .ok_or_else(|| ApiError::resource_missing(d.object, id, param))?;
            let (Found::Live(obj) | Found::Deleted(obj)) = found;
            for scope in scopes {
                let within = match scope.by {
                    // Ever a member, as far as the view sees: a member that left the list
                    // (a card detached between two pages) is still a position.
                    Some(by) => view
                        .versions(d.ty, id)
                        .iter()
                        .any(|v| v.passes(view, by, scope.id) == Some(true)),
                    None => world
                        .parent_of(&obj.key())
                        .is_some_and(|k| k.ty == scope.ty && k.id == scope.id),
                };
                if !within {
                    return Err(ApiError::resource_missing(d.object, id, param));
                }
            }
            Some((c, key(&obj)))
        }
    };
    let defaults = !p
        .filters
        .iter()
        .any(|(k, _)| d.default_unless.contains(&k.as_str()));
    let mut listed = Vec::new();
    for obj in objs {
        if defaults && !obj.default_visible() {
            continue;
        }
        let mut pass = true;
        for (param, value) in &p.filters {
            match obj.passes(view, param, value) {
                Some(ok) => pass &= ok,
                // `filter_value` accepted it at parse time; the two share their parsing.
                None => return Err(bad_filter_value(param, value)),
            }
        }
        if pass && !p.created.is_empty() && !p.created.matches(created_at(world, &obj)) {
            pass = false;
        }
        if pass {
            listed.push(obj);
        }
    }
    // `objs` is in creation order.
    if order == Order::NewestFirst {
        listed.reverse();
    }
    Ok(cut(listed, key, bound, p.limit))
}

/// One page of `listed`, which is in `key` descending order (newest first, or oldest first
/// with a negated key), and `has_more`: after the
/// cursor's item, whose key is `bound`, or before it; or from the front without a cursor.
/// The cursor's item itself is never on the page.
pub(crate) fn cut<T, K: Ord>(
    mut listed: Vec<T>,
    key: impl Fn(&T) -> K,
    bound: Option<(&Cursor, K)>,
    limit: usize,
) -> (Vec<T>, bool) {
    match bound {
        Some((Cursor::EndingBefore(_), c)) => {
            listed.retain(|o| key(o) > c);
            let has_more = listed.len() > limit;
            let from = listed.len().saturating_sub(limit);
            (listed.split_off(from), has_more)
        }
        Some((Cursor::StartingAfter(_), c)) => {
            listed.retain(|o| key(o) < c);
            take_front(listed, limit)
        }
        None => take_front(listed, limit),
    }
}

fn take_front<T>(mut listed: Vec<T>, limit: usize) -> (Vec<T>, bool) {
    let has_more = listed.len() > limit;
    listed.truncate(limit);
    (listed, has_more)
}

/// The object's `created`: the time of its creation entry, in Unix seconds.
fn created_at(world: &World, obj: &Obj) -> i64 {
    let seq = obj.created_ordinal();
    world.entries(seq - 1..seq)[0].at.unix_seconds()
}

/// Sets a lower bound to `t`, unless it is already higher.
fn raise(bound: &mut Option<i64>, t: i64) {
    *bound = Some(bound.map_or(t, |b| b.max(t)));
}

/// Sets an upper bound to `t`, unless it is already lower.
fn lower(bound: &mut Option<i64>, t: i64) {
    *bound = Some(bound.map_or(t, |b| b.min(t)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(q: &str) -> Vec<(String, String)> {
        decode(Some(q))
    }

    fn customer() -> &'static TypeDescriptor {
        ductkit_stripe_world::descriptor(ductkit_stripe_world::ObjectType::Customer)
    }

    #[test]
    fn defaults_and_clamping() {
        let p = ListParams::parse(customer(), &[]).unwrap();
        assert_eq!(p.limit, 10);
        assert_eq!(p.cursor, None);
        for (q, want) in [
            ("limit=0", 1),
            ("limit=-3", 1),
            ("limit=100", 100),
            ("limit=1000", 100),
        ] {
            assert_eq!(
                ListParams::parse(customer(), &pairs(q)).unwrap().limit,
                want,
                "{q}"
            );
        }
    }

    #[test]
    fn bad_parameters_are_refused() {
        for (q, code) in [
            ("limit=x", Some("parameter_invalid_integer")),
            ("created[gt]=soon", Some("parameter_invalid_integer")),
            ("created[eq]=1", Some("parameter_unknown")),
            ("test_clock=clock_1", Some("parameter_unknown")),
            ("starting_after=a&ending_before=b", None),
            ("email=", None),
            // A sub-key on a filter that takes none is a parameter the spec does not have.
            ("email[x]=a@example.com", Some("parameter_unknown")),
        ] {
            let e = ListParams::parse(customer(), &pairs(q)).unwrap_err();
            assert_eq!(e.status, 400, "{q}");
            assert_eq!(e.code, code, "{q}");
        }
        let long = format!("starting_after={}", "c".repeat(256));
        assert!(ListParams::parse(customer(), &pairs(&long)).is_err());
        let ok = format!("starting_after={}", "c".repeat(255));
        assert!(ListParams::parse(customer(), &pairs(&ok)).is_ok());
    }

    #[test]
    fn a_deep_filter_needs_its_required_keys() {
        let d = ductkit_stripe_world::descriptor(ductkit_stripe_world::ObjectType::InvoicePayment);
        let e = ListParams::parse(d, &pairs("payment[payment_intent]=pi_1")).unwrap_err();
        assert_eq!(
            (e.code, e.param.as_deref()),
            (Some("parameter_missing"), Some("payment[type]"))
        );
        let e = ListParams::parse(d, &pairs("payment[bogus]=1")).unwrap_err();
        assert_eq!(e.code, Some("parameter_unknown"));
        let ok = "payment[type]=payment_intent&payment[payment_intent]=pi_1";
        assert!(ListParams::parse(d, &pairs(ok)).is_ok());
        assert!(ListParams::parse(d, &pairs("invoice=in_1")).is_ok());
    }

    #[test]
    fn created_bounds() {
        let p = ListParams::parse(customer(), &pairs("created[gt]=5&created[lte]=7")).unwrap();
        assert!(!p.created.matches(5));
        assert!(p.created.matches(6) && p.created.matches(7));
        assert!(!p.created.matches(8));
    }

    #[test]
    fn created_needs_a_type_with_created() {
        use ductkit_stripe_schema::ApiVersion;
        use ductkit_stripe_world::{DeleteStyle, ListEndpoint, ObjectType};
        static NO_CREATED: TypeDescriptor = TypeDescriptor {
            ty: ObjectType::Customer,
            object: "thing",
            prefix: "thing_",
            parent: None,
            since: ApiVersion::Acacia,
            retrieve: None,
            list: Some(ListEndpoint {
                path: "/v1/things",
                required: &["owner"],
                created: false,
                lookups: &[],
                deep: &[],
            }),
            sublists: &[],
            filters: &["owner"],
            filter: |_, _, _, _| Some(true),
            filter_value: |_, _| true,
            default_visible: |_| true,
            default_unless: &[],
            has_created: true,
            embedded: &[],
            expand: &[],
            delete: DeleteStyle::Never,
            events: &[],
            scope_object: false,
        };
        let e = ListParams::parse(&NO_CREATED, &pairs("owner=a&created[gt]=1")).unwrap_err();
        assert_eq!(e.code, Some("parameter_unknown"));
        let e = ListParams::parse(&NO_CREATED, &pairs("limit=3")).unwrap_err();
        assert_eq!(e.code, Some("parameter_missing"));
        assert!(ListParams::parse(&NO_CREATED, &pairs("owner=a")).is_ok());
    }
}
