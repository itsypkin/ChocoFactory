//! Shared serde helpers. `deserialize_map_rejecting_duplicate_keys`
//! started out private to `workflow_def.rs`; extracted here (P1-8 review
//! round 2) so `global_config.rs` can reuse the same duplicate-key guard
//! for its own `roles:` block instead of silently losing data the way a
//! plain `HashMap`/`IndexMap` deserialization would.

use std::fmt;
use std::hash::Hash;

use indexmap::IndexMap;
use serde::Deserialize;

/// `serde_yaml`'s map deserialization (like most `Deserialize` map impls)
/// just inserts each key as it's read, so a YAML mapping with a repeated
/// key — a copy-pasted stage/role name — silently keeps only the last
/// entry instead of erroring. That's exactly the kind of authoring typo
/// this exists to catch at load time, so entries are read one at a time
/// here and a repeat key is rejected instead of silently overwriting.
pub fn deserialize_map_rejecting_duplicate_keys<'de, D, T>(
    deserializer: D,
) -> Result<IndexMap<String, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    unique_map(deserializer, String::clone)
}

/// The one duplicate-key guard, over any key type. `name` spells a repeated
/// key for the error, so a raw key kind never has to be a string.
fn unique_map<'de, D, K, T>(
    deserializer: D,
    name: fn(&K) -> String,
) -> Result<IndexMap<K, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Deserialize<'de> + Hash + Eq + Clone,
    T: Deserialize<'de>,
{
    struct Visitor<K, T>(fn(&K) -> String, std::marker::PhantomData<T>);

    impl<'de, K, T> serde::de::Visitor<'de> for Visitor<K, T>
    where
        K: Deserialize<'de> + Hash + Eq + Clone,
        T: Deserialize<'de>,
    {
        type Value = IndexMap<K, T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map with unique keys")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut result = IndexMap::new();
            while let Some((key, value)) = map.next_entry::<K, T>()? {
                if result.insert(key.clone(), value).is_some() {
                    let key = (self.0)(&key);
                    return Err(serde::de::Error::custom(format!("duplicate key '{key}'")));
                }
            }
            Ok(result)
        }
    }

    deserializer.deserialize_map(Visitor(name, std::marker::PhantomData))
}

/// An optional value that is either a mapping, read with its keys and values
/// raw, or something else, kept only as a description of its YAML kind.
#[derive(Debug, Clone, PartialEq)]
pub enum RawMapOrKind {
    Map(IndexMap<serde_yaml::Value, serde_yaml::Value>),
    Other(&'static str),
}

/// For a field whose map keys are checked by their raw YAML kind (a number
/// is not a name) and whose wrong outer shapes are reported by the caller
/// with the field's name: `null` is `None`, a mapping goes through the
/// duplicate-key guard above, any other value becomes its kind.
pub fn deserialize_optional_raw_map<'de, D>(
    deserializer: D,
) -> Result<Option<RawMapOrKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{IgnoredAny, VariantAccess};

    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<RawMapOrKind>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any YAML value")
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let map = unique_map(
                serde::de::value::MapAccessDeserializer::new(map),
                |key| match key {
                    serde_yaml::Value::String(key) => key.clone(),
                    _ => "a name that is not a string".to_string(),
                },
            )?;
            Ok(Some(RawMapOrKind::Map(map)))
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(Some(RawMapOrKind::Other("a list")))
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(Some(RawMapOrKind::Other("a boolean")))
        }

        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(Some(RawMapOrKind::Other("a number")))
        }

        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(Some(RawMapOrKind::Other("a number")))
        }

        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(Some(RawMapOrKind::Other("a number")))
        }

        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(Some(RawMapOrKind::Other("a string")))
        }

        fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::EnumAccess<'de>,
        {
            let (_, variant) = data.variant::<IgnoredAny>()?;
            variant.newtype_variant::<IgnoredAny>()?;
            Ok(Some(RawMapOrKind::Other("a tagged value")))
        }
    }

    deserializer.deserialize_any(Visitor)
}

/// Distinguishes an absent field from one explicitly sent as `null` (issue
/// #88's `PATCH /projects/{id}`: `repo_path` omitted means "leave
/// unchanged", `repo_path: null` means "clear it"). Plain
/// `Option<Option<T>>` can't do this on its own — serde's derive treats a
/// missing `Option<T>` field the same as an explicit `null`, both landing
/// on `None` — so a field that needs the distinction is instead typed
/// `Option<Option<T>>` with `#[serde(default, deserialize_with =
/// "deserialize_some")]`: `default` supplies the outer `None` when the key
/// is missing entirely, and this function — only ever invoked when the key
/// *is* present — always wraps whatever it parses (including a JSON
/// `null`, which becomes `Some(None)`) in `Some`.
pub fn deserialize_some<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod deserialize_some_tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::deserialize_some;

    #[derive(Deserialize)]
    struct Body {
        #[serde(default, deserialize_with = "deserialize_some")]
        repo_path: Option<Option<String>>,
    }

    #[test]
    fn distinguishes_absent_null_and_present() {
        let absent: Body = serde_json::from_value(json!({})).unwrap();
        assert_eq!(absent.repo_path, None);

        let null: Body = serde_json::from_value(json!({ "repo_path": null })).unwrap();
        assert_eq!(null.repo_path, Some(None));

        let present: Body = serde_json::from_value(json!({ "repo_path": "/repo" })).unwrap();
        assert_eq!(present.repo_path, Some(Some("/repo".to_string())));
    }
}

#[cfg(test)]
mod raw_map_tests {
    use serde::Deserialize;

    use super::{RawMapOrKind, deserialize_optional_raw_map};

    #[derive(Debug, Deserialize)]
    struct Body {
        #[serde(default, deserialize_with = "deserialize_optional_raw_map")]
        servers: Option<RawMapOrKind>,
    }

    fn read(yaml: &str) -> Result<Option<RawMapOrKind>, serde_yaml::Error> {
        serde_yaml::from_str::<Body>(yaml).map(|body| body.servers)
    }

    /// The guard itself, with nothing else to catch a repeated key: the
    /// shape check that follows it reads only the map this decode returns.
    #[test]
    fn a_repeated_key_is_refused_by_the_guard_and_the_kinds_are_kept_raw() {
        let err = read("servers: { a: 1, b: 2, a: 3 }").unwrap_err();
        assert!(err.to_string().contains("duplicate key 'a'"), "{err}");
        let err = read("servers: { 5: x, 5: y }").unwrap_err();
        assert!(err.to_string().contains("duplicate key"), "{err}");

        assert_eq!(read("{}").unwrap(), None);
        assert_eq!(read("servers: null").unwrap(), None);
        let RawMapOrKind::Map(map) = read("servers: { 5: x, b: [1] }").unwrap().unwrap() else {
            panic!("not a map");
        };
        assert!(map.contains_key(&serde_yaml::Value::from(5)), "{map:?}");
        for (yaml, kind) in [
            ("servers: []", "a list"),
            ("servers: [{ a: 1 }]", "a list"),
            ("servers: x", "a string"),
            ("servers: 5", "a number"),
            ("servers: 1.5", "a number"),
            ("servers: -5", "a number"),
            ("servers: true", "a boolean"),
            ("servers: !tagged {}", "a tagged value"),
        ] {
            assert_eq!(
                read(yaml).unwrap(),
                Some(RawMapOrKind::Other(kind)),
                "{yaml}"
            );
        }
    }
}
