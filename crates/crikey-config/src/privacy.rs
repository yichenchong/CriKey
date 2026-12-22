//! Host-only retained-value privacy; never part of any plugin configuration layer.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(crate) const FILE_NAME: &str = ".configuration-privacy.json";
pub(crate) const MAX_BYTES: usize = 1024 * 1024;
const MAX_FIELDS: usize = 10_000;

/// Only checked canonical writers can create public authorization. Profiles,
/// session overrides, defaults and alias cells are not authorized write sources.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PublicSource {
    UserGlobal,
    PluginUser,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) was_private: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_sha256: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_source: Option<PublicSource>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Privacy {
    version: u8,
    #[serde(deserialize_with = "unique_fields")]
    fields: BTreeMap<String, Record>,
    #[serde(skip)]
    dirty: bool,
}
impl Default for Privacy {
    fn default() -> Self {
        Self {
            version: 1,
            fields: BTreeMap::new(),
            dirty: false,
        }
    }
}
impl PartialEq for Privacy {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version && self.fields == other.fields
    }
}
impl Eq for Privacy {}

fn canonical_key(key: &str) -> bool {
    if key.len() > 4096 {
        return false;
    }
    // Owner identities come from the manifest/provider, whose IDs are strings,
    // not a new ASCII identifier subset. This is the store's canonical key
    // grammar only; metadata keys never authorize filesystem targets.
    crate::store::split_setting_key(key).is_some()
}

fn unique_fields<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Record>, D::Error> {
    struct Fields;
    impl<'de> serde::de::Visitor<'de> for Fields {
        type Value = BTreeMap<String, Record>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a bounded privacy field map")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut fields = BTreeMap::new();
            while let Some((key, record)) = map.next_entry::<String, Record>()? {
                if fields.len() == MAX_FIELDS || !canonical_key(&key) || fields.insert(key, record).is_some()
                {
                    return Err(serde::de::Error::custom("invalid privacy field map"));
                }
            }
            Ok(fields)
        }
    }
    deserializer.deserialize_map(Fields)
}

impl Privacy {
    pub(crate) fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
    pub(crate) fn changed(&self) -> bool {
        self.dirty
    }
    pub(crate) fn mark_persisted(&mut self) {
        self.dirty = false;
    }
    pub(crate) fn was_private(&self, key: &str) -> bool {
        self.fields.get(key).is_some_and(|record| record.was_private)
    }
    pub(crate) fn keys(&self) -> impl Iterator<Item = &str> {
        self.fields.keys().map(String::as_str)
    }
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_BYTES {
            return Err("privacy metadata exceeds its byte limit");
        }
        let document: Self = serde_json::from_slice(bytes).map_err(|_| "invalid privacy metadata")?;
        if document.version != 1 {
            return Err("unsupported privacy metadata version");
        }
        Ok(document)
    }
    pub(crate) fn encode(&self) -> Result<Vec<u8>, &'static str> {
        if self.fields.len() > MAX_FIELDS {
            return Err("privacy metadata exceeds its field limit");
        }
        let bytes = serde_json::to_vec(self).map_err(|_| "privacy metadata could not be encoded")?;
        if bytes.len() > MAX_BYTES {
            return Err("privacy metadata exceeds its byte limit");
        }
        Ok(bytes)
    }
    pub(crate) fn remember_private(&mut self, key: &str) -> Result<(), &'static str> {
        if !canonical_key(key) {
            return Err("invalid privacy field identity");
        }
        if let Some(record) = self.fields.get_mut(key) {
            self.dirty |=
                !record.was_private || record.public_sha256.is_some() || record.public_source.is_some();
            record.was_private = true;
            record.public_sha256 = None;
            record.public_source = None;
        } else {
            if self.fields.len() == MAX_FIELDS {
                return Err("privacy metadata exceeds its field limit");
            }
            self.fields.insert(
                key.to_owned(),
                Record {
                    was_private: true,
                    public_sha256: None,
                    public_source: None,
                },
            );
            self.dirty = true;
        }
        Ok(())
    }
    pub(crate) fn public_keys(&self, source: PublicSource) -> impl Iterator<Item = &str> {
        self.fields
            .iter()
            .filter(move |(_, record)| {
                record.was_private && record.public_source == Some(source) && record.public_sha256.is_some()
            })
            .map(|(key, _)| key.as_str())
    }
    pub(crate) fn revoke_public_where(&mut self, source: PublicSource, mut revoke: impl FnMut(&str) -> bool) {
        for (key, record) in &mut self.fields {
            if record.was_private && record.public_source == Some(source) && revoke(key) {
                record.public_source = None;
                record.public_sha256 = None;
                self.dirty = true;
            }
        }
    }

    pub(crate) fn is_private(&self, key: &str, value: &str, source: Option<PublicSource>) -> bool {
        self.fields.get(key).is_some_and(|record| {
            record.was_private
                && (source.is_none()
                    || record.public_source != source
                    || match record.public_sha256 {
                        Some(witness) => <[u8; 32]>::from(Sha256::digest(value.as_bytes())) != witness,
                        None => true,
                    })
        })
    }
    pub(crate) fn authorize_public(&mut self, key: &str, value: &str, source: PublicSource) {
        if let Some(record) = self.fields.get_mut(key) {
            let witness = Some(Sha256::digest(value.as_bytes()).into());
            self.dirty |= record.public_sha256 != witness || record.public_source != Some(source);
            record.public_sha256 = witness;
            record.public_source = Some(source);
        }
    }
}
