use bones_framework::prelude::*;
use serde::{de::Visitor, Deserialize, Serialize};

#[cfg(target_arch = "wasm32")]
pub use wasm::StorageBackend;
#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    pub struct StorageBackend {
        storage_key: String,
    }

    impl StorageBackend {
        pub fn new(qualifier: &str, organization: &str, application: &str) -> Self {
            Self {
                storage_key: format!("{qualifier}.{organization}.{application}.storage"),
            }
        }
    }

    impl StorageApi for StorageBackend {
        fn save(&mut self, data: Vec<SchemaBox>) {
            let mut buffer = Vec::new();
            let mut serializer = serde_yaml::Serializer::new(&mut buffer);
            if let Err(err) = LoadedStorage(data).serialize(&mut serializer) {
                tracing::error!("Failed to serialize storage data: {err:?}");
                return;
            }
            let Ok(data) = String::from_utf8(buffer) else {
                tracing::error!("Serialized storage data was not valid UTF-8");
                return;
            };
            let Some(window) = web_sys::window() else {
                tracing::error!("Cannot save storage: browser window unavailable");
                return;
            };
            let Ok(Some(storage)) = window.local_storage() else {
                tracing::error!("Cannot save storage: browser localStorage unavailable");
                return;
            };
            if let Err(err) = storage.set_item(&self.storage_key, &data) {
                tracing::error!("Failed to write storage to localStorage: {err:?}");
            }
        }

        fn load(&mut self) -> Vec<SchemaBox> {
            let Some(window) = web_sys::window() else {
                return default();
            };
            let Ok(Some(storage)) = window.local_storage() else {
                return default();
            };
            let Ok(Some(data)) = storage.get_item(&self.storage_key) else {
                return default();
            };

            match serde_yaml::from_str::<LoadedStorage>(&data) {
                Ok(loaded) => loaded.0,
                Err(e) => {
                    tracing::error!(
                        "Error deserializing storage from localStorage, ignoring data, \
                        it will be overwritten when saved: {e:?}"
                    );
                    default()
                }
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::StorageBackend;
#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;

    pub struct StorageBackend {
        storage_path: Option<std::path::PathBuf>,
    }

    impl StorageBackend {
        pub fn new(qualifier: &str, organization: &str, application: &str) -> Self {
            let storage_path = match directories::ProjectDirs::from(
                qualifier,
                organization,
                application,
            ) {
                Some(dirs) => Some(dirs.data_dir().join("storage.yml")),
                None => {
                    tracing::error!(
                            "Could not determine persistent data directory for {qualifier}.{organization}.{application}; \
                            persistent storage will be disabled"
                        );
                    None
                }
            };
            Self { storage_path }
        }
    }

    impl StorageApi for StorageBackend {
        fn save(&mut self, data: Vec<SchemaBox>) {
            let Some(storage_path) = &self.storage_path else {
                return;
            };
            if let Some(parent) = storage_path.parent() {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    tracing::error!("Failed to create storage directory {:?}: {err}", parent);
                    return;
                }
            }
            let file = match std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .create(true)
                .open(storage_path)
            {
                Ok(file) => file,
                Err(err) => {
                    tracing::error!("Failed to open storage file {:?}: {err}", storage_path);
                    return;
                }
            };
            let mut serializer = serde_yaml::Serializer::new(file);
            if let Err(err) = LoadedStorage(data).serialize(&mut serializer) {
                tracing::error!("Failed to serialize storage file {:?}: {err}", storage_path);
            }
        }

        fn load(&mut self) -> Vec<SchemaBox> {
            let Some(storage_path) = &self.storage_path else {
                return default();
            };
            if storage_path.exists() {
                let result: anyhow::Result<LoadedStorage> = (|| {
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .open(storage_path)
                        .context("Failed to open storage file")?;
                    let loaded: LoadedStorage = serde_yaml::from_reader(file)
                        .context("Failed to deserialize storage file")?;

                    anyhow::Result::Ok(loaded)
                })();
                match result {
                    Ok(loaded) => loaded.0,
                    Err(e) => {
                        tracing::error!(
                            "Error deserializing storage file, ignoring file, \
                            data will be overwritten when saved: {e:?}"
                        );
                        default()
                    }
                }
            } else {
                if let Some(parent) = storage_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                default()
            }
        }
    }
}

struct LoadedStorage(Vec<SchemaBox>);
impl Serialize for LoadedStorage {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let data: HashMap<String, SchemaRef> = self
            .0
            .iter()
            .map(|x| (x.schema().full_name.to_string(), x.as_ref()))
            .collect();

        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(data.len()))?;

        for (key, value) in data {
            map.serialize_key(&key)?;
            map.serialize_value(&SchemaSerializer(value))?;
        }

        map.end()
    }
}
impl<'de> Deserialize<'de> for LoadedStorage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(LoadedStorageVisitor).map(Self)
    }
}
struct LoadedStorageVisitor;
impl<'de> Visitor<'de> for LoadedStorageVisitor {
    type Value = Vec<SchemaBox>;
    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(formatter, "Mapping of string type names to type data.")
    }
    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut data = Vec::new();
        while let Some(type_name) = map.next_key::<String>()? {
            let Some(schema) = SCHEMA_REGISTRY
                .schemas
                .iter()
                .find(|schema| schema.full_name.as_ref() == type_name)
            else {
                tracing::warn!(
                    "Cannot find schema registration for `{type_name}` while loading persisted \
                    storage. Make sure `{type_name}::register_schema()` is called before creating \
                    `BonesWgpuRenderer`, or ignore this warning if `{type_name}` is stale data \
                    from an older version of the app (it will be skipped and removed on next save)."
                );
                // Consume the value so serde's MapAccess stays aligned.
                let _ = map.next_value::<serde::de::IgnoredAny>()?;
                continue;
            };

            data.push(map.next_value_seed(SchemaDeserializer(schema))?);
        }

        Ok(data)
    }
}
