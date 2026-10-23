//! Tri-state field for PUT bodies: an absent field keeps the existing value,
//! an explicit `null` clears it, and a value replaces it.

use serde::{Deserialize, Deserializer};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Patch<T> {
    /// Field absent from the JSON body: keep the current value.
    #[default]
    Missing,
    /// Field present as `null`: clear the value.
    Null,
    /// Field present with a value: replace.
    Value(T),
}

impl<T> Patch<T> {
    /// Resolve against the current value of a nullable field.
    pub fn apply(self, current: Option<T>) -> Option<T> {
        match self {
            Patch::Missing => current,
            Patch::Null => None,
            Patch::Value(v) => Some(v),
        }
    }

    /// `Missing` → `None`, `Null` → `Some(None)`, `Value(v)` → `Some(Some(v))`.
    pub fn into_update(self) -> Option<Option<T>> {
        match self {
            Patch::Missing => None,
            Patch::Null => Some(None),
            Patch::Value(v) => Some(Some(v)),
        }
    }
}

// Only called when the key is present (pair with `#[serde(default)]`), so a
// JSON `null` maps to `Null` rather than `Missing`.
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(v) => Patch::Value(v),
            None => Patch::Null,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Body {
        #[serde(default)]
        timeout_secs: Patch<i32>,
    }

    #[test]
    fn distinguishes_absent_null_and_value() {
        let absent: Body = serde_json::from_str("{}").unwrap();
        let null: Body = serde_json::from_str(r#"{"timeout_secs":null}"#).unwrap();
        let set: Body = serde_json::from_str(r#"{"timeout_secs":30}"#).unwrap();
        assert_eq!(absent.timeout_secs.apply(Some(5)), Some(5));
        assert_eq!(null.timeout_secs.apply(Some(5)), None);
        assert_eq!(set.timeout_secs.apply(Some(5)), Some(30));
    }
}
