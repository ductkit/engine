//! Shape identity: when two specs map a schema to the same types, including everything it
//! references without expansion, both versions use one shape (design section 7.2).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::mapping::{Ir, canonical, references};

/// Identities, interned so that equal content gets equal numbers across specs.
#[derive(Default)]
pub(crate) struct Interner {
    ids: HashMap<String, usize>,
}

impl Interner {
    fn id(&mut self, content: String) -> usize {
        let next = self.ids.len();
        *self.ids.entry(content).or_insert(next)
    }
}

/// The identity of every component schema of `ir`.
///
/// A schema's identity is its own types (struct, inline objects, enums, unions) without
/// descriptions, with every reference to another schema replaced by that schema's identity.
/// Expandable references hold only the target's name already, so they contribute only that.
/// Schemas that reference each other in a cycle get their identities from the whole cycle.
pub(crate) fn identities(ir: &Ir, interner: &mut Interner) -> BTreeMap<String, usize> {
    let mut own: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (rust, schema) in &ir.owner {
        own.entry(schema.as_str()).or_default().push(rust.as_str());
    }
    let schemas: Vec<&str> = ir.schemas.keys().map(String::as_str).collect();
    let edges = |schema: &str| -> Vec<&str> {
        let mut out = BTreeSet::new();
        for rust in &own[schema] {
            for r in references(&ir.types[*rust]) {
                let target = ir.owner[r].as_str();
                if target != schema {
                    out.insert(target);
                }
            }
        }
        out.into_iter().collect()
    };
    let mut ids: BTreeMap<String, usize> = BTreeMap::new();
    // Components come out with everything they reference already done.
    for comp in components(&schemas, edges) {
        let members: BTreeSet<&str> = comp.iter().copied().collect();
        let mut content = String::from("component\n");
        for member in &members {
            content.push_str(&format!("schema {member}\n"));
            let rename = |n: &str| {
                let target = ir.owner[n].as_str();
                if members.contains(target) {
                    n.to_string()
                } else {
                    format!("#{}:{n}", ids[target])
                }
            };
            for rust in &own[member] {
                content.push_str(rust);
                content.push_str(" = ");
                content.push_str(&canonical(&ir.types[*rust], &rename));
                content.push('\n');
            }
        }
        let comp_id = interner.id(content);
        for member in members {
            let id = interner.id(format!("member {comp_id} {member}"));
            ids.insert(member.to_string(), id);
        }
    }
    ids
}

/// Strongly connected components of a graph (Tarjan), each completed after every component
/// it reaches.
pub(crate) fn components<'a>(
    nodes: &[&'a str],
    edges: impl Fn(&'a str) -> Vec<&'a str>,
) -> Vec<Vec<&'a str>> {
    struct Tarjan<'a, F> {
        edges: F,
        index: BTreeMap<&'a str, usize>,
        low: BTreeMap<&'a str, usize>,
        stack: Vec<&'a str>,
        on_stack: BTreeSet<&'a str>,
        out: Vec<Vec<&'a str>>,
    }
    impl<'a, F: Fn(&'a str) -> Vec<&'a str>> Tarjan<'a, F> {
        fn visit(&mut self, v: &'a str) {
            let i = self.index.len();
            self.index.insert(v, i);
            self.low.insert(v, i);
            self.stack.push(v);
            self.on_stack.insert(v);
            for w in (self.edges)(v) {
                if !self.index.contains_key(w) {
                    self.visit(w);
                    let lw = self.low[w];
                    let lv = self.low.get_mut(v).unwrap();
                    *lv = (*lv).min(lw);
                } else if self.on_stack.contains(w) {
                    let iw = self.index[w];
                    let lv = self.low.get_mut(v).unwrap();
                    *lv = (*lv).min(iw);
                }
            }
            if self.low[v] == self.index[v] {
                let mut comp = Vec::new();
                loop {
                    let w = self.stack.pop().unwrap();
                    self.on_stack.remove(w);
                    comp.push(w);
                    if w == v {
                        break;
                    }
                }
                self.out.push(comp);
            }
        }
    }
    let mut t = Tarjan {
        edges,
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        out: Vec::new(),
    };
    for n in nodes {
        if !t.index.contains_key(n) {
            t.visit(n);
        }
    }
    t.out
}
