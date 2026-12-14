//! The OpenAPI-to-Rust type mapping, ported from v1 (design section 7.2): Rust names, the
//! intermediate representation of one spec, and the Rust source of one shape.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use serde_json::Value;

// ---------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------

/// Rust keywords (strict and reserved, all editions). A field named like one gets a `_` suffix.
const KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate",
    "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl",
    "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "true", "try", "type",
    "typeof", "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// Splits on every character that is not ASCII alphanumeric and upper-cases the first
/// character of each word, keeping the rest as written.
fn camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split(|c: char| !c.is_ascii_alphanumeric()) {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.extend(chars);
        }
    }
    out
}

/// `checkout.session` -> `CheckoutSession`, `v2.core.event` -> `V2CoreEvent`.
pub(crate) fn type_name(schema: &str) -> String {
    camel(schema)
}

/// The file stem of a schema: `checkout.session` -> `checkout_session`.
pub(crate) fn file_stem(schema: &str) -> String {
    schema.replace('.', "_")
}

/// Snake case, with Rust keywords suffixed `_` (`type` -> `type_`).
fn field_name(json: &str) -> String {
    let mut out = String::with_capacity(json.len() + 1);
    let mut prev_lower = false;
    for c in json.chars() {
        if c.is_ascii_uppercase() {
            if prev_lower {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_lower = true;
        } else {
            out.push('_');
            prev_lower = false;
        }
    }
    if KEYWORDS.contains(&out.as_str()) {
        out.push('_');
    }
    out
}

/// CamelCase. A value starting with a digit gets a `V` prefix (`3d_secure` -> `V3dSecure`),
/// and the empty string becomes `Empty`.
fn variant_name(value: &str) -> String {
    if value.is_empty() {
        return "Empty".to_string();
    }
    let mut out = camel(value);
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'V');
    }
    if KEYWORDS.contains(&out.as_str()) {
        out.push('_');
    }
    out
}

/// Whether `s` can be used as a plain Rust identifier.
fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && s != "_"
        && !KEYWORDS.contains(&s)
}

// ---------------------------------------------------------------------------------------
// Intermediate representation
// ---------------------------------------------------------------------------------------

/// Every type generated from one spec.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ir {
    pub types: BTreeMap<String /* rust name */, TypeDef>,
    /// Rust name -> the component schema whose shape holds the type: the schema's own
    /// struct, and the inline objects, enums and unions built while mapping it.
    pub owner: BTreeMap<String, String>,
    /// Component schema -> the Rust name of its struct.
    pub schemas: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TypeDef {
    Struct(StructDef),
    Enum(EnumDef),
    Union(UnionDef),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StructDef {
    /// The component schema name (`checkout.session`), or for an inline object the path
    /// `{parent schema}/{field}` (`customer/invoice_settings`).
    pub schema: String,
    /// Fields in spec order.
    pub fields: Vec<FieldDef>,
    /// The schema's `description`.
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FieldDef {
    pub json: String,
    pub rust: String,
    pub ty: TypeRef,
    pub required: bool,
    pub nullable: bool,
    /// The property's `description`.
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TypeRef {
    String,
    I64,
    F64,
    Bool,
    /// A generated type, by Rust name (a key of `Ir::types`).
    Named(String),
    Vec(Box<TypeRef>),
    /// String-keyed map with this value type.
    Map(Box<TypeRef>),
    /// An expandable reference to these allowlisted schemas: an ID or the expanded object.
    /// The expanded object is free-form JSON, so a shape does not depend on the version of
    /// its targets; it is rendered by the target's own renderer.
    Expandable(Vec<String>),
    /// An expandable reference whose targets are all outside the allowlist: only the ID.
    IdOnly,
    /// A `list` wrapper with this item type.
    List(Box<TypeRef>),
    /// Free-form JSON, where the schema itself is free-form.
    Json,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EnumDef {
    /// The string values, in spec order, without duplicates.
    pub values: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UnionDef {
    pub variants: Vec<TypeRef>,
}

const REF_PREFIX: &str = "#/components/schemas/";

/// Builds the IR for `roots` plus the closure over their non-expandable `$ref`s.
///
/// - A field is expandable when it is in the parent's `x-expandableFields` and its schema,
///   or its array `items`, is an `anyOf` containing `{type: string}`. Targets on the
///   `allowlist` give `Expandable`; none gives `IdOnly`. Targets are not followed.
/// - Single-element `allOf`/`anyOf`/`oneOf` are wrappers for their element.
/// - Inline objects and enums are named `{Parent}{Field}`, unions `{Parent}{Field}Union`.
/// - Two types with the same Rust name are an error naming both sources.
pub(crate) fn build_ir(
    spec: &Value,
    roots: &[&str],
    allowlist: &BTreeSet<&str>,
) -> Result<Ir, String> {
    let schemas = spec
        .pointer("/components/schemas")
        .and_then(Value::as_object)
        .ok_or("spec has no components.schemas")?;
    let mut b = Builder {
        schemas,
        allowlist,
        types: BTreeMap::new(),
        origins: BTreeMap::new(),
        owner: BTreeMap::new(),
        current: String::new(),
        queue: VecDeque::new(),
        seen: BTreeSet::new(),
    };
    for root in roots {
        b.reference(root)?;
    }
    let mut named = BTreeMap::new();
    while let Some(name) = b.queue.pop_front() {
        let rust = type_name(name);
        b.current = name.to_string();
        let def = b.build_struct(&rust, name, &schemas[name])?;
        b.insert(rust.clone(), name.to_string(), TypeDef::Struct(def))?;
        named.insert(name.to_string(), rust);
    }
    Ok(Ir {
        types: b.types,
        owner: b.owner,
        schemas: named,
    })
}

struct Builder<'a> {
    schemas: &'a serde_json::Map<String, Value>,
    allowlist: &'a BTreeSet<&'a str>,
    types: BTreeMap<String, TypeDef>,
    /// Rust name -> where it came from (schema name or inline path), for collision errors.
    origins: BTreeMap<String, String>,
    owner: BTreeMap<String, String>,
    /// The component schema being mapped.
    current: String,
    queue: VecDeque<&'a str>,
    seen: BTreeSet<&'a str>,
}

impl<'a> Builder<'a> {
    fn insert(&mut self, rust: String, origin: String, def: TypeDef) -> Result<(), String> {
        if !is_identifier(&rust) {
            return Err(format!(
                "`{origin}` gives type name `{rust}`, which is not a Rust identifier"
            ));
        }
        if let Some(prev) = self.origins.get(&rust) {
            return Err(format!(
                "type name `{rust}` is generated for both `{prev}` and `{origin}`"
            ));
        }
        self.origins.insert(rust.clone(), origin);
        self.owner.insert(rust.clone(), self.current.clone());
        self.types.insert(rust, def);
        Ok(())
    }

    /// A reference to a named schema; queues it for generation.
    fn reference(&mut self, name: &str) -> Result<TypeRef, String> {
        let Some((key, _)) = self.schemas.get_key_value(name) else {
            return Err(format!("schema `{name}` is referenced but not defined"));
        };
        if self.seen.insert(key.as_str()) {
            self.queue.push_back(key.as_str());
        }
        Ok(TypeRef::Named(type_name(name)))
    }

    fn build_struct(&mut self, rust: &str, label: &str, s: &'a Value) -> Result<StructDef, String> {
        let props = s
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("`{label}` has no properties"))?;
        let required = string_set(s, "required");
        let expandable_fields = string_set(s, "x-expandableFields");
        let mut fields = Vec::with_capacity(props.len());
        let mut rust_names = BTreeSet::new();
        for (json, p) in props {
            let rust_field = field_name(json);
            if !is_identifier(&rust_field) {
                return Err(format!(
                    "field `{label}/{json}` gives `{rust_field}`, which is not a Rust identifier"
                ));
            }
            if !rust_names.insert(rust_field.clone()) {
                return Err(format!(
                    "two fields of `{label}` are both named `{rust_field}` in Rust"
                ));
            }
            let ty = self.field_type(
                rust,
                label,
                json,
                p,
                expandable_fields.contains(json.as_str()),
            )?;
            fields.push(FieldDef {
                json: json.clone(),
                rust: rust_field,
                ty,
                required: required.contains(json.as_str()),
                nullable: nullable_through(p),
                description: description(p),
            });
        }
        Ok(StructDef {
            schema: label.to_string(),
            fields,
            description: description(s),
        })
    }

    fn field_type(
        &mut self,
        parent: &str,
        parent_label: &str,
        field: &str,
        p: &'a Value,
        in_expandable_fields: bool,
    ) -> Result<TypeRef, String> {
        let name = format!("{parent}{}", type_name(field));
        let origin = format!("{parent_label}/{field}");
        if in_expandable_fields {
            let s = unwrap(p);
            if let Some(t) = self.expandable(&origin, s)? {
                return Ok(t);
            }
            if s.get("type").and_then(Value::as_str) == Some("array")
                && let Some(items) = s.get("items")
                && let Some(t) = self.expandable(&origin, unwrap(items))?
            {
                return Ok(TypeRef::Vec(Box::new(t)));
            }
        }
        self.schema_type(&name, &origin, p)
    }

    /// `Some` when `s` is an `anyOf` containing `{type: string}`.
    fn expandable(&mut self, origin: &str, s: &'a Value) -> Result<Option<TypeRef>, String> {
        let Some(alts) = s.get("anyOf").and_then(Value::as_array) else {
            return Ok(None);
        };
        if !alts.iter().any(is_plain_string) {
            return Ok(None);
        }
        let mut targets = Vec::new();
        for alt in alts {
            match ref_target(alt)? {
                Some(t) if self.allowlist.contains(t) => targets.push(t.to_string()),
                Some(_) => {}
                None if is_plain_string(alt) => {}
                None => {
                    return Err(format!(
                        "expandable `{origin}` has an alternative that is neither a string nor a $ref"
                    ));
                }
            }
        }
        Ok(Some(if targets.is_empty() {
            TypeRef::IdOnly
        } else {
            TypeRef::Expandable(targets)
        }))
    }

    /// The type of any schema; a generated type is named `name`.
    fn schema_type(&mut self, name: &str, origin: &str, s: &'a Value) -> Result<TypeRef, String> {
        let s = unwrap(s);
        if let Some(target) = ref_target(s)? {
            return self.reference(target);
        }
        if s.get("allOf").is_some() {
            return Err(format!(
                "`{origin}`: allOf with several elements is not supported"
            ));
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(alts) = s.get(key).and_then(Value::as_array) {
                // Suffixed: Stripe names the schema of one alternative `{parent}_{field}`
                // (`payment_intent_payment_method_options.card` is an anyOf over
                // `payment_intent_payment_method_options_card` and a client variant), so a
                // bare `{Parent}{Field}` would collide with it.
                let union = format!("{name}Union");
                let mut variants = Vec::with_capacity(alts.len());
                for (i, alt) in alts.iter().enumerate() {
                    variants.push(self.schema_type(
                        &format!("{union}Variant{i}"),
                        &format!("{origin}/{key}/{i}"),
                        alt,
                    )?);
                }
                self.insert(
                    union.clone(),
                    origin.to_string(),
                    TypeDef::Union(UnionDef { variants }),
                )?;
                return Ok(TypeRef::Named(union));
            }
        }
        match s.get("type").and_then(Value::as_str) {
            Some("string") => match s.get("enum") {
                Some(values) => {
                    let values = values
                        .as_array()
                        .and_then(|v| v.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                        .ok_or_else(|| format!("`{origin}`: string enum with non-string values"))?;
                    self.insert_enum(name, origin, &values)?;
                    Ok(TypeRef::Named(name.to_string()))
                }
                None => Ok(TypeRef::String),
            },
            Some("integer") => Ok(TypeRef::I64),
            Some("number") => Ok(TypeRef::F64),
            Some("boolean") => Ok(TypeRef::Bool),
            Some("array") => {
                let items = s
                    .get("items")
                    .ok_or_else(|| format!("`{origin}`: array without items"))?;
                Ok(TypeRef::Vec(Box::new(
                    self.schema_type(name, origin, items)?,
                )))
            }
            Some("object") | None => self.object_type(name, origin, s),
            Some(other) => Err(format!("`{origin}`: unsupported type `{other}`")),
        }
    }

    fn object_type(&mut self, name: &str, origin: &str, s: &'a Value) -> Result<TypeRef, String> {
        if let Some(props) = s.get("properties").and_then(Value::as_object) {
            let is_list = props
                .get("object")
                .and_then(single_string_enum)
                .is_some_and(|v| v == "list");
            let data = props
                .get("data")
                .filter(|d| d.get("type").and_then(Value::as_str) == Some("array"));
            if let (true, Some(data)) = (is_list, data) {
                let items = data
                    .get("items")
                    .ok_or_else(|| format!("`{origin}/data`: array without items"))?;
                let item = self.schema_type(name, &format!("{origin}/data"), items)?;
                return Ok(TypeRef::List(Box::new(item)));
            }
            let def = self.build_struct(name, origin, s)?;
            self.insert(name.to_string(), origin.to_string(), TypeDef::Struct(def))?;
            return Ok(TypeRef::Named(name.to_string()));
        }
        match s.get("additionalProperties") {
            Some(Value::Bool(true)) => Ok(TypeRef::Map(Box::new(TypeRef::Json))),
            Some(value @ Value::Object(_)) => Ok(TypeRef::Map(Box::new(
                self.schema_type(name, origin, value)?,
            ))),
            _ => Ok(TypeRef::Json),
        }
    }

    fn insert_enum(&mut self, name: &str, origin: &str, values: &[&str]) -> Result<(), String> {
        let mut unique: Vec<String> = Vec::with_capacity(values.len());
        let mut variants: BTreeMap<String, &str> = BTreeMap::new();
        for value in values {
            if unique.iter().any(|u| u == value) {
                continue;
            }
            let variant = variant_name(value);
            if !is_identifier(&variant) {
                return Err(format!(
                    "`{origin}`: enum value {value:?} gives `{variant}`, which is not a Rust identifier"
                ));
            }
            if let Some(prev) = variants.insert(variant.clone(), value) {
                return Err(format!(
                    "`{origin}`: enum values {prev:?} and {value:?} are both named `{variant}`"
                ));
            }
            unique.push(value.to_string());
        }
        self.insert(
            name.to_string(),
            origin.to_string(),
            TypeDef::Enum(EnumDef { values: unique }),
        )
    }
}

/// The `description` of `s` or of the element of a single-element wrapper inside it.
fn description(mut s: &Value) -> Option<String> {
    loop {
        if let Some(d) = s.get("description").and_then(Value::as_str) {
            return Some(d.to_string());
        }
        s = single_wrapped(s)?;
    }
}

fn string_set<'v>(s: &'v Value, key: &str) -> BTreeSet<&'v str> {
    s.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn ref_target(s: &Value) -> Result<Option<&str>, String> {
    match s.get("$ref") {
        None => Ok(None),
        Some(r) => r
            .as_str()
            .and_then(|r| r.strip_prefix(REF_PREFIX))
            .map(Some)
            .ok_or_else(|| format!("unsupported $ref {r}")),
    }
}

/// The element of a single-element `allOf`/`anyOf`/`oneOf`, repeatedly.
fn unwrap(mut s: &Value) -> &Value {
    while let Some(one) = single_wrapped(s) {
        s = one;
    }
    s
}

fn single_wrapped(s: &Value) -> Option<&Value> {
    ["allOf", "anyOf", "oneOf"]
        .iter()
        .find_map(|k| match s.get(*k)?.as_array()?.as_slice() {
            [one] => Some(one),
            _ => None,
        })
}

/// `nullable: true` on the property or on any single-element wrapper inside it.
fn nullable_through(mut s: &Value) -> bool {
    loop {
        if s.get("nullable") == Some(&Value::Bool(true)) {
            return true;
        }
        match single_wrapped(s) {
            Some(one) => s = one,
            None => return false,
        }
    }
}

fn is_plain_string(s: &Value) -> bool {
    s.get("$ref").is_none() && s.get("type").and_then(Value::as_str) == Some("string")
}

fn single_string_enum(s: &Value) -> Option<&str> {
    if s.get("type").and_then(Value::as_str) != Some("string") {
        return None;
    }
    match s.get("enum")?.as_array()?.as_slice() {
        [one] => one.as_str(),
        _ => None,
    }
}

/// Every Rust type a `TypeRef` names directly or inside a wrapper.
pub(crate) fn named_in<'a>(t: &'a TypeRef, out: &mut Vec<&'a str>) {
    match t {
        TypeRef::Named(n) => out.push(n),
        TypeRef::Vec(x) | TypeRef::Map(x) | TypeRef::List(x) => named_in(x, out),
        TypeRef::String
        | TypeRef::I64
        | TypeRef::F64
        | TypeRef::Bool
        | TypeRef::Expandable(_)
        | TypeRef::IdOnly
        | TypeRef::Json => {}
    }
}

/// Every generated type `def` names.
pub(crate) fn references(def: &TypeDef) -> Vec<&str> {
    let mut out = Vec::new();
    match def {
        TypeDef::Struct(s) => s.fields.iter().for_each(|f| named_in(&f.ty, &mut out)),
        TypeDef::Union(u) => u.variants.iter().for_each(|v| named_in(v, &mut out)),
        TypeDef::Enum(_) => {}
    }
    out
}

/// Types stored by value inside `def` (not behind a `Vec`, map or list).
fn inline_references(def: &TypeDef) -> Vec<&str> {
    fn direct(t: &TypeRef) -> Option<&str> {
        match t {
            TypeRef::Named(n) => Some(n.as_str()),
            _ => None,
        }
    }
    match def {
        TypeDef::Struct(s) => s.fields.iter().filter_map(|f| direct(&f.ty)).collect(),
        TypeDef::Union(u) => u.variants.iter().filter_map(direct).collect(),
        TypeDef::Enum(_) => Vec::new(),
    }
}

/// `def` without its descriptions and with every named type passed through `rename`: what
/// decides whether two shapes are the same.
pub(crate) fn canonical(def: &TypeDef, rename: &dyn Fn(&str) -> String) -> String {
    fn ty(t: &TypeRef, rename: &dyn Fn(&str) -> String) -> TypeRef {
        match t {
            TypeRef::Named(n) => TypeRef::Named(rename(n)),
            TypeRef::Vec(x) => TypeRef::Vec(Box::new(ty(x, rename))),
            TypeRef::Map(x) => TypeRef::Map(Box::new(ty(x, rename))),
            TypeRef::List(x) => TypeRef::List(Box::new(ty(x, rename))),
            other => other.clone(),
        }
    }
    let def = match def {
        TypeDef::Struct(s) => TypeDef::Struct(StructDef {
            schema: s.schema.clone(),
            fields: s
                .fields
                .iter()
                .map(|f| FieldDef {
                    ty: ty(&f.ty, rename),
                    description: None,
                    ..f.clone()
                })
                .collect(),
            description: None,
        }),
        TypeDef::Union(u) => TypeDef::Union(UnionDef {
            variants: u.variants.iter().map(|v| ty(v, rename)).collect(),
        }),
        TypeDef::Enum(e) => TypeDef::Enum(e.clone()),
    };
    format!("{def:?}")
}

// ---------------------------------------------------------------------------------------
// Emission
// ---------------------------------------------------------------------------------------

/// Strongly connected components over by-value containment: two types in the same component
/// would have infinite size, so the field between them is boxed.
pub(crate) fn by_value_components(ir: &Ir) -> BTreeMap<&str, usize> {
    let names: Vec<&str> = ir.types.keys().map(String::as_str).collect();
    let comps = crate::share::components(&names, |n| inline_references(&ir.types[n]));
    let mut out = BTreeMap::new();
    for (i, comp) in comps.iter().enumerate() {
        for n in comp {
            out.insert(*n, i);
        }
    }
    out
}

pub(crate) fn render(prefix: &str, tokens: TokenStream) -> Result<String, String> {
    let file: syn::File =
        syn::parse2(tokens).map_err(|e| format!("emitted code does not parse: {e}"))?;
    Ok(format!("{prefix}\n{}", prettyplease::unparse(&file)))
}

pub(crate) fn ident(name: &str) -> Ident {
    Ident::new(name, Span::call_site())
}

/// The first sentence of a description, on one line.
fn first_sentence(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.find(". ") {
        Some(i) => flat[..=i].to_string(),
        None => flat,
    }
}

fn doc(description: &Option<String>) -> TokenStream {
    match description.as_deref().map(first_sentence) {
        Some(s) if !s.is_empty() => {
            let s = format!(" {s}");
            quote! { #[doc = #s] }
        }
        _ => TokenStream::new(),
    }
}

/// The types of `schema`'s shape, in emission order: its struct first, then depth first
/// through the fields, in spec order.
pub(crate) fn shape_types<'a>(ir: &'a Ir, schema: &str) -> Vec<&'a str> {
    let start = ir.schemas[schema].as_str();
    let mut order = Vec::new();
    let mut stack = vec![start];
    let mut visited = BTreeSet::new();
    while let Some(name) = stack.pop() {
        if !visited.insert(name) {
            continue;
        }
        order.push(name);
        let mut children: Vec<&str> = references(&ir.types[name])
            .into_iter()
            .filter(|c| ir.owner[*c] == schema && !visited.contains(c))
            .collect();
        children.reverse();
        stack.extend(children);
    }
    order
}

/// Emits the source of `schema`'s shape. `module_of` gives the shape module of another
/// schema of the same spec.
pub(crate) fn emit_shape(
    ir: &Ir,
    comps: &BTreeMap<&str, usize>,
    schema: &str,
    module_of: &dyn Fn(&str) -> String,
    header: &str,
) -> Result<String, String> {
    let e = Emitter { ir, comps, schema };
    let mut uses = Uses::default();
    let mut items = Vec::new();
    for name in shape_types(ir, schema) {
        items.push(e.type_item(name, &mut uses)?);
    }
    for name in shape_types(ir, schema) {
        for r in references(&ir.types[name]) {
            let owner = &ir.owner[r];
            if owner != schema {
                uses.siblings
                    .entry(module_of(owner))
                    .or_default()
                    .insert(r.to_string());
            }
        }
    }
    let imports = uses.tokens();
    let body = quote! {
        use serde::{Deserialize, Serialize};
        #imports
        #(#items)*
    };
    render(header, body)
}

/// Which imports a shape needs.
#[derive(Default)]
struct Uses {
    btree_map: bool,
    expandable: bool,
    list: bool,
    /// Shape module -> the types used from it.
    siblings: BTreeMap<String, BTreeSet<String>>,
}

impl Uses {
    fn tokens(&self) -> TokenStream {
        let mut out = TokenStream::new();
        if self.btree_map {
            out.extend(quote! { use std::collections::BTreeMap; });
        }
        let mut support = Vec::new();
        if self.expandable {
            support.push(ident("Expandable"));
        }
        if self.list {
            support.push(ident("List"));
        }
        if !support.is_empty() {
            out.extend(quote! { use crate::support::{#(#support),*}; });
        }
        for (module, types) in &self.siblings {
            let m = ident(module);
            let types: Vec<_> = types.iter().map(|t| ident(t)).collect();
            out.extend(quote! { use super::#m::{#(#types),*}; });
        }
        out
    }
}

struct Emitter<'a> {
    ir: &'a Ir,
    comps: &'a BTreeMap<&'a str, usize>,
    schema: &'a str,
}

impl Emitter<'_> {
    fn type_item(&self, name: &str, uses: &mut Uses) -> Result<TokenStream, String> {
        match &self.ir.types[name] {
            TypeDef::Struct(s) => Ok(self.struct_item(name, s, uses)),
            TypeDef::Enum(e) => Ok(enum_item(name, e)),
            TypeDef::Union(u) => self.union_item(name, u, uses),
        }
    }

    /// The Rust type for `t` inside `owner`. `inline` is true where the value is stored by
    /// value, so a reference back into the owner's component is boxed.
    fn ty(&self, owner: &str, t: &TypeRef, inline: bool, uses: &mut Uses) -> TokenStream {
        match t {
            TypeRef::String | TypeRef::IdOnly => quote! { String },
            TypeRef::I64 => quote! { i64 },
            TypeRef::F64 => quote! { f64 },
            TypeRef::Bool => quote! { bool },
            TypeRef::Json => quote! { serde_json::Value },
            TypeRef::Named(n) => {
                let id = ident(n);
                if inline && self.comps[n.as_str()] == self.comps[owner] {
                    quote! { Box<#id> }
                } else {
                    quote! { #id }
                }
            }
            TypeRef::Vec(x) => {
                let x = self.ty(owner, x, false, uses);
                quote! { Vec<#x> }
            }
            TypeRef::Map(x) => {
                uses.btree_map = true;
                let x = self.ty(owner, x, false, uses);
                quote! { BTreeMap<String, #x> }
            }
            TypeRef::Expandable(_) => {
                uses.expandable = true;
                quote! { Expandable<serde_json::Value> }
            }
            TypeRef::List(x) => {
                uses.list = true;
                let x = self.ty(owner, x, false, uses);
                quote! { List<#x> }
            }
        }
    }

    fn field(&self, owner: &str, f: &FieldDef, uses: &mut Uses) -> TokenStream {
        let ty = self.ty(owner, &f.ty, true, uses);
        let mut serde: Vec<TokenStream> = Vec::new();
        if f.rust != f.json {
            let json = &f.json;
            serde.push(quote! { rename = #json });
        }
        let ty = match (f.required, f.nullable) {
            (true, false) => ty,
            (true, true) => {
                // Without `deserialize_with`, serde fills a missing `Option` with `None`;
                // a required field must be present, even as `null`.
                serde.push(quote! { deserialize_with = "Option::deserialize" });
                quote! { Option<#ty> }
            }
            (false, false) => {
                serde.push(quote! { skip_serializing_if = "Option::is_none" });
                quote! { Option<#ty> }
            }
            (false, true) => {
                serde.push(quote! { default });
                serde.push(quote! { skip_serializing_if = "Option::is_none" });
                serde.push(quote! { with = "crate::support::double_option" });
                quote! { Option<Option<#ty>> }
            }
        };
        let mut doc = doc(&f.description);
        if let TypeRef::Expandable(targets) = &f.ty {
            let line = format!(" Expands to: {}.", targets.join(", "));
            if !doc.is_empty() {
                doc.extend(quote! { #[doc = ""] });
            }
            doc.extend(quote! { #[doc = #line] });
        }
        let attr = if serde.is_empty() {
            TokenStream::new()
        } else {
            quote! { #[serde(#(#serde),*)] }
        };
        let name = ident(&f.rust);
        quote! {
            #doc
            #attr
            pub #name: #ty,
        }
    }

    fn struct_item(&self, name: &str, s: &StructDef, uses: &mut Uses) -> TokenStream {
        let id = ident(name);
        let doc = doc(&s.description);
        let fields: Vec<_> = s.fields.iter().map(|f| self.field(name, f, uses)).collect();
        quote! {
            #doc
            #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
            #[serde(deny_unknown_fields)]
            pub struct #id {
                #(#fields)*
            }
        }
    }

    fn union_item(&self, name: &str, u: &UnionDef, uses: &mut Uses) -> Result<TokenStream, String> {
        let mut seen = BTreeSet::new();
        let mut variants = Vec::new();
        for v in &u.variants {
            let vname = union_variant_name(v);
            if !seen.insert(vname.clone()) {
                return Err(format!(
                    "union `{name}` of `{}` has two variants named `{vname}`",
                    self.schema
                ));
            }
            let vid = ident(&vname);
            let ty = self.ty(name, v, true, uses);
            variants.push(quote! { #vid(#ty), });
        }
        let id = ident(name);
        Ok(quote! {
            #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
            #[serde(untagged)]
            pub enum #id {
                #(#variants)*
            }
        })
    }
}

fn enum_item(name: &str, e: &EnumDef) -> TokenStream {
    let id = ident(name);
    let variants = e.values.iter().map(|v| {
        let vid = ident(&variant_name(v));
        quote! {
            #[serde(rename = #v)]
            #vid,
        }
    });
    quote! {
        #[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum #id {
            #(#variants)*
        }
    }
}

/// A union variant's name: the generated type's name, or the kind of value.
fn union_variant_name(t: &TypeRef) -> String {
    match t {
        TypeRef::Named(n) => n.clone(),
        TypeRef::String => "String".into(),
        TypeRef::I64 => "Integer".into(),
        TypeRef::F64 => "Number".into(),
        TypeRef::Bool => "Bool".into(),
        TypeRef::Json => "Json".into(),
        TypeRef::IdOnly => "Id".into(),
        TypeRef::Expandable(_) => "Expandable".into(),
        TypeRef::Map(_) => "Map".into(),
        TypeRef::Vec(x) | TypeRef::List(x) => format!("{}List", union_variant_name(x)),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    #[test]
    fn type_names_are_camel_case() {
        assert_eq!(type_name("checkout.session"), "CheckoutSession");
        assert_eq!(type_name("v2.core.event"), "V2CoreEvent");
        assert_eq!(type_name("line_item"), "LineItem");
        assert_eq!(file_stem("v2.core.event"), "v2_core_event");
    }

    #[test]
    fn field_names_are_snake_case_with_keywords_suffixed() {
        assert_eq!(field_name("type"), "type_");
        assert_eq!(field_name("amount_due"), "amount_due");
        assert_eq!(field_name("amountDue"), "amount_due");
    }

    #[test]
    fn variant_names_are_camel_case_and_valid() {
        assert_eq!(
            variant_name("requires_payment_method"),
            "RequiresPaymentMethod"
        );
        assert_eq!(variant_name("3d_secure"), "V3dSecure");
        assert_eq!(variant_name(""), "Empty");
        assert_eq!(variant_name("self"), "Self_");
    }
}
