//! Views (spec 9.1): the world as one account scope sees it, at one API version and one
//! point in the truth log. Every read goes through a view.

use ductkit_stripe_schema::ApiVersion;

use crate::id::AccountId;
use crate::registry::{Object, ObjectKey, ObjectType, Order, descriptor};
use crate::truth::{ChangeKind, Entry};
use crate::world::World;

/// The world for one scope, one API version and one truth `seq`.
#[derive(Clone)]
pub struct View<'w> {
    pub(crate) world: &'w World,
    pub scope: AccountId,
    pub version: ApiVersion,
    /// The last truth `seq` the view sees.
    pub as_of: u64,
}

impl World {
    /// A view of `scope` at `version`, as of the truth `seq` `as_of`.
    pub fn view(&self, scope: AccountId, version: ApiVersion, as_of: u64) -> View<'_> {
        View {
            world: self,
            scope,
            version,
            as_of,
        }
    }
}

/// An object found by a view.
#[derive(Clone, Copy, Debug)]
pub enum Found<'w> {
    Live(Obj<'w>),
    /// Deleted at or before the view's `seq`; holds its last state.
    Deleted(Obj<'w>),
}

/// An object at the version a view sees.
#[derive(Clone, Copy, Debug)]
pub struct Obj<'w> {
    entry: &'w Entry,
    created: u64,
}

impl<'w> View<'w> {
    /// The object; `None` if it did not exist at the view's `seq`.
    pub fn find(&self, ty: ObjectType, id: &str) -> Option<Found<'w>> {
        let key = ObjectKey {
            scope: self.scope.clone(),
            ty,
            id: id.to_owned(),
        };
        let obj = self.at(&key)?;
        Some(match obj.entry.kind {
            ChangeKind::Deleted => Found::Deleted(obj),
            ChangeKind::Created | ChangeKind::Updated => Found::Live(obj),
        })
    }

    /// Every version of the object the view's `seq` reaches, oldest first, its deletion
    /// included; empty if it did not exist yet. Costs one lookup and the object's own
    /// history, never a scan of the log.
    pub fn versions(&self, ty: ObjectType, id: &str) -> Vec<Obj<'w>> {
        let key = ObjectKey {
            scope: self.scope.clone(),
            ty,
            id: id.to_owned(),
        };
        self.world
            .truth
            .versions_to(&key, self.as_of)
            .into_iter()
            .map(|(entry, created)| Obj { entry, created })
            .collect()
    }

    /// The live objects of type `ty`, in creation order.
    pub fn all(&self, ty: ObjectType) -> Vec<Obj<'w>> {
        let mut objs: Vec<Obj<'w>> = self
            .world
            .truth
            .keys(&self.scope, ty)
            .filter_map(|key| self.at(key))
            .filter(|o| o.entry.kind != ChangeKind::Deleted)
            .collect();
        objs.sort_by_key(|o| o.created);
        objs
    }

    /// The live `child` objects of the `parent` object `parent_id`, in creation order. Empty
    /// when `child` is not a child type of `parent`.
    pub fn children(&self, parent: ObjectType, parent_id: &str, child: ObjectType) -> Vec<Obj<'w>> {
        let Some(link) = descriptor(child).parent.as_ref().filter(|p| p.ty == parent) else {
            return Vec::new();
        };
        let mut objs = self.all(child);
        objs.retain(|o| (link.link)(o.state()) == parent_id);
        objs
    }

    /// The live `child` objects that belong to the `parent` object `parent_id`, in creation
    /// order: its children, or with `by` (`SubList::by`, `Embedded::by`) those whose list
    /// filter `by` names it.
    pub fn members(
        &self,
        parent: ObjectType,
        parent_id: &str,
        child: ObjectType,
        by: Option<&str>,
    ) -> Vec<Obj<'w>> {
        let Some(by) = by else {
            return self.children(parent, parent_id, child);
        };
        let mut objs = self.all(child);
        objs.retain(|o| o.passes(self, by, parent_id) == Some(true));
        objs
    }

    /// `members`, in `order`.
    pub fn members_in(
        &self,
        parent: ObjectType,
        parent_id: &str,
        child: ObjectType,
        by: Option<&str>,
        order: Order,
    ) -> Vec<Obj<'w>> {
        let mut objs = self.members(parent, parent_id, child, by);
        if order == Order::NewestFirst {
            objs.reverse();
        }
        objs
    }

    /// The page size of the embedded lists cut at a page (spec 9.2).
    pub fn page_size(&self) -> usize {
        self.world.config.nested_list_page_size
    }

    fn at(&self, key: &ObjectKey) -> Option<Obj<'w>> {
        let (entry, created) = self.world.truth.as_of(key, self.as_of)?;
        Some(Obj { entry, created })
    }
}

impl<'w> Obj<'w> {
    pub fn key(&self) -> ObjectKey {
        self.entry.key.clone()
    }

    /// The `seq` of the object's creation; lists are ordered by it.
    pub fn created_ordinal(&self) -> u64 {
        self.created
    }

    /// The object's version (per object, from 1) at the view's `seq`.
    pub fn version(&self) -> u64 {
        self.entry.version
    }

    /// Whether the object matches list filter `param` = `value`, linked objects read
    /// through `view`; `None`: bad value.
    pub fn passes(&self, view: &View, param: &str, value: &str) -> Option<bool> {
        (descriptor(self.entry.key.ty).filter)(view, self.state(), param, value)
    }

    /// Whether the object is listed when no filter says otherwise.
    pub fn default_visible(&self) -> bool {
        (descriptor(self.entry.key.ty).default_visible)(self.state())
    }

    /// The internal state at the view's `seq`.
    pub(crate) fn state(&self) -> &'w Object {
        &self.entry.state
    }
}

impl World {
    /// The parent of a child object, read from its latest state, deleted or not; `None` for
    /// an object that was never written or whose type has no parent.
    pub fn parent_of(&self, key: &ObjectKey) -> Option<ObjectKey> {
        let parent = descriptor(key.ty).parent.as_ref()?;
        let state = &self.truth.latest(key)?.state;
        Some(ObjectKey {
            scope: key.scope.clone(),
            ty: parent.ty,
            id: (parent.link)(state).to_owned(),
        })
    }
}
