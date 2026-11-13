//! `afkd sandbox-connect HOST PORT`, the bridge a confined `ssh` reaches a listed name
//! through (ADR-0084 §5): it asks the sandbox's proxy, which `AFKD_SANDBOX_PROXY` names, for
//! `CONNECT HOST:PORT`, then moves stdin to the connection and the connection to stdout, as
//! an `ssh` `ProxyCommand` does.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::thread;

use crate::launch::PROXY_VARIABLE;

/// The longest response head the bridge reads from the proxy.
const HEAD_MAX: usize = 16 * 1024;

/// Runs `afkd sandbox-connect` with `args` and returns its exit code.
#[must_use]
pub fn connect(args: &[String]) -> i32 {
    match bridge(args) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("afkd: sandbox-connect: {why}");
            1
        }
    }
}

/// [`connect`], its failure as a message.
fn bridge(args: &[String]) -> Result<(), String> {
    let [host, port] = args else {
        return Err("usage: afkd sandbox-connect HOST PORT".to_owned());
    };
    let url = std::env::var(PROXY_VARIABLE)
        .map_err(|_| format!("{PROXY_VARIABLE} names no proxy: this runs inside a sandbox"))?;
    let address = url
        .strip_prefix("http://")
        .map(|rest| rest.trim_end_matches('/'))
        .ok_or_else(|| format!("{PROXY_VARIABLE} is not a proxy URL"))?;
    let mut proxy = TcpStream::connect(address)
        .map_err(|err| format!("cannot reach the proxy at {address}: {err}"))?;
    // `ssh` passes an IPv6 address bare.
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let head = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
    proxy
        .write_all(head.as_bytes())
        .map_err(|err| format!("cannot ask the proxy: {err}"))?;
    let answer = read_head(&mut proxy).map_err(|err| format!("no answer from the proxy: {err}"))?;
    let status = answer.lines().next().unwrap_or_default();
    if status.split(' ').nth(1) != Some("200") {
        let mut why = String::new();
        let _ = proxy.read_to_string(&mut why);
        let why = why.trim();
        return Err(format!(
            "{host}:{port}: {}",
            if why.is_empty() { status } else { why }
        ));
    }
    let reader = proxy
        .try_clone()
        .map_err(|err| format!("cannot use the connection: {err}"))?;
    // Once the far side closes the bridge is done, whatever stdin still holds.
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut &proxy);
        let _ = proxy.shutdown(Shutdown::Write);
    });
    let _ = pass_on(&reader, io::stdout().lock());
    Ok(())
}

/// Copies `from` to `to` until `from` ends, flushing each chunk as it comes: stdout buffers
/// up to a newline, and `ssh` waits for every byte of a binary key exchange that has none.
fn pass_on(mut from: &TcpStream, mut to: impl Write) -> io::Result<()> {
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let read = from.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        to.write_all(&chunk[..read])?;
        to.flush()?;
    }
}

/// The response head the proxy sent, read a byte at a time so no byte of the tunnel after it
/// is taken.
fn read_head(proxy: &mut TcpStream) -> io::Result<String> {
    let mut head = Vec::new();
    let mut byte = [0u8];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > HEAD_MAX || proxy.read(&mut byte)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        head.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}
