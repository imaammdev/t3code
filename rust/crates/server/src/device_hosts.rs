//! SSH device hosts that are really this machine, which settings leave out.

use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs, UdpSocket};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

const SSH: Duration = Duration::from_secs(5);
const LOOKUP: Duration = Duration::from_secs(2);

/// The hosts that lead to another machine.
pub async fn remote(hosts: Vec<Value>) -> Vec<Value> {
    let mut remote = Vec::new();
    for host in hosts {
        if host["kind"] != "ssh" || !is_this_machine(&host).await {
            remote.push(host);
        }
    }
    remote
}

/// What a command prints, or `None` when it fails or takes too long. Its answer
/// has to fit in a pipe.
fn printed(mut command: Command) -> Option<String> {
    let command = command.stdin(Stdio::null()).stderr(Stdio::null());
    let mut child = command.stdout(Stdio::piped()).spawn().ok()?;
    let until = Instant::now() + SSH;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
            _ => break None,
        }
    };
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let mut text = Vec::new();
    child.stdout?.read_to_end(&mut text).ok()?;
    let text = String::from_utf8_lossy(&text).into_owned();
    status?.success().then_some(text)
}

/// What `ssh` would do for this host, from the user's own configuration.
async fn ssh_config(host: &Value) -> Option<HashMap<String, String>> {
    let mut command = Command::new("ssh");
    for option in [
        "BatchMode=yes",
        "ConnectTimeout=10",
        "RemoteCommand=none",
        "RequestTTY=no",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
    ] {
        command.args(["-o", option]);
    }
    if let Some(port) = host["port"].as_i64() {
        command.args(["-p", &port.to_string()]);
    }
    command.arg("-G");
    if let Some(identity) = host["identityFile"]
        .as_str()
        .filter(|file| !file.is_empty())
    {
        command.args(["-i", identity]);
    }
    command.args(["--", host["target"].as_str()?]);
    let lines = spawn_blocking(move || printed(command)).await.ok()??;
    let pairs = lines.lines().filter_map(|line| line.split_once(' '));
    Some(
        pairs
            .map(|(key, value)| (key.to_owned(), value.trim().to_owned()))
            .collect(),
    )
}

/// Only an address of this machine can be bound to.
fn is_local(address: IpAddr) -> bool {
    let address = address.to_canonical();
    address.is_loopback()
        || (!address.is_unspecified()
            && !address.is_multicast()
            && UdpSocket::bind((address, 0)).is_ok())
}

async fn is_this_machine(host: &Value) -> bool {
    let Some(config) = ssh_config(host).await else {
        return false;
    };
    // A local forwarded port or a proxy can lead to a different machine.
    let is_direct = ["proxycommand", "proxyjump"]
        .iter()
        .all(|key| config.get(*key).is_none_or(|value| value == "none"));
    if config.get("port").is_none_or(|port| port != "22") || !is_direct {
        return false;
    }
    let name = config
        .get("hostname")
        .map(String::as_str)
        .unwrap_or_default();
    let name = name.strip_prefix('[').unwrap_or(name);
    let name = name.strip_suffix(']').unwrap_or(name).to_owned();
    if name.is_empty() {
        return false;
    }
    let lookup = spawn_blocking(move || {
        let found = (name.as_str(), 22).to_socket_addrs();
        found.map(|found| found.map(|address| address.ip()).collect::<Vec<_>>())
    });
    match timeout(LOOKUP, lookup).await {
        Ok(Ok(Ok(found))) => !found.is_empty() && found.into_iter().all(is_local),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_of_this_machine_are_local() {
        for (address, local) in [
            ("127.0.0.1", true),
            ("::1", true),
            ("::ffff:127.0.0.1", true),
            ("0.0.0.0", false),
            ("192.0.2.1", false),
        ] {
            assert_eq!(is_local(address.parse().unwrap()), local, "{address}");
        }
    }
}
