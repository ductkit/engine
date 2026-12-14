//! Stripe's list envelope.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A page of objects: `{object: "list", data, has_more, url}`, plus `total_count` when the
/// list carries one. The `object` value is implied: always written, and required on read.
#[derive(Clone, Debug, PartialEq)]
pub struct List<T> {
    pub data: Vec<T>,
    pub has_more: bool,
    pub url: String,
    pub total_count: Option<u64>,
}

/// The `object` value of a list.
#[derive(Serialize, Deserialize, Clone, Copy)]
enum ListObject {
    #[serde(rename = "list")]
    List,
}

#[derive(Serialize)]
struct ListRef<'a, T> {
    object: ListObject,
    data: &'a [T],
    has_more: bool,
    url: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_count: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListOwned<T> {
    #[allow(dead_code)] // read only to require `"object": "list"`
    object: ListObject,
    data: Vec<T>,
    has_more: bool,
    url: String,
    #[serde(default)]
    total_count: Option<u64>,
}

impl<T: Serialize> Serialize for List<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ListRef {
            object: ListObject::List,
            data: &self.data,
            has_more: self.has_more,
            url: &self.url,
            total_count: self.total_count,
        }
        .serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for List<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let l = ListOwned::<T>::deserialize(deserializer)?;
        Ok(List {
            data: l.data,
            has_more: l.has_more,
            url: l.url,
            total_count: l.total_count,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use serde_json::json;

    use super::*;

    #[test]
    fn writes_and_requires_the_object_value() {
        let l = List {
            data: vec![1],
            has_more: false,
            url: "/v1/x".to_string(),
            total_count: None,
        };
        let v = json!({ "object": "list", "data": [1], "has_more": false, "url": "/v1/x" });
        assert_eq!(serde_json::to_value(&l).unwrap(), v);
        assert_eq!(serde_json::from_value::<List<i32>>(v).unwrap(), l);
        let missing = json!({ "data": [], "has_more": false, "url": "/v1/x" });
        assert!(serde_json::from_value::<List<i32>>(missing).is_err());
        let unknown = json!({ "object": "list", "data": [], "has_more": false, "url": "", "x": 1 });
        assert!(serde_json::from_value::<List<i32>>(unknown).is_err());
    }
}
