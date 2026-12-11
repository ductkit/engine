//! A walk over the schemas of the vendored specs: the kind of each field, its nullability, and
//! the shapes of the objects in it.

use serde_json::Value;

use crate::ApiVersion;
use crate::spec::spec;

/// The kind of a value, as the spec describes it.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// An integer with `format: unix-time`: seconds since the Unix epoch.
    UnixTime,
    /// A string with `format: date-time`.
    DateTime,
    /// An integer (an amount, a count).
    Integer,
    /// A number that can have a fraction.
    Number,
    /// A string with `format: decimal` (or `int64`): a number as text.
    Decimal,
    Boolean,
    /// A string with a fixed set of values.
    Enum(Vec<String>),
    /// A string with `format: currency`.
    Currency,
    /// A string. `max_length` is the `maxLength` of the spec.
    Text {
        max_length: Option<u64>,
    },
    /// An expandable field: the ID of an object, or the object. `targets` are the names of the
    /// schemas of the objects it can refer to.
    Reference {
        targets: Vec<String>,
    },
    /// An object with named fields.
    Object(Shape),
    /// An object with free keys (for example `metadata`); the kind is the kind of each value.
    Map(Box<Kind>),
    Array(Box<Kind>),
    /// A list object (`object: "list"`, `data`, `has_more`, `url`); the kind is the kind of
    /// each item.
    List(Box<Kind>),
    /// A value that can be one of several shapes.
    Shapes(Vec<Kind>),
    /// A value that the spec does not describe.
    Any,
}

/// An object schema of a spec.
#[derive(Clone)]
pub struct Shape {
    version: ApiVersion,
    name: Option<String>,
    node: &'static Value,
}

impl std::fmt::Debug for Shape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Shape({})", self.name.as_deref().unwrap_or("<inline>"))
    }
}

impl PartialEq for Shape {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version && std::ptr::eq(self.node, other.node)
    }
}

/// A field of a shape.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub name: String,
    pub required: bool,
    pub nullable: bool,
    pub description: String,
    pub kind: Kind,
}

impl Shape {
    /// The name of the schema in the spec; `None` for an object that is described inline.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn version(&self) -> ApiVersion {
        self.version
    }

    /// The fields, in spec order.
    pub fn fields(&self) -> Vec<Field> {
        self.node["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, prop)| self.make_field(name, prop))
            .collect()
    }

    pub fn field(&self, name: &str) -> Option<Field> {
        let prop = self.node["properties"].get(name)?;
        Some(self.make_field(name, prop))
    }

    fn make_field(&self, name: &str, prop: &'static Value) -> Field {
        let required = self.node["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|n| n == name));
        Field {
            name: name.to_string(),
            required,
            nullable: prop["nullable"] == true,
            description: prop["description"].as_str().unwrap_or_default().to_string(),
            kind: kind_of(self.version, prop),
        }
    }
}

/// The name of the schema that `node` refers to with `$ref`.
fn ref_name(node: &Value) -> Option<&str> {
    node.get("$ref")?
        .as_str()?
        .strip_prefix("#/components/schemas/")
}

/// The kind of the schema node `node` of the spec of `v`.
fn kind_of(v: ApiVersion, node: &'static Value) -> Kind {
    if let Some(name) = ref_name(node) {
        return match spec(v).schema(name) {
            Some(target) => kind_of_object(v, Some(name), target),
            None => Kind::Any,
        };
    }
    if let Some(targets) = reference_targets(node) {
        return Kind::Reference { targets };
    }
    if let Some(alts) = node["anyOf"].as_array() {
        return match alts.as_slice() {
            [one] => kind_of(v, one),
            _ => Kind::Shapes(alts.iter().map(|a| kind_of(v, a)).collect()),
        };
    }
    match node["type"].as_str() {
        Some("string") => match node["format"].as_str() {
            Some("date-time") => Kind::DateTime,
            Some("currency") => Kind::Currency,
            Some("decimal" | "int64") => Kind::Decimal,
            _ => match node["enum"].as_array() {
                Some(values) => Kind::Enum(
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                ),
                None => Kind::Text {
                    max_length: node["maxLength"].as_u64(),
                },
            },
        },
        Some("integer") if node["format"] == "unix-time" => Kind::UnixTime,
        Some("integer") => Kind::Integer,
        Some("number") => Kind::Number,
        Some("boolean") => Kind::Boolean,
        Some("array") => match node.get("items") {
            Some(items) => Kind::Array(Box::new(kind_of(v, items))),
            None => Kind::Array(Box::new(Kind::Any)),
        },
        Some("object") => kind_of_object(v, None, node),
        _ => Kind::Any,
    }
}

/// The kind of an object schema: a list, an object with fields, or a map.
fn kind_of_object(v: ApiVersion, name: Option<&str>, node: &'static Value) -> Kind {
    if node.get("anyOf").is_some() || node.get("type").is_some_and(|t| t != "object") {
        // A named schema that is not a plain object: walk it as a plain node.
        return kind_of(v, node);
    }
    let props = node["properties"].as_object();
    if let Some(props) = props
        && props
            .get("object")
            .is_some_and(|o| o["enum"] == serde_json::json!(["list"]))
        && let Some(items) = props.get("data").and_then(|d| d.get("items"))
    {
        return Kind::List(Box::new(kind_of(v, items)));
    }
    if props.is_some_and(|p| !p.is_empty()) {
        return Kind::Object(Shape {
            version: v,
            name: name.map(str::to_string),
            node,
        });
    }
    match node.get("additionalProperties") {
        Some(Value::Bool(true)) => Kind::Map(Box::new(Kind::Any)),
        Some(ap) if ap.is_object() => Kind::Map(Box::new(kind_of(v, ap))),
        _ => Kind::Object(Shape {
            version: v,
            name: name.map(str::to_string),
            node,
        }),
    }
}

/// The target schemas of an expandable field, or `None` if `node` is not one.
fn reference_targets(node: &Value) -> Option<Vec<String>> {
    let names = |alts: &Value| -> Vec<String> {
        alts.as_array()
            .into_iter()
            .flatten()
            .filter_map(ref_name)
            .map(str::to_string)
            .collect()
    };
    if let Some(res) = node.get("x-expansionResources") {
        return Some(names(&res["oneOf"]));
    }
    let alts = node["anyOf"].as_array()?;
    let has_id = alts.iter().any(|a| a["type"] == "string");
    let refs = names(&node["anyOf"]);
    (has_id && !refs.is_empty()).then_some(refs)
}

/// The shape of the Stripe object type `object` (the value of its field `object`, for example
/// `customer` or `checkout.session`).
pub fn object_shape(v: ApiVersion, object: &str) -> Option<Shape> {
    if object.starts_with("deleted_") {
        return None;
    }
    let (name, node) = spec(v)
        .schemas()?
        .iter()
        .find(|(_, s)| s["x-resourceId"] == object)?;
    Some(Shape {
        version: v,
        name: Some(name.clone()),
        node,
    })
}

/// The Stripe object types of the spec of `v`, sorted. Deleted stubs are not included.
pub fn object_types(v: ApiVersion) -> Vec<String> {
    let mut types: Vec<String> = spec(v)
        .schemas()
        .into_iter()
        .flatten()
        .filter_map(|(_, s)| s["x-resourceId"].as_str())
        .filter(|t| !t.starts_with("deleted_"))
        .map(str::to_string)
        .collect();
    types.sort();
    types.dedup();
    types
}

/// The shape of the deleted stub of `object` (for example `deleted_customer`); `None` if Stripe
/// never deletes objects of this type.
pub fn deleted_shape(v: ApiVersion, object: &str) -> Option<Shape> {
    let name = format!("deleted_{object}");
    let node = spec(v).schema(&name)?;
    Some(Shape {
        version: v,
        name: Some(name),
        node,
    })
}
