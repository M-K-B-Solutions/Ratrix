//! Zero-dependency serde adapters for `Arc`-wrapped `AppState` collections.
//!
//! `serde`'s `rc` feature is intentionally not enabled in `Cargo.toml`, so these
//! modules serialize and deserialize transparently to the exact same JSON wire
//! format as the underlying owned collections.

use std::{collections::BTreeMap, sync::Arc};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Transparent `#[serde(with = "crate::arc_serde")]` for `Arc<T>`.
pub fn serialize<T, S>(value: &Arc<T>, serializer: S) -> Result<S::Ok, S::Error>
where
    T: Serialize + ?Sized,
    S: Serializer,
{
    (**value).serialize(serializer)
}

/// Deserializes `T` and wraps it in an `Arc`.
pub fn deserialize<'de, T, D>(deserializer: D) -> Result<Arc<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(deserializer).map(Arc::new)
}

/// Transparent serde adapter for `Arc<BTreeMap<K, V>>` with plain values.
pub mod map {
    use super::*;

    pub fn serialize<K, V, S>(value: &Arc<BTreeMap<K, V>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        K: Serialize,
        V: Serialize,
        S: Serializer,
    {
        (**value).serialize(serializer)
    }

    pub fn deserialize<'de, K, V, D>(deserializer: D) -> Result<Arc<BTreeMap<K, V>>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        BTreeMap::<K, V>::deserialize(deserializer).map(Arc::new)
    }
}

/// Transparent serde adapter for `Arc<BTreeMap<String, Arc<V>>>`.
pub mod map_arc {
    use super::*;
    use serde::ser::SerializeMap;

    pub fn serialize<V, S>(
        value: &Arc<BTreeMap<String, Arc<V>>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        V: Serialize,
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(value.len()))?;
        for (key, item) in value.iter() {
            map.serialize_entry(key, &**item)?;
        }
        map.end()
    }

    pub fn deserialize<'de, V, D>(
        deserializer: D,
    ) -> Result<Arc<BTreeMap<String, Arc<V>>>, D::Error>
    where
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let raw = BTreeMap::<String, V>::deserialize(deserializer)?;
        Ok(Arc::new(
            raw.into_iter()
                .map(|(key, item)| (key, Arc::new(item)))
                .collect(),
        ))
    }
}
