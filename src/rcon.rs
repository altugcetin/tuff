use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::config::Rcon;

const LOGIN: i32 = 3;
const COMMAND: i32 = 2;
const MAX_PACKET: usize = 1 << 16;
const CONNECT: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(300);
const SAVING: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(250);
const STARTED: &str = "Saving the game";
const FINISHED: &str = "Saved the game";
const FAILED: &str = "Unable to save";

pub struct Console {
    stream: TcpStream,
    last: i32,
}

impl Console {
    pub fn open(rcon: &Rcon) -> Result<Self> {
        let password = match (&rcon.password, &rcon.password_file) {
            (Some(password), _) => password.clone(),
            (_, Some(path)) => fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?
                .trim_end()
                .to_owned(),
            _ => bail!("no rcon password"),
        };
        let mut console = Self {
            stream: connect(&rcon.address)?,
            last: 0,
        };
        console.send(LOGIN, &password)?;
        let (id, _) = console.receive()?;
        ensure!(id == console.last, "the server refused the rcon password");
        console.stream.set_read_timeout(Some(ANSWER))?;
        Ok(console)
    }

    pub fn run(&mut self, command: &str, stop: &AtomicBool) -> Result<String> {
        let first = self.ask(command)?;
        let mut answer = first.clone();
        let start = Instant::now();
        while first.contains(STARTED) && !answer.contains(FINISHED) && !stop.load(Ordering::Relaxed)
        {
            ensure!(!answer.contains(FAILED), "the server could not save");
            ensure!(start.elapsed() < SAVING, "the server is still saving");
            thread::sleep(POLL);
            answer = self.ask(command)?;
            if answer.contains(STARTED) {
                break;
            }
        }
        Ok(first)
    }

    fn ask(&mut self, command: &str) -> Result<String> {
        self.send(COMMAND, command)?;
        loop {
            let (id, text) = self
                .receive()
                .with_context(|| format!("running {command:?}"))?;
            if id == self.last {
                return Ok(text);
            }
        }
    }

    fn send(&mut self, kind: i32, text: &str) -> Result<()> {
        self.last += 1;
        let len = i32::try_from(text.len() + 10)?;
        let mut packet = Vec::with_capacity(text.len() + 14);
        packet.extend(len.to_le_bytes());
        packet.extend(self.last.to_le_bytes());
        packet.extend(kind.to_le_bytes());
        packet.extend(text.as_bytes());
        packet.extend([0, 0]);
        self.stream.write_all(&packet)?;
        Ok(())
    }

    fn receive(&mut self) -> Result<(i32, String)> {
        let mut len = [0; 4];
        self.stream.read_exact(&mut len)?;
        let len = usize::try_from(i32::from_le_bytes(len)).unwrap_or(0);
        ensure!(
            (10..=MAX_PACKET).contains(&len),
            "rcon packet of {len} bytes"
        );
        let mut packet = vec![0; len];
        self.stream.read_exact(&mut packet)?;
        let (id, rest) = packet
            .split_first_chunk()
            .context("rcon packet is cut short")?;
        let text = String::from_utf8_lossy(&rest[4..rest.len() - 2]).into_owned();
        Ok((i32::from_le_bytes(*id), text))
    }
}

fn connect(address: &str) -> Result<TcpStream> {
    let mut last = None;
    for address in address.to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT) {
            Ok(stream) => {
                stream.set_nodelay(true)?;
                stream.set_read_timeout(Some(CONNECT))?;
                stream.set_write_timeout(Some(CONNECT))?;
                return Ok(stream);
            }
            Err(error) => last = Some(error),
        }
    }
    match last {
        Some(error) => Err(error.into()),
        None => bail!("{address} has no address"),
    }
}
