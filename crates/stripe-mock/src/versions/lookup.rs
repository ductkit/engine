//! What a version change may read besides the payload it renders.

use serde_json::Value;

use crate::ObjectType;
use crate::engine::{ChangeKind, Engine, Scope};

/// Reads objects of one scope, as they are now or as they were after a truth-log entry.
#[derive(Clone)]
pub(crate) struct Lookup<'a> {
    engine: Option<&'a Engine>,
    scope: Scope,
    /// The last truth-log `seq` this lookup sees; `None` sees everything.
    upto: Option<u64>,
}

impl<'a> Lookup<'a> {
    pub(crate) fn new(engine: &'a Engine, scope: Scope, upto: Option<u64>) -> Self {
        Lookup {
            engine: Some(engine),
            scope,
            upto,
        }
    }

    /// A lookup that finds nothing: for rendering a payload on its own.
    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Lookup {
            engine: None,
            scope: None,
            upto: None,
        }
    }

    fn sees(&self, seq: u64) -> bool {
        self.upto.is_none_or(|upto| seq <= upto)
    }

    /// The object's last live state this lookup sees: a deleted object is found as it was
    /// before it was deleted.
    pub(crate) fn object(&self, t: ObjectType, id: &str) -> Option<&'a Value> {
        let engine = self.engine?;
        let stored = engine.store_in(&self.scope)?.get(t, id)?;
        let log = engine.log();
        stored
            .versions
            .iter()
            .rev()
            .map(|&pos| &log[pos])
            .find(|u| self.sees(u.seq) && u.kind != ChangeKind::Deleted)
            .map(|u| &u.state)
    }

    /// The objects of type `t` whose `field` named `parent` when they were created, in
    /// creation order, each in its last live state this lookup sees.
    pub(crate) fn children(&self, t: ObjectType, field: &str, parent: &str) -> Vec<&'a Value> {
        let Some(store) = self.engine.and_then(|e| e.store_in(&self.scope)) else {
            return Vec::new();
        };
        store
            .children(t, field, parent)
            .into_iter()
            .filter_map(|o| self.object(t, &o.latest.object_id))
            .collect()
    }

    /// The invoice the payment intent `intent` pays, if any. An intent is made for its
    /// invoice and never changes it, so the link holds from the intent's first state on,
    /// though the truth log records it a step later (with the invoice payment).
    pub(crate) fn invoice_of_intent(&self, intent: &str) -> Option<&'a str> {
        self.engine?.invoice_of_intent(&self.scope, intent)
    }
}
