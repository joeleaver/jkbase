//! One request to a program in this VM, over HTTP/1.0 so that the body is simply what follows.

use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};

pub struct Said {
    pub code: u16,
    /// What the head says of the body's length: one that ends before it was cut off.
    pub len: Option<u64>,
    pub body: BufReader<TcpStream>,
}

pub fn ask(at: SocketAddr, auth: &str, method: &str, path: &str, body: &str) -> Result<Said> {
    let mut s = TcpStream::connect(at)?;
    write!(
        s,
        "{method} {path} HTTP/1.0\r\nHost: localhost\r\nAuthorization: {auth}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut r = BufReader::with_capacity(1 << 20, s);
    let mut line = String::new();
    r.by_ref().take(1024).read_line(&mut line)?;
    let code = line.split(' ').nth(1).and_then(|c| c.parse().ok());
    let mut len = None;
    loop {
        let mut header = String::new();
        let n = r.by_ref().take(64 << 10).read_line(&mut header)?;
        if n == 0 || header.trim_end().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            len = value.trim().parse().ok();
        }
    }
    Ok(Said {
        code: code.context("not an HTTP answer")?,
        len,
        body: r,
    })
}
