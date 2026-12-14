//! Field paths (design section 4.3) and their walk over the spec (section 4.4).

use std::ops::Range;

use ductkit_stripe_schema::walk::{Field, Kind, Shape};

use crate::pg_type::SourceKind;

/// One segment of a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// A field: `email`.
    Field(String),
    /// A key of a map: `["order_id"]`.
    Key(String),
}

/// A syntax error in a path: the message and the byte position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyntaxError {
    pub message: String,
    pub at: usize,
}

/// Parses a path. Each segment comes with its span in the text.
pub(crate) fn parse(text: &str) -> Result<Vec<(Segment, Range<usize>)>, SyntaxError> {
    let err = |at: usize, message: &str| SyntaxError {
        message: message.to_string(),
        at,
    };
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    if text.is_empty() {
        return Err(err(0, "The path is empty."));
    }
    loop {
        // A field name.
        let start = i;
        while i < bytes.len()
            && !matches!(bytes[i], b'.' | b'[' | b']' | b'"')
            && !bytes[i].is_ascii_whitespace()
        {
            i += 1;
        }
        if i == start {
            return Err(err(i, "A field name is missing here."));
        }
        out.push((Segment::Field(text[start..i].to_string()), start..i));
        // Map keys.
        while i < bytes.len() && bytes[i] == b'[' {
            let open = i;
            i += 1;
            if i >= bytes.len() || bytes[i] != b'"' {
                return Err(err(
                    i,
                    "A map key must be in double quotes, for example metadata[\"order_id\"].",
                ));
            }
            i += 1;
            let mut key = String::new();
            loop {
                let Some(c) = text[i..].chars().next() else {
                    return Err(err(open, "The map key has no closing double quote."));
                };
                i += c.len_utf8();
                match c {
                    '"' => break,
                    '\\' => {
                        let Some(e) = text[i..].chars().next() else {
                            return Err(err(open, "The map key has no closing double quote."));
                        };
                        i += e.len_utf8();
                        key.push(e);
                    }
                    c => key.push(c),
                }
            }
            if i >= bytes.len() || bytes[i] != b']' {
                return Err(err(i, "A \"]\" must follow the map key."));
            }
            i += 1;
            out.push((Segment::Key(key), open..i));
        }
        if i == bytes.len() {
            return Ok(out);
        }
        if bytes[i] != b'.' {
            return Err(err(
                i,
                "Use a dot between fields, and [\"key\"] for a map key.",
            ));
        }
        i += 1;
    }
}

/// Why a source can be null.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NullReason {
    /// The spec marks the field as nullable.
    Nullable,
    /// The field is not required: Stripe can leave it out.
    NotRequired,
    /// A map can have no value for the key.
    MapKey,
    /// Only some of the shapes at this point have the field.
    SomeShapes,
}

/// The first segment of a path that can be null.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NullAt {
    pub segment: usize,
    pub reason: NullReason,
    /// The description of the field in the spec.
    pub description: String,
}

/// A path that the walk found in the spec.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPath {
    pub text: String,
    pub segments: Vec<Segment>,
    pub(crate) spans: Vec<Range<usize>>,
    /// The kind of the value at the end of the path.
    pub kind: Kind,
    pub(crate) null_at: Option<NullAt>,
    /// The first segment that is not required (level 2).
    pub(crate) absent_at: Option<NullAt>,
}

impl ResolvedPath {
    /// Whether the value can be null (design section 4.4).
    pub fn can_be_null(&self) -> bool {
        self.null_at.is_some()
    }

    /// Whether Stripe can leave out the value: a segment is not required (design section 4.4,
    /// level 2). Such a value probably has a value, but the spec does not promise it.
    pub fn may_be_absent(&self) -> bool {
        self.absent_at.is_some()
    }

    pub(crate) fn source_kind(&self) -> SourceKind {
        source_kind(&self.kind, self.last_field())
    }

    fn last_field(&self) -> Option<&str> {
        match self.segments.last() {
            Some(Segment::Field(f)) => Some(f),
            _ => None,
        }
    }

    /// The kind, in words, for the messages.
    pub(crate) fn describe(&self) -> String {
        if self.source_kind() == SourceKind::Id && matches!(self.kind, Kind::Text { .. }) {
            return "ID, at most 255 characters".to_string();
        }
        describe(&self.kind)
    }
}

/// The source kind of a Stripe kind. A text field named `id` is an ID.
pub(crate) fn source_kind(kind: &Kind, field: Option<&str>) -> SourceKind {
    match kind {
        Kind::UnixTime => SourceKind::UnixTime,
        Kind::DateTime => SourceKind::DateTime,
        Kind::Integer => SourceKind::Integer,
        Kind::Number => SourceKind::Number,
        Kind::Decimal => SourceKind::Decimal,
        Kind::Boolean => SourceKind::Boolean,
        Kind::Enum(values) => SourceKind::Enum {
            longest: values.iter().map(|v| v.chars().count()).max().unwrap_or(0),
        },
        Kind::Currency => SourceKind::Currency,
        Kind::Text { .. } if field == Some("id") => SourceKind::Id,
        Kind::Text { max_length } => SourceKind::Text { limit: *max_length },
        Kind::Reference { .. } => SourceKind::Id,
        Kind::Object(_)
        | Kind::Map(_)
        | Kind::Array(_)
        | Kind::List(_)
        | Kind::Shapes(_)
        | Kind::Any => SourceKind::Json,
    }
}

/// A kind, in words, for the messages.
pub(crate) fn describe(kind: &Kind) -> String {
    match kind {
        Kind::UnixTime => "Unix time, in seconds".into(),
        Kind::DateTime => "date and time, as text".into(),
        Kind::Integer => "integer".into(),
        Kind::Number => "number".into(),
        Kind::Decimal => "decimal number, as text".into(),
        Kind::Boolean => "boolean".into(),
        Kind::Enum(values) => format!("text, one of {} values", values.len()),
        Kind::Currency => "currency code, 3 letters".into(),
        Kind::Text {
            max_length: Some(n),
        } => format!("text, at most {n} characters"),
        Kind::Text { max_length: None } => "text".into(),
        Kind::Reference { targets } => format!("reference to {} (the ID)", targets_words(targets)),
        Kind::Object(shape) => match shape.name() {
            Some(name) => format!("object ({name})"),
            None => "object".into(),
        },
        Kind::Map(_) => "map of keys to values".into(),
        Kind::Array(item) => format!("array of: {}", describe(item)),
        Kind::List(item) => format!("list of: {}", describe(item)),
        Kind::Shapes(_) => "value with several shapes".into(),
        Kind::Any => "JSON value".into(),
    }
}

/// "a customer", "a bank_account, a card or a source".
pub(crate) fn targets_words(targets: &[String]) -> String {
    let words: Vec<String> = targets.iter().map(|t| format!("a {t}")).collect();
    match words.as_slice() {
        [] => "an object".into(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

/// Why a walk failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WalkError {
    /// The segment is not a field. `known` lists the fields at that point.
    NotAField {
        at: usize,
        known: Vec<String>,
        parent: String,
    },
    /// The path goes into an array or a list.
    IntoArray { at: usize },
    /// The path goes through a reference.
    ThroughReference { at: usize, targets: Vec<String> },
    /// The path goes into a value that is not an object.
    NotAnObject { at: usize, kind: String },
    /// The path uses a dot on a map: the key must be in brackets.
    MapNeedsKey { at: usize },
    /// The path uses a map key on an object: a field needs a dot.
    KeyOnObject { at: usize },
}

impl WalkError {
    pub(crate) fn at(&self) -> usize {
        match self {
            WalkError::NotAField { at, .. }
            | WalkError::IntoArray { at }
            | WalkError::ThroughReference { at, .. }
            | WalkError::NotAnObject { at, .. }
            | WalkError::MapNeedsKey { at }
            | WalkError::KeyOnObject { at } => *at,
        }
    }
}

/// Walks a parsed path from the object shape `root`.
pub(crate) fn walk(
    text: &str,
    root: &Shape,
    parsed: Vec<(Segment, Range<usize>)>,
) -> Result<ResolvedPath, WalkError> {
    let mut kind = Kind::Object(root.clone());
    // Level 1: the first segment that can be null. Level 2: the first segment that is not
    // required, so that Stripe can leave it out (design section 4.4).
    let mut null_at = None;
    let mut absent_at = None;
    for (i, (segment, _)) in parsed.iter().enumerate() {
        let parent = match i {
            0 => root.name().unwrap_or("object").to_string(),
            _ => match &parsed[i - 1].0 {
                Segment::Field(f) | Segment::Key(f) => f.clone(),
            },
        };
        let (next, reason, description) = step(&kind, segment, i, &parent)?;
        if let Some(reason) = reason {
            let slot = match reason {
                NullReason::NotRequired => &mut absent_at,
                _ => &mut null_at,
            };
            if slot.is_none() {
                *slot = Some(NullAt {
                    segment: i,
                    reason,
                    description,
                });
            }
        }
        kind = next;
    }
    let (segments, spans) = parsed.into_iter().unzip();
    Ok(ResolvedPath {
        text: text.to_string(),
        segments,
        spans,
        kind,
        null_at,
        absent_at,
    })
}

fn field_reason(f: &Field) -> Option<NullReason> {
    if f.nullable {
        Some(NullReason::Nullable)
    } else if !f.required {
        Some(NullReason::NotRequired)
    } else {
        None
    }
}

/// One step of the walk: the kind of the value after `segment`, why it can be null, and the
/// description of the field.
fn step(
    kind: &Kind,
    segment: &Segment,
    at: usize,
    parent: &str,
) -> Result<(Kind, Option<NullReason>, String), WalkError> {
    match (kind, segment) {
        (Kind::Object(shape), Segment::Field(name)) => {
            let f = shape.field(name).ok_or_else(|| WalkError::NotAField {
                at,
                known: shape.fields().into_iter().map(|f| f.name).collect(),
                parent: parent.to_string(),
            })?;
            let reason = field_reason(&f);
            Ok((f.kind, reason, f.description))
        }
        (Kind::Shapes(alts), Segment::Field(name)) => {
            let found: Vec<Field> = alts
                .iter()
                .filter_map(|k| match k {
                    Kind::Object(s) => s.field(name),
                    _ => None,
                })
                .collect();
            if found.is_empty() {
                let mut known: Vec<String> = alts
                    .iter()
                    .filter_map(|k| match k {
                        Kind::Object(s) => Some(s.fields()),
                        _ => None,
                    })
                    .flatten()
                    .map(|f| f.name)
                    .collect();
                known.sort();
                known.dedup();
                return Err(WalkError::NotAField {
                    at,
                    known,
                    parent: parent.to_string(),
                });
            }
            let reason = if found.len() < alts.len() {
                Some(NullReason::SomeShapes)
            } else {
                let reasons: Vec<NullReason> = found.iter().filter_map(field_reason).collect();
                if reasons.contains(&NullReason::Nullable) {
                    Some(NullReason::Nullable)
                } else {
                    reasons.into_iter().next()
                }
            };
            let mut kinds: Vec<Kind> = Vec::new();
            for f in &found {
                if !kinds.contains(&f.kind) {
                    kinds.push(f.kind.clone());
                }
            }
            let next = if kinds.len() == 1 {
                kinds.remove(0)
            } else {
                Kind::Shapes(kinds)
            };
            Ok((next, reason, found[0].description.clone()))
        }
        (Kind::Map(value), Segment::Key(_)) => {
            Ok(((**value).clone(), Some(NullReason::MapKey), String::new()))
        }
        (Kind::Any, Segment::Key(_)) => Ok((Kind::Any, Some(NullReason::MapKey), String::new())),
        (Kind::Any, Segment::Field(_)) => {
            Ok((Kind::Any, Some(NullReason::NotRequired), String::new()))
        }
        (Kind::Map(_), Segment::Field(_)) => Err(WalkError::MapNeedsKey { at }),
        (Kind::Object(_) | Kind::Shapes(_), Segment::Key(_)) => Err(WalkError::KeyOnObject { at }),
        (Kind::Array(_) | Kind::List(_), _) => Err(WalkError::IntoArray { at }),
        (Kind::Reference { targets }, _) => Err(WalkError::ThroughReference {
            at,
            targets: targets.clone(),
        }),
        (other, _) => Err(WalkError::NotAnObject {
            at,
            kind: describe(other),
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;
    use ductkit_stripe_schema::ApiVersion;
    use ductkit_stripe_schema::walk::object_shape;

    fn f(s: &str) -> Segment {
        Segment::Field(s.into())
    }

    fn segs(text: &str) -> Vec<Segment> {
        parse(text).unwrap().into_iter().map(|(s, _)| s).collect()
    }

    #[test]
    fn parses_fields_and_map_keys() {
        assert_eq!(segs("email"), vec![f("email")]);
        assert_eq!(
            segs("invoice_settings.default_payment_method"),
            vec![f("invoice_settings"), f("default_payment_method")]
        );
        assert_eq!(
            segs("metadata[\"order.id\"]"),
            vec![f("metadata"), Segment::Key("order.id".into())]
        );
        assert_eq!(
            segs("metadata[\"a\\\"b\"]"),
            vec![f("metadata"), Segment::Key("a\"b".into())]
        );
        let spans: Vec<_> = parse("a.bc").unwrap().into_iter().map(|(_, r)| r).collect();
        assert_eq!(spans, vec![0..1, 2..4]);
    }

    #[test]
    fn rejects_bad_syntax_with_a_position() {
        assert_eq!(parse("metadata[order_id]").unwrap_err().at, 9);
        assert_eq!(parse("a..b").unwrap_err().at, 2);
        assert_eq!(parse("a.").unwrap_err().at, 2);
        assert!(parse("").is_err());
        assert!(parse("metadata[\"x\"").is_err());
        assert!(parse("metadata[\"x").is_err());
        assert!(parse("a b").is_err());
        assert!(parse("lines[0]").is_err());
    }

    fn walk_on(object: &str, text: &str) -> Result<ResolvedPath, WalkError> {
        let root = object_shape(ApiVersion::Endive, object).unwrap();
        walk(text, &root, parse(text).unwrap())
    }

    #[test]
    fn a_required_field_always_has_a_value() {
        let p = walk_on("customer", "created").unwrap();
        assert_eq!(p.kind, Kind::UnixTime);
        assert!(!p.can_be_null());
        assert_eq!(p.source_kind(), SourceKind::UnixTime);
        let id = walk_on("customer", "id").unwrap();
        assert_eq!(id.source_kind(), SourceKind::Id);
        assert_eq!(id.describe(), "ID, at most 255 characters");
    }

    #[test]
    fn a_nullable_field_names_its_segment() {
        let p = walk_on("customer", "email").unwrap();
        assert_eq!(p.null_at.as_ref().unwrap().segment, 0);
        assert_eq!(p.null_at.unwrap().reason, NullReason::Nullable);
    }

    #[test]
    fn the_first_segment_that_can_be_null_is_named() {
        // invoice.customer_address is nullable; invoice.status_transitions is required.
        let p = walk_on("invoice", "status_transitions.paid_at").unwrap();
        assert_eq!(p.kind, Kind::UnixTime);
        let n = p.null_at.unwrap();
        assert_eq!((n.segment, n.reason), (1, NullReason::Nullable));
        // invoice_settings is not required (level 2); default_payment_method is nullable
        // (level 1). The first segment that can be null is default_payment_method.
        let p = walk_on("customer", "invoice_settings.default_payment_method").unwrap();
        let n = p.null_at.clone().unwrap();
        assert_eq!((n.segment, n.reason), (1, NullReason::Nullable));
        let a = p.absent_at.clone().unwrap();
        assert_eq!((a.segment, a.reason), (0, NullReason::NotRequired));
        assert!(p.can_be_null() && p.may_be_absent());
    }

    #[test]
    fn a_field_that_is_not_required_and_not_nullable_probably_has_a_value() {
        let p = walk_on("customer", "balance").unwrap();
        assert!(!p.can_be_null());
        assert!(p.may_be_absent());
        assert_eq!(p.absent_at.unwrap().reason, NullReason::NotRequired);
        let created = walk_on("customer", "created").unwrap();
        assert!(!created.can_be_null() && !created.may_be_absent());
    }

    #[test]
    fn a_path_can_end_at_a_reference_and_gives_the_id() {
        let p = walk_on("customer", "invoice_settings.default_payment_method").unwrap();
        assert_eq!(p.source_kind(), SourceKind::Id);
        assert_eq!(p.describe(), "reference to a payment_method (the ID)");
    }

    #[test]
    fn a_map_key_can_be_null() {
        let p = walk_on("customer", "metadata[\"order.id\"]").unwrap();
        assert_eq!(p.source_kind(), SourceKind::Text { limit: Some(500) });
        assert!(p.can_be_null());
    }

    #[test]
    fn objects_lists_and_arrays_are_json() {
        assert_eq!(
            walk_on("invoice", "lines").unwrap().source_kind(),
            SourceKind::Json
        );
        assert_eq!(
            walk_on("customer", "address").unwrap().source_kind(),
            SourceKind::Json
        );
        assert_eq!(
            walk_on("customer", "metadata").unwrap().source_kind(),
            SourceKind::Json
        );
        assert_eq!(
            walk_on("checkout.session", "payment_method_types")
                .unwrap()
                .source_kind(),
            SourceKind::Json
        );
    }

    #[test]
    fn a_path_into_several_shapes_continues_when_a_shape_has_the_field() {
        let tip = walk_on("payment_intent", "amount_details.tip").unwrap();
        assert!(matches!(tip.kind, Kind::Object(_)));
        let tax = walk_on("payment_intent", "amount_details.tax").unwrap();
        assert!(tax.can_be_null());
        let err = walk_on("payment_intent", "amount_details.nope").unwrap_err();
        let WalkError::NotAField { at, known, .. } = err else {
            panic!()
        };
        assert_eq!(at, 1);
        assert!(known.contains(&"tip".to_string()) && known.contains(&"tax".to_string()));
    }

    #[test]
    fn errors_name_the_segment() {
        let WalkError::NotAField { at, known, parent } = walk_on("customer", "emial").unwrap_err()
        else {
            panic!()
        };
        assert_eq!((at, parent.as_str()), (0, "customer"));
        assert!(known.contains(&"email".to_string()));
        assert_eq!(
            walk_on("invoice", "lines.data").unwrap_err(),
            WalkError::IntoArray { at: 1 }
        );
        assert_eq!(
            walk_on("checkout.session", "payment_method_types.x").unwrap_err(),
            WalkError::IntoArray { at: 1 }
        );
        assert_eq!(
            walk_on("customer", "default_source.id").unwrap_err(),
            WalkError::ThroughReference {
                at: 1,
                targets: vec!["bank_account".into(), "card".into(), "source".into()]
            }
        );
        assert!(matches!(
            walk_on("customer", "email.domain").unwrap_err(),
            WalkError::NotAnObject { at: 1, .. }
        ));
        assert_eq!(
            walk_on("customer", "metadata.order_id").unwrap_err(),
            WalkError::MapNeedsKey { at: 1 }
        );
        assert_eq!(
            walk_on("customer", "invoice_settings[\"footer\"]").unwrap_err(),
            WalkError::KeyOnObject { at: 1 }
        );
    }
}
