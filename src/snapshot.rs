use std::fmt;

use anyhow::Result;
use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::id::Id;
use crate::shard::Share;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub tree: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Id>,
    pub time: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard: Option<String>,
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    pub files: u64,
    pub size: u64,
    pub added: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<Share>,
}

impl Snapshot {
    pub fn encode(&self) -> Result<String> {
        Ok(toml::to_string(self)?)
    }

    pub fn decode(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }
}

impl fmt::Display for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (size, added) = (Size(self.size), Size(self.added));
        write!(f, "{} files, {size}, {added} new", self.files)
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(deserializer)?;
        hex.parse().map_err(serde::de::Error::custom)
    }
}

pub struct Size(pub u64);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut value = self.0 as f64;
        let mut units = ["B", "KB", "MB", "GB", "TB"].into_iter();
        let mut unit = units.next().unwrap_or_default();
        while value >= 999.5
            && let Some(next) = units.next()
        {
            value /= 1000.0;
            unit = next;
        }
        let digits = usize::from(unit != "B" && value < 99.95);
        write!(f, "{value:.digits$} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_round_trip() {
        let snapshot = Snapshot {
            tree: Id::of(b"tree"),
            parent: Some(Id::of(b"parent")),
            time: Timestamp::now(),
            shard: Some("north".into()),
            host: "smp-1".into(),
            message: "say \"hi\"\nand more".into(),
            files: 3,
            size: 1 << 40,
            added: 9,
            unread: vec!["world/a".into()],
            share: Some(Share {
                x: "0..".parse().unwrap(),
                worlds: vec!["world".into()],
                ..Share::default()
            }),
        };
        let text = snapshot.encode().unwrap();
        assert_eq!(Snapshot::decode(&text).unwrap(), snapshot);
    }

    #[test]
    fn sizes_are_short() {
        let shown = |size| Size(size).to_string();
        assert_eq!(shown(0), "0 B");
        assert_eq!(shown(999), "999 B");
        assert_eq!(shown(1000), "1.0 KB");
        assert_eq!(shown(999_999), "1.0 MB");
        assert_eq!(shown(164_250_000), "164 MB");
        assert_eq!(shown(5_000_000_000_000_000), "5000 TB");
    }
}
