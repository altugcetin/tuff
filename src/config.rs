use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::fsutil::write_atomic;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    pub level: i32,
    pub threads: usize,
    pub exclude: Vec<String>,
    pub keep: Keep,
    pub schedule: Schedule,
    pub hooks: Hooks,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rcon: Option<Rcon>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub remotes: BTreeMap<String, Remote>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Keep {
    pub last: usize,
    pub hourly: usize,
    pub daily: usize,
    pub weekly: usize,
    pub monthly: usize,
    pub yearly: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Schedule {
    pub every: Every,
    pub verify: Every,
    pub prune: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub failed: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Rcon {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_file: Option<PathBuf>,
    #[serde(default = "save_off")]
    pub before: Vec<String>,
    #[serde(default = "save_on")]
    pub after: Vec<String>,
    #[serde(default = "flush_time")]
    pub wait: Every,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    pub url: String,
    #[serde(default)]
    pub auto: bool,
}

impl Default for Config {
    fn default() -> Self {
        let exclude = [
            "session.lock",
            "*.tmp",
            "*.swp",
            "*.hprof",
            "/cache",
            "/libraries",
            "/logs",
            "/versions",
        ];
        Self {
            level: 6,
            threads: 0,
            exclude: exclude.map(String::from).to_vec(),
            keep: Keep::default(),
            schedule: Schedule::default(),
            hooks: Hooks::default(),
            rcon: None,
            remotes: BTreeMap::new(),
        }
    }
}

impl Default for Keep {
    fn default() -> Self {
        Self {
            last: 24,
            hourly: 48,
            daily: 14,
            weekly: 8,
            monthly: 12,
            yearly: 0,
        }
    }
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            every: Every(Duration::from_secs(3600)),
            verify: Every(Duration::from_secs(7 * 86400)),
            prune: true,
        }
    }
}

fn save_off() -> Vec<String> {
    vec!["save-off".into(), "save-all flush".into()]
}

fn save_on() -> Vec<String> {
    vec!["save-on".into()]
}

fn flush_time() -> Every {
    Every(Duration::from_secs(5))
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let read = || -> Result<Self> {
            let config: Self = toml::from_str(&fs::read_to_string(path)?)?;
            config.check()?;
            Ok(config)
        };
        read().with_context(|| format!("reading {}", path.display()))
    }

    fn check(&self) -> Result<()> {
        ensure!((1..=22).contains(&self.level), "level must be 1 to 22");
        ensure!(!self.schedule.every.0.is_zero(), "every must not be zero");
        if let Some(rcon) = &self.rcon {
            let given = rcon.password.is_some() != rcon.password_file.is_some();
            ensure!(given, "rcon needs either password or password-file");
        }
        Ignore::new(&self.exclude)?;
        Ok(())
    }

    pub fn add_remote(path: &Path, name: &str, remote: Remote) -> Result<()> {
        let mut config = Self::load(path)?;
        ensure!(
            !config.remotes.contains_key(name),
            "remote {name} exists already"
        );
        let table = BTreeMap::from([(name, &remote)]);
        let added = toml::to_string(&BTreeMap::from([("remotes", table)]))?;
        let text = format!("{}\n\n{added}", fs::read_to_string(path)?.trim_end());
        let written: Self = toml::from_str(&text)?;
        config.remotes.insert(name.to_owned(), remote);
        ensure!(
            written == config,
            "add the remote to {} by hand",
            path.display()
        );
        write_atomic(path, text.as_bytes())
    }

    pub fn threads(&self) -> usize {
        match self.threads {
            0 => {
                let cores = std::thread::available_parallelism().map_or(1, usize::from);
                cores.div_ceil(2).min(8)
            }
            threads => threads,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Every(pub Duration);

impl fmt::Display for Every {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.0.as_secs();
        let units = [(86400, 'd'), (3600, 'h'), (60, 'm')];
        let unit = units
            .iter()
            .find(|(size, _)| seconds > 0 && seconds.is_multiple_of(*size));
        let (size, name) = unit.unwrap_or(&(1, 's'));
        write!(f, "{}{name}", seconds / size)
    }
}

impl Serialize for Every {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Every {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        duration(&text).map(Self).map_err(serde::de::Error::custom)
    }
}

pub fn duration(text: &str) -> Result<Duration> {
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let unit = match unit.trim() {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 7 * 86400,
        _ => anyhow::bail!("{text:?} is not a duration like 30m, 6h or 7d"),
    };
    let seconds = number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(unit));
    let seconds = seconds.with_context(|| format!("{text:?} is not a duration"))?;
    Ok(Duration::from_secs(seconds))
}

pub struct Ignore(GlobSet);

impl Ignore {
    pub fn new(patterns: &[String]) -> Result<Self> {
        let mut set = GlobSetBuilder::new();
        for pattern in patterns {
            let glob = match pattern.trim_end_matches('/') {
                pattern if !pattern.contains('/') => format!("**/{pattern}"),
                pattern => pattern.trim_start_matches('/').to_owned(),
            };
            set.add(GlobBuilder::new(&glob).literal_separator(true).build()?);
        }
        Ok(Self(set.build()?))
    }

    pub fn matches(&self, path: &Path) -> bool {
        self.0.is_match(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip() {
        let text = toml::to_string(&Config::default()).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(toml::to_string(&back).unwrap(), text);
        assert!(text.contains("every = \"1h\"") && text.contains("verify = \"7d\""));
    }

    #[test]
    fn a_full_config_is_read() {
        let text = r#"
            level = 9
            exclude = ["/plugins/dynmap"]
            [keep]
            daily = 3
            [schedule]
            every = "15m"
            [rcon]
            address = "127.0.0.1:25575"
            password-file = "/run/secrets/rcon"
            [remotes.offsite]
            url = "backup@host:worlds"
            auto = true
        "#;
        let config: Config = toml::from_str(text).unwrap();
        config.check().unwrap();
        assert_eq!(config.schedule.every.0, Duration::from_secs(900));
        assert_eq!((config.keep.daily, config.keep.last), (3, 24));
        assert_eq!(config.rcon.unwrap().after, ["save-on"]);
        assert!(config.remotes["offsite"].auto);
    }

    #[test]
    fn mistakes_are_refused() {
        for text in [
            "levle = 3",
            "level = 0",
            "[schedule]\nevery = \"0m\"",
            "[schedule]\nevery = \"soon\"",
            "[rcon]\naddress = \"a:1\"",
            "exclude = [\"a[\"]",
        ] {
            let config = toml::from_str::<Config>(text).map_err(anyhow::Error::from);
            assert!(config.and_then(|config| config.check()).is_err(), "{text}");
        }
    }

    #[test]
    fn patterns_work_like_gitignore() {
        let patterns = [
            "session.lock",
            "*.tmp",
            "/logs",
            "plugins/*/cache/",
            "**/dynmap",
        ];
        let ignore = Ignore::new(&patterns.map(String::from)).unwrap();
        for path in [
            "world/session.lock",
            "a/b/c.tmp",
            "logs",
            "plugins/x/cache",
            "a/dynmap",
        ] {
            assert!(ignore.matches(Path::new(path)), "{path}");
        }
        for path in ["world/logs", "plugins/cache", "plugins/x/y/cache", "tmp"] {
            assert!(!ignore.matches(Path::new(path)), "{path}");
        }
    }
}
