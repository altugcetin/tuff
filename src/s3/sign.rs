use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use sha2::{Digest, Sha256};

pub struct Keys {
    pub id: String,
    pub secret: String,
    pub token: Option<String>,
}

pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: &'a str,
    pub headers: &'a [(&'static str, String)],
    pub payload: &'a str,
}

impl Keys {
    pub fn find(profile: Option<&str>) -> Result<Self> {
        let var = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        if profile.is_none()
            && let Some(id) = var("AWS_ACCESS_KEY_ID")
        {
            let secret = var("AWS_SECRET_ACCESS_KEY");
            return Ok(Self {
                id,
                secret: secret.context("AWS_SECRET_ACCESS_KEY is not set")?,
                token: var("AWS_SESSION_TOKEN"),
            });
        }
        let profile = profile.map(str::to_owned).or_else(|| var("AWS_PROFILE"));
        let profile = profile.as_deref().unwrap_or("default");
        let home = || Some(std::env::home_dir()?.join(".aws/credentials"));
        let path = var("AWS_SHARED_CREDENTIALS_FILE").map(PathBuf::from);
        let path = path.or_else(home).context("there is no home folder")?;
        Self::read(&path, profile).with_context(|| {
            let path = path.display();
            format!("no keys for S3, set AWS_ACCESS_KEY_ID or put them in {path}")
        })
    }

    fn read(path: &Path, profile: &str) -> Result<Self> {
        let text = fs::read_to_string(path)?;
        Self::parse(&text, profile).with_context(|| format!("profile {profile} is incomplete"))
    }

    fn parse(text: &str, profile: &str) -> Option<Self> {
        let (mut id, mut secret, mut token) = (None, None, None);
        let mut inside = false;
        for line in text.lines().map(str::trim) {
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                inside = name.trim() == profile;
            } else if inside && let Some((key, value)) = line.split_once('=') {
                let value = Some(value.trim().to_owned());
                match key.trim() {
                    "aws_access_key_id" => id = value,
                    "aws_secret_access_key" => secret = value,
                    "aws_session_token" => token = value,
                    _ => {}
                }
            }
        }
        Some(Self {
            id: id?,
            secret: secret?,
            token,
        })
    }
}

impl Request<'_> {
    pub fn authorization(&self, keys: &Keys, region: &str, now: Timestamp) -> String {
        let mut canonical = format!("{}\n{}\n{}\n", self.method, self.path, self.query);
        for (name, value) in self.headers {
            let _ = writeln!(canonical, "{name}:{}", value.trim());
        }
        let names: Vec<_> = self.headers.iter().map(|(name, _)| *name).collect();
        let names = names.join(";");
        let _ = write!(canonical, "\n{names}\n{}", self.payload);

        let (time, day) = (stamp(now), day(now));
        let scope = format!("{day}/{region}/s3/aws4_request");
        let digest = hash(canonical.as_bytes());
        let text = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{digest}");
        let mut key = format!("AWS4{}", keys.secret).into_bytes();
        for part in [&day, region, "s3", "aws4_request"] {
            key = mac(&key, part.as_bytes());
        }
        let signature = hex(&mac(&key, text.as_bytes()));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={signature}",
            keys.id
        )
    }
}

pub fn stamp(now: Timestamp) -> String {
    let now = now.to_zoned(TimeZone::UTC);
    now.strftime("%Y%m%dT%H%M%SZ").to_string()
}

fn day(now: Timestamp) -> String {
    now.to_zoned(TimeZone::UTC).strftime("%Y%m%d").to_string()
}

pub fn hash(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub fn escape(text: &str, keep: &[u8]) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) || keep.contains(&byte) {
            out.push(byte.into());
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn mac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length works");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature(method: &str, path: &str, query: &str, extra: &[(&'static str, &str)]) -> String {
        let keys = Keys {
            id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            token: None,
        };
        let payload = extra.iter().find(|(name, _)| *name == "body");
        let payload = hash(payload.map_or("", |(_, body)| body).as_bytes());
        let mut headers = vec![
            ("host", "examplebucket.s3.amazonaws.com".to_owned()),
            ("x-amz-content-sha256", payload.clone()),
            ("x-amz-date", "20130524T000000Z".to_owned()),
        ];
        let extra = extra.iter().filter(|(name, _)| *name != "body");
        headers.extend(extra.map(|(name, value)| (*name, (*value).to_owned())));
        headers.sort();
        let request = Request {
            method,
            path,
            query,
            headers: &headers,
            payload: &payload,
        };
        let now = "2013-05-24T00:00:00Z".parse().unwrap();
        let line = request.authorization(&keys, "us-east-1", now);
        line.rsplit_once('=').unwrap().1.to_owned()
    }

    #[test]
    fn signatures_match_the_examples_of_amazon() {
        assert_eq!(
            signature("GET", "/test.txt", "", &[("range", "bytes=0-9")]),
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert_eq!(
            signature("GET", "/", "lifecycle=", &[]),
            "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
        );
        assert_eq!(
            signature("GET", "/", "max-keys=2&prefix=J", &[]),
            "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        );
        let extra = [
            ("body", "Welcome to Amazon S3."),
            ("date", "Fri, 24 May 2013 00:00:00 GMT"),
            ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
        ];
        assert_eq!(
            signature("PUT", &escape("/test$file.text", b"/"), "", &extra),
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    #[test]
    fn keys_come_from_a_profile() {
        let text = "
            [default]
            aws_access_key_id = a
            aws_secret_access_key = b=c
            [ backup ]
            aws_access_key_id=d
            region = x
            aws_secret_access_key=e
            aws_session_token = f
            [half]
            aws_access_key_id = g
        ";
        let find = |profile| {
            let keys = Keys::parse(text, profile)?;
            Some((keys.id, keys.secret, keys.token))
        };
        assert_eq!(find("default"), Some(("a".into(), "b=c".into(), None)));
        let backup = ("d".into(), "e".into(), Some("f".into()));
        assert_eq!(find("backup"), Some(backup));
        assert!(find("half").is_none() && find("none").is_none());
    }

    #[test]
    fn odd_characters_are_escaped() {
        assert_eq!(escape("a b/ü~", b"/"), "a%20b/%C3%BC~");
        assert_eq!(escape("a/b", b""), "a%2Fb");
    }
}
