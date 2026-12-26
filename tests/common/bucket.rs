use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use jiff::{SignedDuration, Timestamp};
use tuff::s3::sign::{Keys, Request, escape, hash};

use super::Server;

const ID: &str = "tester";
const SECRET: &str = "not/very+secret";
const REGION: &str = "eu-test-1";
const PAGE: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Busy,
    Cut,
}

#[derive(Default)]
pub struct State {
    pub files: BTreeMap<String, (Vec<u8>, Timestamp)>,
    pub ahead: SignedDuration,
    pub log: Vec<String>,
    pub faults: Vec<(usize, Fault)>,
}

pub struct Bucket {
    pub state: Arc<Mutex<State>>,
    address: String,
}

struct Asked {
    method: String,
    path: String,
    query: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl State {
    fn now(&self) -> Timestamp {
        Timestamp::now() + self.ahead
    }
}

impl Bucket {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let state: Arc<Mutex<State>> = Arc::default();
        let shared = Arc::clone(&state);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let state = Arc::clone(&shared);
                thread::spawn(move || serve(&stream.unwrap(), &state));
            }
        });
        Self { state, address }
    }

    pub fn command(&self, server: &Server, args: &[&str]) -> std::process::Command {
        let mut command = server.command(args);
        command.env("AWS_ACCESS_KEY_ID", ID);
        command.env("AWS_SECRET_ACCESS_KEY", SECRET);
        command.env("AWS_REGION", REGION);
        command.env("AWS_ENDPOINT_URL", &self.address);
        command
    }

    pub fn tuff(&self, server: &Server, args: &[&str]) -> String {
        super::output(&mut self.command(server, args))
    }

    pub fn names(&self, folder: &str) -> Vec<String> {
        let state = self.state.lock().unwrap();
        let names = state
            .files
            .keys()
            .filter_map(|name| name.split_once(folder));
        names.map(|(_, name)| name.to_owned()).collect()
    }

    pub fn pass(&self, hours: i64) {
        self.state.lock().unwrap().ahead += SignedDuration::from_hours(hours);
    }

    pub fn requests(&self, method: &str) -> usize {
        let mut state = self.state.lock().unwrap();
        let log = std::mem::take(&mut state.log);
        log.iter().filter(|line| line.starts_with(method)).count()
    }

    pub fn fail(&self, faults: impl Iterator<Item = (usize, Fault)>) {
        let mut state = self.state.lock().unwrap();
        state.log.clear();
        state.faults = faults.collect();
    }
}

fn read(input: &mut impl BufRead) -> Option<Asked> {
    let mut line = String::new();
    input.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace();
    let method = words.next()?.to_owned();
    let target = words.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (path, query) = (path.to_owned(), query.to_owned());
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        input.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        headers.insert(name.to_lowercase(), value.to_owned());
    }
    let len = headers.get("content-length");
    let mut body = vec![0; len.map_or(0, |len| len.parse().unwrap())];
    input.read_exact(&mut body).ok()?;
    Some(Asked {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn serve(stream: &TcpStream, state: &Mutex<State>) {
    let mut input = BufReader::new(stream);
    let mut output = stream;
    stream.set_nodelay(true).unwrap();
    while let Some(asked) = read(&mut input) {
        let mut state = state.lock().unwrap();
        state.log.push(format!("{} {}", asked.method, asked.path));
        let at = state.log.len();
        let fault = state.faults.iter().find(|(number, _)| *number == at);
        let fault = fault.map(|(_, fault)| *fault);
        let (status, body) = if fault == Some(Fault::Busy) {
            error(503, "SlowDown")
        } else if signed(&asked) {
            answer(&asked, &mut state)
        } else {
            error(403, "SignatureDoesNotMatch")
        };
        let date = state
            .now()
            .strftime("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        drop(state);
        let len = body.len();
        let head = format!("HTTP/1.1 {status} X\r\nDate: {date}\r\nContent-Length: {len}\r\n\r\n");
        let cut = if fault == Some(Fault::Cut) {
            len / 2
        } else {
            len
        };
        let sent = output.write_all(head.as_bytes());
        if sent.and_then(|()| output.write_all(&body[..cut])).is_err() || cut < len {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
    }
}

fn error(status: u16, code: &str) -> (u16, Vec<u8>) {
    let body = format!("<Error><Code>{code}</Code><Message>no</Message></Error>");
    (status, body.into_bytes())
}

fn signed(asked: &Asked) -> bool {
    let line = &asked.headers["authorization"];
    let names = line.split("SignedHeaders=").nth(1).unwrap();
    let names = names.split(',').next().unwrap().split(';');
    let headers: Vec<(&'static str, String)> = names
        .map(|name| (&*name.to_owned().leak(), asked.headers[name].clone()))
        .collect();
    let keys = Keys {
        id: ID.into(),
        secret: SECRET.into(),
        token: None,
    };
    let payload = hash(&asked.body);
    let request = Request {
        method: &asked.method,
        path: &asked.path,
        query: &asked.query,
        headers: &headers,
        payload: &payload,
    };
    let time = asked.headers["x-amz-date"].replace('Z', "+0000");
    let time = Timestamp::strptime("%Y%m%dT%H%M%S%z", time).unwrap();
    payload == asked.headers["x-amz-content-sha256"]
        && request.authorization(&keys, REGION, time) == *line
}

fn answer(asked: &Asked, state: &mut State) -> (u16, Vec<u8>) {
    let Some(key) = asked.path.strip_prefix("/worlds") else {
        return error(404, "NoSuchBucket");
    };
    let key = key.trim_start_matches('/').to_owned();
    match asked.method.as_str() {
        "PUT" => {
            let now = state.now();
            state.files.insert(key, (asked.body.clone(), now));
            (200, Vec::new())
        }
        "DELETE" => {
            state.files.remove(&key);
            (204, Vec::new())
        }
        _ if key.is_empty() => (200, list(&asked.query, state).into_bytes()),
        _ => {
            let Some((data, _)) = state.files.get(&key) else {
                return error(404, "NoSuchKey");
            };
            let Some(range) = asked.headers.get("range") else {
                return (200, data.clone());
            };
            let range = range.strip_prefix("bytes=").unwrap();
            let (start, end) = range.split_once('-').unwrap();
            let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
            (206, data[start..=end].to_vec())
        }
    }
}

fn list(query: &str, state: &State) -> String {
    let get = |name: &str| {
        let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
        pairs.find(|(key, _)| *key == name).map(|(_, value)| value)
    };
    let prefix = get("prefix").unwrap();
    let after = get("continuation-token").unwrap_or_default();
    let names = state.files.iter().filter(|(name, _)| {
        let name = escape(name, b"");
        name.starts_with(prefix) && *name > *after
    });
    let names: Vec<_> = names.collect();
    let mut out = "<ListBucketResult>".to_owned();
    for (name, (data, time)) in names.iter().take(PAGE) {
        let len = data.len();
        out += &format!("<Contents><Key>{name}</Key><Size>{len}</Size>");
        out += &format!("<LastModified>{time}</LastModified></Contents>");
    }
    out += &format!("<IsTruncated>{}</IsTruncated>", names.len() > PAGE);
    if names.len() > PAGE {
        let token = names[PAGE - 1].0;
        out += &format!("<NextContinuationToken>{token}</NextContinuationToken>");
    }
    out + "</ListBucketResult>"
}
