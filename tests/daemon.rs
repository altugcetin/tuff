mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::*;

struct Running(Child);

impl Running {
    fn start(server: &Server) -> Self {
        let mut command = server.command(&["daemon"]);
        let output = fs::File::create(server.path("logs.txt")).unwrap();
        command.stdout(output.try_clone().unwrap()).stderr(output);
        Self(command.spawn().unwrap())
    }

    fn signal(&self, name: &str) {
        let id = self.0.id().to_string();
        output(Command::new("kill").args(["-s", name, &id]));
    }

    fn stop(mut self) {
        self.signal("TERM");
        assert!(self.0.wait().unwrap().success());
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait(server: &Server, what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        let log = fs::read_to_string(server.path("logs.txt")).unwrap_or_default();
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "no {what}: {log}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn server() -> Server {
    let server = Server::new();
    server.set("every", "\"1s\"");
    let exclude = "[\"session.lock\", \"/logs.txt\", \"/hooks\"]";
    let path = server.path(".tuff/config.toml");
    let text = fs::read_to_string(&path).unwrap();
    let (start, rest) = text.split_once("exclude = [").unwrap();
    let rest = rest
        .split_once("\n]")
        .or_else(|| rest.split_once(']'))
        .unwrap()
        .1;
    fs::write(&path, format!("{start}exclude = {exclude}{rest}")).unwrap();
    server
}

fn count(server: &Server) -> usize {
    server.tuff(&["log"]).lines().count()
}

fn hooks(server: &Server) -> String {
    fs::read_to_string(server.path("hooks")).unwrap_or_default()
}

type Heard = Arc<Mutex<Vec<String>>>;

fn console(password: &'static str) -> (String, Heard) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let heard = Heard::default();
    let list = heard.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            talk(stream.unwrap(), password, &list);
        }
    });
    (address, heard)
}

fn talk(mut stream: TcpStream, password: &str, heard: &Heard) {
    let mut len = [0; 4];
    while stream.read_exact(&mut len).is_ok() {
        let mut packet = vec![0; i32::from_le_bytes(len) as usize];
        stream.read_exact(&mut packet).unwrap();
        let mut id = packet[..4].to_vec();
        let text = String::from_utf8(packet[8..packet.len() - 2].to_vec()).unwrap();
        let mut answer = "done";
        if packet[4] == 3 {
            if text != password {
                id = (-1i32).to_le_bytes().to_vec();
            }
        } else {
            let mut heard = heard.lock().unwrap();
            let asked = heard.iter().filter(|old| **old == text).count();
            answer = match text.as_str() {
                "save-all flush" => "Unknown command",
                "save-all slow" if asked == 0 => "Saving the game (this may take a moment!)",
                "save-all" if asked % 3 == 0 => "Saving the game (this may take a moment!)",
                "save-all" | "save-all slow" => "A save is running already",
                _ => "done",
            };
            heard.push(text);
        }
        let mut out = (answer.len() as i32 + 10).to_le_bytes().to_vec();
        out.extend(id);
        out.extend([2, 0, 0, 0]);
        out.extend(answer.as_bytes());
        out.extend([0, 0]);
        stream.write_all(&out).unwrap();
    }
}

#[test]
fn the_daemon_backs_up_and_stops() {
    let server = server();
    server.write("a", b"1");
    let daemon = Running::start(&server);
    wait(&server, "first snapshot", || count(&server) == 1);
    let output = server.command(&["daemon"]).output().unwrap();
    assert!(errors(&output).contains("running here already"));
    server.write("a", b"22");
    wait(&server, "second snapshot", || count(&server) == 2);
    let start = Instant::now();
    daemon.stop();
    assert!(start.elapsed() < Duration::from_secs(3));
    let log = fs::read_to_string(server.path("logs.txt")).unwrap();
    assert!(log.contains("nothing changed") || log.matches("saved").count() == 2);
    assert!(!log.contains("error"), "{log}");
}

#[test]
fn the_daemon_prunes_and_pushes() {
    let server = server();
    for rule in ["hourly", "daily", "weekly", "monthly"] {
        server.set(rule, "0");
    }
    server.set("last", "2");
    let disk = tempfile::tempdir().unwrap();
    let copy = disk.path().join("smp");
    server.tuff(&["remote", "disk", copy.to_str().unwrap(), "--auto"]);
    for turn in 1..=4 {
        server.write("a", vec![1; turn]);
        server.commit();
    }
    server.write("a", b"last");
    let daemon = Running::start(&server);
    wait(&server, "pruning", || count(&server) == 2);
    daemon.stop();
    assert_eq!(files(&copy.join("snapshots")).len(), 5);
}

#[test]
fn failures_reach_the_failed_hook() {
    let server = server();
    server.write("a", b"1");
    server.append_config("");
    server.set("before", "[\"exit 4\"]");
    server.set("after", "[\"echo after >> hooks\"]");
    server.set("failed", "[\"echo $TUFF_ERROR >> hooks\"]");
    let daemon = Running::start(&server);
    wait(&server, "failed hook", || {
        hooks(&server).contains("commit: hook")
    });
    daemon.stop();
    assert!(hooks(&server).starts_with("after\ncommit: hook \"exit 4\" ended with"));
    assert_eq!(count(&server), 0);
}

#[test]
fn hooks_run_around_a_commit() {
    let server = server();
    server.write("a", b"1");
    server.set("before", "[\"echo before >> hooks; echo dump > dump.sql\"]");
    server.set("after", "[\"echo after >> hooks\", \"exit 1\"]");
    let out = server.command(&["commit"]).output().unwrap();
    assert!(out.status.success());
    assert!(errors(&out).contains("warning: hook \"exit 1\""));
    assert_eq!(hooks(&server), "before\nafter\n");
    assert_eq!(server.tuff(&["cat", "HEAD", "dump.sql"]), "dump\n");
    assert!(!server.path(".tuff/paused").exists());
}

#[test]
fn an_interrupted_commit_still_resumes_the_server() {
    let server = server();
    server.write("a", b"1");
    server.set("before", "[\"echo before >> hooks; sleep 1\"]");
    server.set("after", "[\"echo after >> hooks\"]");
    let mut child = server
        .command(&["commit"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait(&server, "before hook", || hooks(&server) == "before\n");
    output(Command::new("kill").arg(child.id().to_string()));
    assert!(!child.wait().unwrap().success());
    assert_eq!(hooks(&server), "before\nafter\n");
    assert_eq!(count(&server), 0);
}

#[test]
fn a_killed_commit_is_resumed_by_the_daemon() {
    let server = server();
    server.write("a", b"1");
    server.set("before", "[\"echo before >> hooks; sleep 1\"]");
    server.set("after", "[\"echo after >> hooks\"]");
    let mut child = server.command(&["commit"]).spawn().unwrap();
    wait(&server, "before hook", || hooks(&server) == "before\n");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(server.path(".tuff/paused").exists());
    let daemon = Running::start(&server);
    wait(&server, "resume", || {
        hooks(&server).starts_with("before\nafter\n")
    });
    daemon.stop();
}

#[test]
fn rcon_pauses_saving() {
    let server = server();
    server.write("a", b"1");
    let (address, heard) = console("secret");
    server.write("password", b"secret\n");
    let file = server.path("password");
    let text =
        format!("[rcon]\naddress = \"{address}\"\npassword-file = {file:?}\nwait = \"0s\"\n");
    server.append_config(&text);
    let out = server.command(&["commit"]).output().unwrap();
    assert_eq!(errors(&out), "");
    let save = "save-all";
    let expected = ["save-off", save, save, save, save, "save-on"];
    assert_eq!(*heard.lock().unwrap(), expected);

    server.append_config("before = [\"save-all flush\"]");
    let out = server.command(&["commit"]).output().unwrap();
    assert!(errors(&out).contains("does not know \"save-all flush\", the snapshot only holds"));

    server.write("password", b"wrong");
    let out = server.command(&["commit"]).output().unwrap();
    assert!(out.status.success() && errors(&out).contains("refused the rcon password"));
}

#[test]
fn shards_are_paused_and_saved_together() {
    let repo = Server::untracked();
    let shards = ["east", "west"].map(|name| {
        let server = Server::untracked();
        let target = repo.path("");
        let mut args = vec!["init", "--shard", name];
        args.extend(["--repo", target.to_str().unwrap()]);
        server.tuff(&args);
        server.write("name", name);
        server
    });
    let consoles = ["east", "west"].map(|name| {
        let (address, heard) = console("secret");
        (name, address, heard)
    });
    let path = repo.path("config.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    for (name, address, _) in &consoles {
        text += &format!(
            "\n[shards.{name}.rcon]\naddress = \"{address}\"\npassword = \"secret\"\nwait = \"0s\"\n"
        );
    }
    let hook = format!("echo $TUFF_SHARD >> {}", repo.path("hooks").display());
    let text = text
        .replace("every = \"1h\"", "every = \"1s\"")
        .replace("before = []", &format!("before = [{hook:?}]"));
    fs::write(&path, text).unwrap();

    let daemon = Running::start(&repo);
    let log = || fs::read_to_string(repo.path("logs.txt")).unwrap();
    wait(&repo, "snapshots", || count(&repo) == 2);
    for (at, server) in shards.iter().enumerate() {
        server.write("name", at.to_string());
    }
    wait(&repo, "more snapshots", || count(&repo) >= 4);
    daemon.stop();
    assert!(log().contains("east: saved") && log().contains("west: saved"));
    for (_, _, heard) in &consoles {
        let heard = heard.lock().unwrap();
        assert_eq!(
            (&heard[0][..], &heard[heard.len() - 1][..]),
            ("save-off", "save-on")
        );
    }
    let mut names: Vec<_> = hooks(&repo).lines().take(2).map(str::to_owned).collect();
    names.sort();
    assert_eq!(names, ["east", "west"]);
    assert_eq!(repo.tuff(&["cat", "west:HEAD", "name"]), "1");
}

#[test]
fn a_stopped_server_needs_no_rcon() {
    let server = server();
    server.write("a", b"1");
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    server.append_config(&format!("[rcon]\naddress = \"{port}\"\npassword = \"x\"\n"));
    let out = server.command(&["commit"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(errors(&out), "");
}

#[test]
fn a_stop_does_not_wait_for_a_slow_save() {
    let server = server();
    server.write("a", b"1");
    let (address, heard) = console("x");
    let before = "before = [\"save-off\", \"save-all slow\"]";
    let text = format!("[rcon]\naddress = \"{address}\"\npassword = \"x\"\n{before}\n");
    server.append_config(&text);
    let daemon = Running::start(&server);
    wait(&server, "slow save", || heard.lock().unwrap().len() > 3);
    let start = Instant::now();
    daemon.stop();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(heard.lock().unwrap().last().unwrap(), "save-on");
    assert_eq!(count(&server), 0);
}
