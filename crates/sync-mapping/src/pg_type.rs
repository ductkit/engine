//! Postgres type names (with aliases) and the type rules of design section 4.5.

/// A Postgres type, as the check knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgType {
    SmallInt,
    Integer,
    BigInt,
    /// `numeric` has neither; `numeric(p)` has the scale 0.
    Numeric {
        precision: Option<u32>,
        scale: Option<u32>,
    },
    Real,
    Double,
    Boolean,
    Text,
    Varchar(Option<u32>),
    Char(u32),
    Citext,
    Timestamptz,
    Timestamp,
    Jsonb,
    Json,
    Array(Box<PgType>),
    /// A built-in type that holds no Stripe value, for example `uuid` or `date`.
    Builtin(String),
    /// A type that is not built in: an enum, a domain or the type of an extension.
    Other(String),
}

/// The built-in types that hold no Stripe value.
const OTHER_BUILTINS: &[&str] = &[
    "date",
    "time",
    "timetz",
    "time with time zone",
    "time without time zone",
    "interval",
    "uuid",
    "bytea",
    "inet",
    "cidr",
    "macaddr",
    "macaddr8",
    "money",
    "xml",
    "oid",
    "point",
    "line",
    "lseg",
    "box",
    "path",
    "polygon",
    "circle",
    "tsvector",
    "tsquery",
    "bit",
    "bit varying",
    "varbit",
    "int4range",
    "int8range",
    "numrange",
    "tsrange",
    "tstzrange",
    "daterange",
    "serial",
    "serial4",
    "bigserial",
    "serial8",
    "smallserial",
    "serial2",
    "name",
    "jsonpath",
    "pg_lsn",
    "txid_snapshot",
    "pg_snapshot",
    "regclass",
];

/// Parses a Postgres type name, as written in a mapping or as given by `format_type`. The error
/// says what is wrong.
pub fn parse(text: &str) -> Result<PgType, String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("The type is empty.".to_string());
    }
    if let Some(inner) = t.strip_suffix("[]") {
        return Ok(PgType::Array(Box::new(parse(inner)?)));
    }
    let (base, args) = match t.find('(') {
        Some(open) => {
            let close = t[open..]
                .find(')')
                .map(|c| open + c)
                .ok_or_else(|| "The type has a \"(\" without a \")\".".to_string())?;
            let args = t[open + 1..close]
                .split(',')
                .map(|a| {
                    a.trim().parse::<u32>().map_err(|_| {
                        format!("\"{}\" in the parentheses is not a number.", a.trim())
                    })
                })
                .collect::<Result<Vec<u32>, String>>()?;
            (format!("{} {}", &t[..open], &t[close + 1..]), Some(args))
        }
        None => (t.to_string(), None),
    };
    if base.contains(['(', ')']) {
        return Err("The type has parentheses in the wrong place.".to_string());
    }
    let base = base.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = base.to_lowercase();
    let mut name = lower.as_str();
    if let Some((schema, last)) = lower.rsplit_once('.')
        && (schema == "pg_catalog" || schema == "public")
        && is_known(last)
    {
        name = last;
    }
    let bad_args = || {
        Err(format!(
            "The type \"{name}\" does not take these values in parentheses."
        ))
    };
    let ty = match (name, args.as_deref()) {
        ("smallint" | "int2", None) => PgType::SmallInt,
        ("integer" | "int" | "int4", None) => PgType::Integer,
        ("bigint" | "int8", None) => PgType::BigInt,
        ("numeric" | "decimal", None) => PgType::Numeric {
            precision: None,
            scale: None,
        },
        ("numeric" | "decimal", Some(&[p])) if (1..=1000).contains(&p) => PgType::Numeric {
            precision: Some(p),
            scale: Some(0),
        },
        ("numeric" | "decimal", Some(&[p, s])) if (1..=1000).contains(&p) && s <= p => {
            PgType::Numeric {
                precision: Some(p),
                scale: Some(s),
            }
        }
        ("real" | "float4", None) => PgType::Real,
        ("double precision" | "float8" | "float", None) => PgType::Double,
        ("float", Some(&[p])) if (1..=24).contains(&p) => PgType::Real,
        ("float", Some(&[p])) if (25..=53).contains(&p) => PgType::Double,
        ("boolean" | "bool", None) => PgType::Boolean,
        ("text", None) => PgType::Text,
        ("varchar" | "character varying", None) => PgType::Varchar(None),
        ("varchar" | "character varying", Some(&[n])) if n >= 1 => PgType::Varchar(Some(n)),
        ("char" | "character" | "bpchar", None) => PgType::Char(1),
        ("char" | "character" | "bpchar", Some(&[n])) if n >= 1 => PgType::Char(n),
        ("citext", None) => PgType::Citext,
        ("timestamptz" | "timestamp with time zone", None) => PgType::Timestamptz,
        ("timestamptz" | "timestamp with time zone", Some(&[p])) if p <= 6 => PgType::Timestamptz,
        ("timestamp" | "timestamp without time zone", None) => PgType::Timestamp,
        ("timestamp" | "timestamp without time zone", Some(&[p])) if p <= 6 => PgType::Timestamp,
        ("jsonb", None) => PgType::Jsonb,
        ("json", None) => PgType::Json,
        (n, _) if OTHER_BUILTINS.contains(&n) => PgType::Builtin(n.to_string()),
        (n, _) if is_known(n) => return bad_args(),
        (_, None) if is_type_name(&base) => PgType::Other(base),
        (_, Some(_)) if is_type_name(&base) => PgType::Other(t.to_string()),
        _ => return Err(format!("\"{t}\" is not a type name.")),
    };
    Ok(ty)
}

/// Whether `name` (in lower case) is the name of a built-in type that the parser knows.
fn is_known(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "smallint",
        "int2",
        "integer",
        "int",
        "int4",
        "bigint",
        "int8",
        "numeric",
        "decimal",
        "real",
        "float4",
        "double precision",
        "float8",
        "float",
        "boolean",
        "bool",
        "text",
        "varchar",
        "character varying",
        "char",
        "character",
        "bpchar",
        "citext",
        "timestamptz",
        "timestamp with time zone",
        "timestamp",
        "timestamp without time zone",
        "jsonb",
        "json",
    ];
    NAMES.contains(&name) || OTHER_BUILTINS.contains(&name)
}

/// Whether `s` is a type name that can be schema-qualified: identifiers, plain or in double
/// quotes, separated by dots.
fn is_type_name(s: &str) -> bool {
    let mut parts = Vec::new();
    let mut rest = s;
    loop {
        if let Some(quoted) = rest.strip_prefix('"') {
            let Some(end) = quoted.find('"') else {
                return false;
            };
            if end == 0 {
                return false;
            }
            parts.push(true);
            rest = &quoted[end + 1..];
        } else {
            let end = rest.find('.').unwrap_or(rest.len());
            let part = &rest[..end];
            let mut chars = part.chars();
            let first_ok = chars.next().is_some_and(|c| c.is_alphabetic() || c == '_');
            if !first_ok || !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$') {
                return false;
            }
            parts.push(true);
            rest = &rest[end..];
        }
        if rest.is_empty() {
            return parts.len() <= 2;
        }
        let Some(next) = rest.strip_prefix('.') else {
            return false;
        };
        rest = next;
    }
}

impl PgType {
    /// The short name of the type, as used in the messages and in the DDL.
    pub fn name(&self) -> String {
        match self {
            PgType::SmallInt => "smallint".into(),
            PgType::Integer => "integer".into(),
            PgType::BigInt => "bigint".into(),
            PgType::Numeric {
                precision: None, ..
            } => "numeric".into(),
            PgType::Numeric {
                precision: Some(p),
                scale: None | Some(0),
            } => format!("numeric({p})"),
            PgType::Numeric {
                precision: Some(p),
                scale: Some(s),
            } => format!("numeric({p},{s})"),
            PgType::Real => "real".into(),
            PgType::Double => "double precision".into(),
            PgType::Boolean => "boolean".into(),
            PgType::Text => "text".into(),
            PgType::Varchar(None) => "varchar".into(),
            PgType::Varchar(Some(n)) => format!("varchar({n})"),
            PgType::Char(n) => format!("char({n})"),
            PgType::Citext => "citext".into(),
            PgType::Timestamptz => "timestamptz".into(),
            PgType::Timestamp => "timestamp".into(),
            PgType::Jsonb => "jsonb".into(),
            PgType::Json => "json".into(),
            PgType::Array(inner) => format!("{}[]", inner.name()),
            PgType::Builtin(s) | PgType::Other(s) => s.clone(),
        }
    }
}

/// The kind of a source, for the type rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceKind {
    UnixTime,
    DateTime,
    Integer,
    Number,
    Decimal,
    Boolean,
    /// Text with a fixed set of values; `longest` is the length of the longest value.
    Enum {
        longest: usize,
    },
    Currency,
    /// Text; `limit` is the `maxLength` of the spec.
    Text {
        limit: Option<u64>,
    },
    /// An ID or a reference: text of at most 255 characters.
    Id,
    /// An object, a map, an array, a list or a value with several shapes.
    Json,
    /// The system columns `id` and `account`.
    SysId,
    /// The system columns `fetched_at`, `synced_at` and `deleted_at`.
    SysTime,
    /// The system column `seq`.
    Seq,
    /// The system column `api_version`.
    ApiVersion,
}

/// The result of a type rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    Ok,
    /// The type can hold the value today, but can fail or lose information later. The text says why.
    Warning(String),
    /// The type cannot hold the value. The text says why.
    Error(String),
    /// The type is not built in. Stage 1 cannot check it.
    Unknown,
}

impl SourceKind {
    /// The allowed types, recommended first, each with a note for the messages.
    pub(crate) fn allowed(&self) -> Vec<(String, &'static str)> {
        let s = |t: &str, note: &'static str| (t.to_string(), note);
        match self {
            SourceKind::UnixTime => vec![
                s("timestamptz", "The engine writes the time as a timestamp."),
                s("bigint", "The engine writes the number of seconds."),
            ],
            SourceKind::DateTime => vec![
                s("timestamptz", "The engine writes the time as a timestamp."),
                s("text", "The engine writes the text that Stripe sends."),
            ],
            SourceKind::Integer => vec![
                s("bigint", "It holds all the integers that Stripe sends."),
                s("numeric", "It holds integers of any size."),
            ],
            SourceKind::Number => vec![
                s(
                    "double precision",
                    "It holds the number as Stripe sends it.",
                ),
                s("numeric", "It holds the number with all its digits."),
            ],
            SourceKind::Decimal => vec![
                s(
                    "numeric",
                    "It holds the decimal number with all its digits.",
                ),
                s("text", "The engine writes the text that Stripe sends."),
            ],
            SourceKind::Boolean => vec![s("boolean", "")],
            SourceKind::Enum { longest } => vec![
                s(
                    "text",
                    "It holds all the values, also values that Stripe adds later.",
                ),
                (
                    format!("varchar({})", (*longest).max(1)),
                    "It holds the longest value of today.",
                ),
            ],
            SourceKind::Currency => vec![
                s("text", "It holds the currency code."),
                s("char(3)", "Currency codes have 3 letters."),
            ],
            SourceKind::Text { limit } => {
                let mut v = vec![s("text", "It holds text of any length.")];
                if let Some(n) = limit {
                    v.push((
                        format!("varchar({n})"),
                        "It holds the longest text that Stripe documents.",
                    ));
                }
                v
            }
            SourceKind::Id | SourceKind::SysId => vec![
                s("text", "It holds IDs of any length."),
                s("varchar(255)", "Stripe IDs have at most 255 characters."),
            ],
            SourceKind::Json => vec![
                s(
                    "jsonb",
                    "The engine writes the JSON value. You can query it with JSON operators.",
                ),
                s("json", "The engine writes the JSON text."),
            ],
            SourceKind::SysTime => vec![s(
                "timestamptz",
                "The engine writes the time as a timestamp.",
            )],
            SourceKind::Seq => vec![
                s("bigint", "It holds the ordering number."),
                s("numeric", "It holds the ordering number."),
            ],
            SourceKind::ApiVersion => vec![
                s("text", "It holds the API version."),
                s("varchar(32)", "It holds the API versions of today."),
            ],
        }
    }

    pub(crate) fn recommended(&self) -> PgType {
        let (name, _) = &self.allowed()[0];
        parse(name).expect("the allowed types are valid")
    }
}

const NO_ZONE: &str = "The type \"timestamp\" has no time zone. Postgres converts the time with the \
                       time zone of the session, so the stored value depends on the session.";

/// Applies the type rules of section 4.5.
pub(crate) fn judge(kind: &SourceKind, ty: &PgType) -> Verdict {
    use PgType as T;
    use SourceKind as K;
    if let T::Other(_) = ty {
        return Verdict::Unknown;
    }
    let name = ty.name();
    let cannot = |what: &str| Verdict::Error(format!("The type \"{name}\" cannot hold {what}."));
    let numeric_digits = |p: u32, s: u32| p.saturating_sub(s);
    match (kind, ty) {
        (K::UnixTime, T::Timestamptz | T::BigInt) => Verdict::Ok,
        (K::UnixTime, T::Timestamp) => Verdict::Warning(NO_ZONE.to_string()),
        (K::UnixTime, T::Integer) => Verdict::Error(
            "The type \"integer\" holds numbers up to 2147483647. Unix times become larger than \
             that on 2038-01-19. After that date, each write to this table fails."
                .to_string(),
        ),
        (K::UnixTime, _) => cannot("a Unix time"),

        (K::DateTime, T::Timestamptz | T::Text) => Verdict::Ok,
        (K::DateTime, T::Timestamp) => Verdict::Warning(NO_ZONE.to_string()),
        (K::DateTime, _) => cannot("a date and time"),

        (K::Integer, T::BigInt | T::Numeric { precision: None, .. }) => Verdict::Ok,
        (K::Integer, T::Numeric { precision: Some(p), scale }) => {
            let digits = numeric_digits(*p, scale.unwrap_or(0));
            if digits >= 19 {
                Verdict::Ok
            } else {
                Verdict::Warning(format!(
                    "The type \"{name}\" holds integers of at most {digits} digits. Stripe sends \
                     integers of up to 19 digits. A larger value makes the write fail."
                ))
            }
        }
        (K::Integer, T::Integer | T::SmallInt) => Verdict::Warning(format!(
            "The type \"{name}\" holds numbers up to {}. Amounts in currencies such as JPY or IDR \
             can be larger. A larger value makes the write fail.",
            if *ty == T::Integer { "2147483647" } else { "32767" }
        )),
        (K::Integer, _) => cannot("an integer"),

        (K::Number, T::Double | T::Numeric { precision: None, .. }) => Verdict::Ok,
        (K::Number, T::Numeric { .. }) => Verdict::Warning(format!(
            "The type \"{name}\" has a fixed number of digits. A number with more digits is rounded \
             or makes the write fail."
        )),
        (K::Number, T::Real) => Verdict::Warning(
            "The type \"real\" keeps only about 6 digits. Postgres rounds numbers with more digits."
                .to_string(),
        ),
        (K::Number, _) => cannot("a number"),

        (K::Decimal, T::Numeric { precision: None, .. } | T::Text) => Verdict::Ok,
        (K::Decimal, T::Numeric { .. }) => Verdict::Warning(format!(
            "Stripe sends decimal numbers with up to 12 digits after the decimal point. The type \
             \"{name}\" can be too small: Postgres rounds the value or the write fails."
        )),
        (K::Decimal, T::Real | T::Double) => Verdict::Error(format!(
            "The type \"{name}\" is a floating point type. It cannot hold all the digits of a \
             decimal number, so the value changes."
        )),
        (K::Decimal, _) => cannot("a decimal number"),

        (K::Boolean, T::Boolean) => Verdict::Ok,
        (K::Boolean, _) => cannot("a boolean"),

        (K::Enum { .. }, T::Text | T::Varchar(None)) => Verdict::Ok,
        (K::Enum { longest }, T::Varchar(Some(n))) => {
            if *n as usize >= *longest {
                Verdict::Ok
            } else {
                Verdict::Warning(format!(
                    "The longest value has {longest} characters, but the type \"{name}\" holds \
                     at most {n}. A longer value makes the write fail."
                ))
            }
        }
        (K::Enum { .. }, _) => cannot("text"),

        (K::Currency, T::Text | T::Char(3) | T::Varchar(None)) => Verdict::Ok,
        (K::Currency, T::Varchar(Some(n))) if *n >= 3 => Verdict::Ok,
        (K::Currency, _) => cannot("a currency code of 3 letters"),

        (K::Text { .. } | K::Id, T::Text | T::Citext | T::Varchar(None)) => Verdict::Ok,
        (K::Text { limit }, T::Varchar(Some(n))) => match limit {
            Some(l) if u64::from(*n) >= *l => Verdict::Ok,
            Some(l) => Verdict::Warning(format!(
                "Stripe sends text of up to {l} characters here, but the type \"{name}\" holds at \
                 most {n}. A longer text makes the write fail."
            )),
            None => Verdict::Warning(format!(
                "Stripe gives no length limit for this text, but the type \"{name}\" holds at most \
                 {n} characters. A longer text makes the write fail."
            )),
        },
        (K::Id, T::Varchar(Some(n))) => {
            if *n >= 255 {
                Verdict::Ok
            } else {
                Verdict::Warning(format!(
                    "Stripe IDs can have up to 255 characters, but the type \"{name}\" holds at \
                     most {n}. A longer ID makes the write fail."
                ))
            }
        }
        (K::Text { .. } | K::Id, _) => cannot("text"),

        (K::Json, T::Jsonb | T::Json) => Verdict::Ok,
        (K::Json, _) => cannot("a JSON value"),

        (K::SysId, T::Text | T::Varchar(None)) => Verdict::Ok,
        (K::SysId, T::Varchar(Some(n))) if *n >= 255 => Verdict::Ok,
        (K::SysId, T::Varchar(Some(n))) => Verdict::Error(format!(
            "Stripe IDs can have up to 255 characters, but the type \"{name}\" holds at most {n}."
        )),
        (K::SysId, _) => cannot("an ID"),

        (K::SysTime, T::Timestamptz) => Verdict::Ok,
        (K::SysTime, T::Timestamp) => Verdict::Warning(NO_ZONE.to_string()),
        (K::SysTime, _) => cannot("a time"),

        (K::Seq, T::BigInt | T::Numeric { precision: None, .. }) => Verdict::Ok,
        (K::Seq, T::Numeric { precision: Some(p), scale }) if *p >= 19 && scale.unwrap_or(0) == 0 => {
            Verdict::Ok
        }
        (K::Seq, _) => Verdict::Error(format!(
            "The ordering number needs at least the range of \"bigint\". The type \"{name}\" \
             does not have it."
        )),

        (K::ApiVersion, T::Text | T::Varchar(None)) => Verdict::Ok,
        (K::ApiVersion, T::Varchar(Some(n))) if *n >= 32 => Verdict::Ok,
        (K::ApiVersion, _) => cannot("an API version of up to 32 characters"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    fn p(s: &str) -> PgType {
        parse(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn parses_names_and_aliases() {
        assert_eq!(p("int8"), PgType::BigInt);
        assert_eq!(p("BIGINT"), PgType::BigInt);
        assert_eq!(p("int"), PgType::Integer);
        assert_eq!(p("int4"), PgType::Integer);
        assert_eq!(p("int2"), PgType::SmallInt);
        assert_eq!(p("timestamp with time zone"), PgType::Timestamptz);
        assert_eq!(p("timestamp(3)  with time zone"), PgType::Timestamptz);
        assert_eq!(p("timestamptz(6)"), PgType::Timestamptz);
        assert_eq!(p("timestamp without time zone"), PgType::Timestamp);
        assert_eq!(p("timestamp"), PgType::Timestamp);
        assert_eq!(p("character varying(255)"), PgType::Varchar(Some(255)));
        assert_eq!(p("varchar"), PgType::Varchar(None));
        assert_eq!(p("character(3)"), PgType::Char(3));
        assert_eq!(p("bpchar"), PgType::Char(1));
        assert_eq!(p("char"), PgType::Char(1));
        assert_eq!(
            p("numeric"),
            PgType::Numeric {
                precision: None,
                scale: None
            }
        );
        assert_eq!(
            p("numeric(19)"),
            PgType::Numeric {
                precision: Some(19),
                scale: Some(0)
            }
        );
        assert_eq!(
            p("decimal(19, 2)"),
            PgType::Numeric {
                precision: Some(19),
                scale: Some(2)
            }
        );
        assert_eq!(
            p("numeric(19,2)"),
            PgType::Numeric {
                precision: Some(19),
                scale: Some(2)
            }
        );
        assert_eq!(p("float8"), PgType::Double);
        assert_eq!(p("double precision"), PgType::Double);
        assert_eq!(p("float4"), PgType::Real);
        assert_eq!(p("bool"), PgType::Boolean);
        assert_eq!(p("jsonb"), PgType::Jsonb);
        assert_eq!(p("json"), PgType::Json);
        assert_eq!(p("citext"), PgType::Citext);
        assert_eq!(p("public.citext"), PgType::Citext);
        assert_eq!(p("pg_catalog.int8"), PgType::BigInt);
        assert_eq!(p("text[]"), PgType::Array(Box::new(PgType::Text)));
        assert_eq!(p("uuid"), PgType::Builtin("uuid".into()));
        assert_eq!(p("billing.status"), PgType::Other("billing.status".into()));
        assert_eq!(p("\"Status\""), PgType::Other("\"Status\"".into()));
    }

    #[test]
    fn rejects_bad_syntax() {
        for bad in [
            "",
            "varchar(abc)",
            "varchar(0)",
            "numeric(5,6)",
            "text(5)",
            "bigint(8)",
            "varchar(255",
            "my type;",
            "numeric(1001)",
            "timestamp(7)",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_are_short_and_round_trip() {
        for s in [
            "bigint",
            "integer",
            "smallint",
            "numeric",
            "numeric(19)",
            "numeric(19,2)",
            "real",
            "double precision",
            "boolean",
            "text",
            "varchar",
            "varchar(255)",
            "char(3)",
            "citext",
            "timestamptz",
            "timestamp",
            "jsonb",
            "json",
            "text[]",
            "uuid",
            "billing.status",
        ] {
            assert_eq!(p(s).name(), s);
        }
    }

    fn v(kind: SourceKind, ty: &str) -> Verdict {
        judge(&kind, &p(ty))
    }

    fn ok(kind: SourceKind, ty: &str) {
        assert_eq!(v(kind.clone(), ty), Verdict::Ok, "{kind:?} {ty}");
    }
    fn warn(kind: SourceKind, ty: &str) {
        assert!(
            matches!(v(kind.clone(), ty), Verdict::Warning(_)),
            "{kind:?} {ty}"
        );
    }
    fn err(kind: SourceKind, ty: &str) {
        assert!(
            matches!(v(kind.clone(), ty), Verdict::Error(_)),
            "{kind:?} {ty}"
        );
    }

    #[test]
    fn unix_time() {
        use SourceKind::UnixTime as K;
        ok(K, "timestamptz");
        ok(K, "bigint");
        warn(K, "timestamp");
        err(K, "integer");
        err(K, "text");
        err(K, "date");
        assert!(matches!(v(K, "integer"), Verdict::Error(e) if e.contains("2038-01-19")));
    }

    #[test]
    fn date_time_text() {
        use SourceKind::DateTime as K;
        ok(K, "timestamptz");
        ok(K, "text");
        warn(K, "timestamp");
        err(K, "bigint");
    }

    #[test]
    fn integer() {
        use SourceKind::Integer as K;
        ok(K, "bigint");
        ok(K, "numeric");
        ok(K, "numeric(19)");
        warn(K, "integer");
        warn(K, "smallint");
        warn(K, "numeric(10)");
        warn(K, "numeric(20,4)");
        err(K, "double precision");
        err(K, "text");
    }

    #[test]
    fn number() {
        use SourceKind::Number as K;
        ok(K, "double precision");
        ok(K, "numeric");
        warn(K, "real");
        err(K, "bigint");
        err(K, "text");
    }

    #[test]
    fn decimal_text() {
        use SourceKind::Decimal as K;
        ok(K, "numeric");
        ok(K, "text");
        warn(K, "numeric(10,2)");
        err(K, "double precision");
        err(K, "real");
        err(K, "bigint");
    }

    #[test]
    fn boolean() {
        ok(SourceKind::Boolean, "boolean");
        err(SourceKind::Boolean, "text");
        err(SourceKind::Boolean, "integer");
    }

    #[test]
    fn enum_text() {
        let k = || SourceKind::Enum { longest: 9 };
        ok(k(), "text");
        ok(k(), "varchar");
        ok(k(), "varchar(9)");
        warn(k(), "varchar(8)");
        err(k(), "integer");
        err(k(), "char(9)");
    }

    #[test]
    fn currency() {
        use SourceKind::Currency as K;
        ok(K, "text");
        ok(K, "char(3)");
        ok(K, "varchar(3)");
        ok(K, "varchar");
        err(K, "varchar(2)");
        err(K, "char(2)");
        err(K, "integer");
    }

    #[test]
    fn text_ids_and_references() {
        let t = || SourceKind::Text { limit: Some(5000) };
        ok(t(), "text");
        ok(t(), "citext");
        ok(t(), "varchar(5000)");
        ok(t(), "varchar");
        warn(t(), "varchar(255)");
        err(t(), "jsonb");
        err(t(), "integer");
        warn(SourceKind::Text { limit: None }, "varchar(100)");
        ok(SourceKind::Id, "varchar(255)");
        ok(SourceKind::Id, "text");
        warn(SourceKind::Id, "varchar(100)");
        err(SourceKind::Id, "bigint");
    }

    #[test]
    fn json_values() {
        use SourceKind::Json as K;
        ok(K, "jsonb");
        ok(K, "json");
        err(K, "text");
    }

    #[test]
    fn system_columns() {
        ok(SourceKind::SysId, "text");
        ok(SourceKind::SysId, "varchar(255)");
        ok(SourceKind::SysId, "varchar");
        err(SourceKind::SysId, "varchar(100)");
        err(SourceKind::SysId, "citext");
        ok(SourceKind::SysTime, "timestamptz");
        warn(SourceKind::SysTime, "timestamp");
        err(SourceKind::SysTime, "bigint");
        ok(SourceKind::Seq, "bigint");
        ok(SourceKind::Seq, "numeric");
        ok(SourceKind::Seq, "numeric(19)");
        ok(SourceKind::Seq, "numeric(30,0)");
        err(SourceKind::Seq, "numeric(18)");
        err(SourceKind::Seq, "numeric(20,2)");
        err(SourceKind::Seq, "integer");
        ok(SourceKind::ApiVersion, "text");
        ok(SourceKind::ApiVersion, "varchar(32)");
        err(SourceKind::ApiVersion, "varchar(10)");
    }

    #[test]
    fn a_type_that_is_not_built_in_is_unknown_and_arrays_are_errors() {
        assert_eq!(
            v(SourceKind::Enum { longest: 3 }, "billing.status"),
            Verdict::Unknown
        );
        err(SourceKind::Json, "text[]");
        err(SourceKind::Text { limit: None }, "uuid");
    }

    #[test]
    fn the_recommended_type_is_the_first_allowed_type() {
        assert_eq!(SourceKind::UnixTime.recommended(), PgType::Timestamptz);
        assert_eq!(SourceKind::Integer.recommended(), PgType::BigInt);
        assert_eq!(SourceKind::Json.recommended(), PgType::Jsonb);
        assert_eq!(SourceKind::Seq.recommended(), PgType::BigInt);
        assert_eq!(SourceKind::Number.recommended(), PgType::Double);
        for k in [
            SourceKind::UnixTime,
            SourceKind::DateTime,
            SourceKind::Integer,
            SourceKind::Number,
            SourceKind::Decimal,
            SourceKind::Boolean,
            SourceKind::Enum { longest: 4 },
            SourceKind::Currency,
            SourceKind::Text { limit: Some(10) },
            SourceKind::Id,
            SourceKind::Json,
            SourceKind::SysId,
            SourceKind::SysTime,
            SourceKind::Seq,
            SourceKind::ApiVersion,
        ] {
            assert_eq!(judge(&k, &k.recommended()), Verdict::Ok, "{k:?}");
            for (ty, _) in k.allowed() {
                assert_eq!(judge(&k, &p(&ty)), Verdict::Ok, "{k:?} {ty}");
            }
        }
    }
}
