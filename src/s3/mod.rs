pub mod sign;

use std::io::{self, Read};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use jiff::Timestamp;
use roxmltree::Document;
use ureq::http::{Request, StatusCode, Uri};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, SendBody};

use self::sign::{Keys, escape, hash};
use crate::config::Remote;

pub const CONNECTIONS: usize = 6;

const ATTEMPTS: u32 = 6;
const FIRST_WAIT: Duration = Duration::from_millis(250);
const STALLED: Duration = Duration::from_secs(60);
const CONNECT: Duration = Duration::from_secs(15);

pub struct Client {
    agent: Agent,
    base: String,
    host: String,
    root: String,
    folder: String,
    region: String,
    keys: Keys,
    moved: Arc<AtomicU64>,
}

pub struct Found {
    pub name: String,
    pub size: u64,
    pub modified: Timestamp,
}

#[derive(Debug, thiserror::Error)]
#[error("{0} is gone")]
pub struct Gone(String);

struct Call<'a> {
    method: &'a str,
    path: String,
    query: String,
    range: Option<Range<u64>>,
    body: &'a [u8],
}

struct Answer {
    status: StatusCode,
    now: Option<Timestamp>,
    body: Vec<u8>,
}

struct Counted<'a, R> {
    inner: R,
    moved: &'a AtomicU64,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.moved.fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }
}

pub fn split(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("s3://")?;
    let (bucket, folder) = rest.split_once('/').unwrap_or((rest, ""));
    Some((bucket, folder.trim_matches('/')))
}

pub fn complete(remote: &mut Remote) {
    let var = |names: [&str; 2]| {
        let mut values = names.iter().filter_map(|name| std::env::var(name).ok());
        values.find(|value| !value.is_empty())
    };
    if remote.endpoint.is_none() {
        remote.endpoint = var(["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]);
    }
    if remote.region.is_none() {
        remote.region = var(["AWS_REGION", "AWS_DEFAULT_REGION"]);
    }
}

fn place(bucket: &str, endpoint: Option<&str>, region: &str) -> Result<(String, String, String)> {
    let (address, inside) = match endpoint {
        Some(endpoint) => (endpoint.to_owned(), true),
        None if bucket.contains('.') => (format!("https://s3.{region}.amazonaws.com"), true),
        None => (format!("https://{bucket}.s3.{region}.amazonaws.com"), false),
    };
    let parse = || {
        let uri: Uri = address.parse().ok()?;
        let scheme = uri
            .scheme_str()
            .filter(|name| ["http", "https"].contains(name))?;
        let host = uri.authority()?.as_str().to_owned();
        let mut root = uri.path().trim_end_matches('/').to_owned();
        if inside {
            root = format!("{root}/{bucket}");
        }
        Some((format!("{scheme}://{host}"), host, root))
    };
    parse().with_context(|| format!("{address:?} is not an address like https://s3.example.com"))
}

impl Client {
    pub fn new(remote: &Remote, moved: Arc<AtomicU64>) -> Result<Self> {
        let mut remote = remote.clone();
        complete(&mut remote);
        let (bucket, folder) = split(&remote.url).context("not an S3 address")?;
        ensure!(!bucket.is_empty(), "the address has no bucket");
        let region = remote.region.unwrap_or_else(|| "us-east-1".into());
        let (base, host, root) = place(bucket, remote.endpoint.as_deref(), &region)?;
        let folder = match folder {
            "" => String::new(),
            folder => format!("{folder}/"),
        };
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let config = Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .max_idle_connections_per_host(CONNECTIONS)
            .user_agent("tuff")
            .timeout_connect(Some(CONNECT))
            .timeout_per_read(Some(STALLED))
            .timeout_per_write(Some(STALLED))
            .build();
        Ok(Self {
            agent: config.new_agent(),
            base,
            host,
            root,
            folder,
            region,
            keys: Keys::find(remote.profile.as_deref())?,
            moved,
        })
    }

    pub fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let call = self.object("GET", name);
        let answer = self.call(&call)?;
        if answer.missing() {
            return Ok(None);
        }
        answer.good().map(|answer| Some(answer.body))
    }

    pub fn get_range(&self, name: &str, range: Range<u64>) -> Result<Vec<u8>> {
        let len = range.end - range.start;
        let mut call = self.object("GET", name);
        call.range = Some(range);
        let answer = self.call(&call)?;
        if answer.missing() {
            return Err(Gone(name.to_owned()).into());
        }
        let answer = answer.good()?;
        ensure!(answer.body.len() as u64 == len, "{name} is cut short");
        Ok(answer.body)
    }

    pub fn put(&self, name: &str, body: &[u8]) -> Result<()> {
        let mut call = self.object("PUT", name);
        call.body = body;
        self.call(&call)?.good().map(drop)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let answer = self.call(&self.object("DELETE", name))?;
        if answer.missing() {
            return Ok(());
        }
        answer.good().map(drop)
    }

    pub fn list(&self, folder: &str) -> Result<(Vec<Found>, Timestamp)> {
        let prefix = format!("{}{folder}/", self.folder);
        let mut found = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let mut query = String::new();
            if let Some(token) = &next {
                query = format!("continuation-token={}&", escape(token, b""));
            }
            query += &format!("list-type=2&prefix={}", escape(&prefix, b""));
            let call = Call {
                method: "GET",
                path: match self.root.as_str() {
                    "" => "/".to_owned(),
                    root => escape(root, b"/"),
                },
                query,
                range: None,
                body: &[],
            };
            let answer = self.call(&call)?.good()?;
            let now = answer.now.unwrap_or_else(Timestamp::now);
            let more = read_list(&answer.body, &prefix, &mut found);
            let more = more.context("reading the file list")?;
            if more.is_none() {
                return Ok((found, now));
            }
            ensure!(more != next, "the file list does not end");
            next = more;
        }
    }

    fn object(&self, method: &'static str, name: &str) -> Call<'static> {
        Call {
            method,
            path: escape(&format!("{}/{}{name}", self.root, self.folder), b"/"),
            query: String::new(),
            range: None,
            body: &[],
        }
    }

    fn call(&self, call: &Call) -> Result<Answer> {
        let mut wait = FIRST_WAIT;
        let mut attempt = 1;
        let failed = loop {
            let error = match self.once(call) {
                Ok(answer) if !answer.passing() => return Ok(answer),
                Ok(answer) => answer.error(),
                Err(error) => error,
            };
            if attempt == ATTEMPTS {
                break error;
            }
            thread::sleep(wait);
            wait *= 2;
            attempt += 1;
        };
        Err(failed.context(format!("talking to {}", self.host)))
    }

    fn once(&self, call: &Call) -> Result<Answer> {
        let now = Timestamp::now();
        let payload = hash(call.body);
        let mut headers = vec![("host", self.host.clone())];
        if let Some(range) = &call.range {
            headers.push(("range", format!("bytes={}-{}", range.start, range.end - 1)));
        }
        headers.push(("x-amz-content-sha256", payload.clone()));
        headers.push(("x-amz-date", sign::stamp(now)));
        if let Some(token) = &self.keys.token {
            headers.push(("x-amz-security-token", token.clone()));
        }
        let signed = sign::Request {
            method: call.method,
            path: &call.path,
            query: &call.query,
            headers: &headers,
            payload: &payload,
        };
        let authorization = signed.authorization(&self.keys, &self.region, now);

        let mut uri = format!("{}{}", self.base, call.path);
        if !call.query.is_empty() {
            uri = format!("{uri}?{}", call.query);
        }
        let mut request = Request::builder().method(call.method).uri(uri);
        for (name, value) in &headers {
            request = request.header(*name, value);
        }
        request = request.header("authorization", authorization);
        let response = if call.method == "PUT" {
            let mut body = Counted {
                inner: call.body,
                moved: &self.moved,
            };
            let request = request.header("content-length", call.body.len());
            self.agent
                .run(request.body(SendBody::from_reader(&mut body))?)
        } else {
            self.agent.run(request.body(())?)
        };

        let (parts, body) = response?.into_parts();
        let header = |name| parts.headers.get(name)?.to_str().ok();
        let len = header("content-length").and_then(|len| len.parse::<usize>().ok());
        let mut data = Vec::with_capacity(len.unwrap_or(0).min(64 << 20));
        let mut body = Counted {
            inner: body.into_reader(),
            moved: &self.moved,
        };
        body.read_to_end(&mut data)?;
        let date = header("date").and_then(|date| jiff::fmt::rfc2822::parse(date).ok());
        Ok(Answer {
            status: parts.status,
            now: date.map(|date| date.timestamp()),
            body: data,
        })
    }
}

impl Answer {
    fn passing(&self) -> bool {
        let code = self.status.as_u16();
        self.status.is_server_error() && code != 501 || matches!(code, 408 | 429)
    }

    fn detail(&self) -> Option<(String, String)> {
        let text = std::str::from_utf8(&self.body).ok()?;
        let document = Document::parse(text).ok()?;
        let find = |name| {
            let mut nodes = document.descendants();
            let node = nodes.find(|node| node.tag_name().name() == name)?;
            node.text().map(str::to_owned)
        };
        Some((find("Code")?, find("Message").unwrap_or_default()))
    }

    fn missing(&self) -> bool {
        let detail = || self.detail().map(|(code, _)| code);
        self.status == StatusCode::NOT_FOUND && detail().is_none_or(|code| code != "NoSuchBucket")
    }

    fn good(self) -> Result<Self> {
        if self.status.is_success() {
            Ok(self)
        } else {
            Err(self.error())
        }
    }

    fn error(&self) -> anyhow::Error {
        match self.detail() {
            Some((code, message)) => anyhow!("{code}: {message}"),
            None => anyhow!("the server answered with {}", self.status),
        }
    }
}

fn read_list(body: &[u8], prefix: &str, found: &mut Vec<Found>) -> Result<Option<String>> {
    let document = Document::parse(std::str::from_utf8(body)?)?;
    let root = document.root_element();
    let text = |node: roxmltree::Node, name: &str| {
        let child = node
            .children()
            .find(|child| child.tag_name().name() == name);
        child.and_then(|child| child.text()).map(str::to_owned)
    };
    let files = root
        .children()
        .filter(|node| node.tag_name().name() == "Contents");
    for file in files {
        let key = text(file, "Key").context("a file has no name")?;
        let Some(name) = key.strip_prefix(prefix).filter(|name| !name.is_empty()) else {
            continue;
        };
        found.push(Found {
            name: name.to_owned(),
            size: text(file, "Size").context("a file has no size")?.parse()?,
            modified: text(file, "LastModified")
                .context("a file has no date")?
                .parse()?,
        });
    }
    if text(root, "IsTruncated").as_deref() != Some("true") {
        return Ok(None);
    }
    match text(root, "NextContinuationToken") {
        Some(token) => Ok(Some(token)),
        None => bail!("the list ends early"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_taken_apart() {
        assert_eq!(split("s3://worlds/smp/eu/"), Some(("worlds", "smp/eu")));
        assert_eq!(split("s3://worlds"), Some(("worlds", "")));
        assert_eq!(split("box:smp"), None);
    }

    #[test]
    fn buckets_are_found() {
        let place = |bucket, endpoint| {
            let (base, _, root) = place(bucket, endpoint, "eu-west-1").ok()?;
            Some(base + &root)
        };
        for (bucket, endpoint, expected) in [
            ("smp", None, "https://smp.s3.eu-west-1.amazonaws.com"),
            ("a.b", None, "https://s3.eu-west-1.amazonaws.com/a.b"),
            (
                "smp",
                Some("http://127.0.0.1:9000/"),
                "http://127.0.0.1:9000/smp",
            ),
            ("smp", Some("https://x.co/v1/s3"), "https://x.co/v1/s3/smp"),
        ] {
            assert_eq!(place(bucket, endpoint).as_deref(), Some(expected));
        }
        assert!(place("smp", Some("s3.example.com")).is_none());
        assert!(place("smp", Some("ftp://example.com")).is_none());
    }

    #[test]
    fn lists_are_read() {
        let page = |rest: &str| {
            format!(
                "<?xml version=\"1.0\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/\">\
                 <Contents><Key>smp/tags/a&amp;b</Key><Size>65</Size>\
                 <LastModified>2026-12-26T10:00:00.000Z</LastModified></Contents>\
                 <Contents><Key>smp/tags/</Key><Size>0</Size></Contents>{rest}</ListBucketResult>"
            )
        };
        let mut found = Vec::new();
        let mut read = |rest: &str| read_list(page(rest).as_bytes(), "smp/tags/", &mut found);
        assert_eq!(read("<IsTruncated>false</IsTruncated>").unwrap(), None);
        let more = "<IsTruncated>true</IsTruncated>";
        let token = "<NextContinuationToken>x=</NextContinuationToken>";
        assert_eq!(read(&format!("{more}{token}")).unwrap().unwrap(), "x=");
        assert!(read(more).is_err());
        assert_eq!(found.len(), 3);
        assert_eq!((found[0].name.as_str(), found[0].size), ("a&b", 65));
    }
}
