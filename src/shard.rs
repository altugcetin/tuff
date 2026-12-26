use std::fmt;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Error, Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::Ignore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    min: i64,
    max: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Share {
    #[serde(skip_serializing_if = "Span::is_open")]
    pub x: Span,
    #[serde(skip_serializing_if = "Span::is_open")]
    pub z: Span,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub worlds: Vec<String>,
}

pub struct Claim {
    x: Span,
    z: Span,
    worlds: Option<Ignore>,
}

impl Default for Span {
    fn default() -> Self {
        Self {
            min: i64::MIN,
            max: i64::MAX,
        }
    }
}

impl Span {
    pub fn is_open(&self) -> bool {
        *self == Self::default()
    }

    fn holds(&self, block: i64) -> bool {
        (self.min..=self.max).contains(&block)
    }

    fn touches(&self, first: i64) -> bool {
        first <= self.max && first + 15 >= self.min
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.min > i64::MIN {
            write!(f, "{}", self.min)?;
        }
        f.write_str("..")?;
        if self.max < i64::MAX {
            write!(f, "{}", self.max)?;
        }
        Ok(())
    }
}

impl FromStr for Span {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let parse = || {
            let (min, max) = text.split_once("..")?;
            let bound = |text: &str, open| match text.trim() {
                "" => Some(open),
                text => text.parse::<i32>().ok().map(i64::from),
            };
            let min = bound(min, i64::MIN)?;
            let max = bound(max, i64::MAX)?;
            Some(Self { min, max })
        };
        let span = parse().with_context(|| format!("{text:?} is not a range like 0.. or ..-1"))?;
        ensure!(span.min <= span.max, "{text:?} is empty");
        Ok(span)
    }
}

impl Serialize for Span {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Span {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl Share {
    pub fn is_open(&self) -> bool {
        self.x.is_open() && self.z.is_open()
    }

    pub fn claim(&self) -> Result<Claim> {
        let worlds = (!self.worlds.is_empty()).then(|| Ignore::new(&self.worlds));
        Ok(Claim {
            x: self.x,
            z: self.z,
            worlds: worlds.transpose()?,
        })
    }
}

impl Claim {
    pub fn rank(&self, path: &Path) -> Option<usize> {
        let Some(worlds) = &self.worlds else {
            return Some(0);
        };
        let found = path.ancestors().find(|folder| worlds.matches(folder))?;
        Some(found.components().count())
    }

    pub fn holds(&self, (x, z): (i64, i64)) -> bool {
        self.x.holds(x * 16 + 8) && self.z.holds(z * 16 + 8)
    }

    pub fn touches(&self, (x, z): (i64, i64)) -> bool {
        self.x.touches(x * 16) && self.z.touches(z * 16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(x: &str, z: &str, worlds: &[&str]) -> Claim {
        let share = Share {
            x: x.parse().unwrap(),
            z: z.parse().unwrap(),
            worlds: worlds.iter().map(ToString::to_string).collect(),
        };
        share.claim().unwrap()
    }

    #[test]
    fn ranges_round_trip() {
        for text in ["..", "0..", "..-1", "-500..499"] {
            assert_eq!(text.parse::<Span>().unwrap().to_string(), text);
        }
        for text in ["", "5", "a..", "3..2", "1...2", "0..99999999999"] {
            assert!(text.parse::<Span>().is_err(), "{text}");
        }
    }

    #[test]
    fn quarters_do_not_overlap() {
        let quarters = [
            ("0..", "..-1"),
            ("..-1", "..-1"),
            ("..-1", "0.."),
            ("0..", "0.."),
        ]
        .map(|(x, z)| claim(x, z, &[]));
        for x in -3..3 {
            for z in -3..3 {
                let owners = quarters.iter().filter(|claim| claim.holds((x, z)));
                assert_eq!(owners.count(), 1);
                let touching = quarters.iter().filter(|claim| claim.touches((x, z)));
                assert_eq!(touching.count(), 1);
            }
        }
    }

    #[test]
    fn a_chunk_on_the_border_has_one_owner_and_touches_both() {
        let (left, right) = (claim("..499", "..", &[]), claim("500..", "..", &[]));
        assert!(left.touches((31, 0)) && right.touches((31, 0)));
        assert!(!left.holds((31, 0)) && right.holds((31, 0)));
        assert!(left.holds((30, 0)) && !right.touches((30, 0)));
    }

    #[test]
    fn the_deepest_world_ranks_highest() {
        let nether = "world/dimensions/minecraft/the_nether/region/r.0.0.mca";
        let rank = |worlds: &[&str], path: &str| claim("..", "..", worlds).rank(path.as_ref());
        assert_eq!(rank(&[], nether), Some(0));
        assert_eq!(rank(&["world"], nether), Some(1));
        assert_eq!(rank(&["the_nether"], nether), Some(4));
        assert_eq!(rank(&["world_nether"], nether), None);
        assert_eq!(rank(&["/world/dimensions/*/the_nether"], nether), Some(4));
    }
}
