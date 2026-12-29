//! How a client that signs in is described to the people who can revoke it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use regex::Regex;

use super::asked::Asked;
use super::data::AUTH;
use crate::contract_data::js_trim;

#[derive(Clone, Debug, PartialEq)]
pub struct Client {
    pub label: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub device_type: String,
    pub os: Option<String>,
    pub browser: Option<String>,
}

impl Default for Client {
    fn default() -> Self {
        Self {
            label: None,
            ip_address: None,
            user_agent: None,
            device_type: "unknown".into(),
            os: None,
            browser: None,
        }
    }
}

type Patterns = Vec<(Regex, &'static str)>;

static PATTERNS: LazyLock<[Patterns; 3]> = LazyLock::new(|| {
    let clients = &AUTH.clients;
    [&clients.device_types, &clients.browsers, &clients.systems].map(|patterns| {
        patterns
            .iter()
            .map(|(pattern, name)| (Regex::new(pattern).expect("contract data"), name.as_str()))
            .collect()
    })
});

fn named(patterns: &Patterns, agent: Option<&str>) -> Option<String> {
    let agent = agent?;
    let found = patterns.iter().find(|(pattern, _)| pattern.is_match(agent));
    found.map(|(_, name)| (*name).to_owned())
}

/// An address as it is shown, or nothing for a blank one.
fn shown_address(text: &str) -> Option<&str> {
    let text = js_trim(text);
    let text = text.strip_prefix("::ffff:").unwrap_or(text);
    (!text.is_empty()).then_some(text)
}

fn is_address(text: &str) -> bool {
    let bare = text.split_once('%').map_or(text, |(address, _)| address);
    text.parse::<Ipv4Addr>().is_ok() || bare.parse::<Ipv6Addr>().is_ok()
}

fn is_loopback(address: &str) -> bool {
    address == "::1" || (address.starts_with("127.") && address.parse::<Ipv4Addr>().is_ok())
}

/// A loopback peer is a proxy on this machine, so only the address it added
/// itself, the last one, says where the client is.
fn address(peer: IpAddr, forwarded: Option<&str>) -> Option<String> {
    let peer = peer.to_string();
    let peer = shown_address(&peer)?;
    let forwarded = forwarded
        .filter(|_| is_loopback(peer))
        .and_then(|list| list.split(',').next_back())
        .and_then(shown_address)
        .filter(|address| is_address(address));
    Some(forwarded.unwrap_or(peer).to_owned())
}

impl Client {
    pub fn of(asked: &Asked) -> Self {
        let user_agent = asked
            .header("user-agent")
            .map(js_trim)
            .filter(|agent| !agent.is_empty());
        let agent = user_agent.map(str::to_lowercase);
        let agent = agent.as_deref();
        let [device_types, browsers, systems] = &*PATTERNS;
        let guessed = if agent.is_some() {
            "desktop"
        } else {
            "unknown"
        };
        Self {
            label: None,
            ip_address: asked
                .peer
                .and_then(|peer| address(peer, asked.header("x-forwarded-for"))),
            user_agent: user_agent.map(str::to_owned),
            device_type: named(device_types, agent).unwrap_or_else(|| guessed.into()),
            os: named(systems, agent),
            browser: named(browsers, agent),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn clients_are_described_like_the_original_does() {
        let cases: Value = serde_json::from_str(contract::AUTH_CASES_JSON).unwrap();
        for case in cases["agents"].as_array().unwrap() {
            let mut asked = Asked::new(
                "GET",
                "/",
                &[("user-agent", case["agent"].as_str().unwrap())],
            );
            asked.peer = Some([127, 0, 0, 1].into());
            let client = Client::of(&asked);
            let expected = |field: &str| case["client"][field].as_str().map(str::to_owned);
            assert_eq!(client.user_agent, expected("userAgent"), "{case}");
            assert_eq!(client.ip_address, expected("ipAddress"), "{case}");
            assert_eq!(Some(client.device_type), expected("deviceType"), "{case}");
            assert_eq!(client.os, expected("os"), "{case}");
            assert_eq!(client.browser, expected("browser"), "{case}");
        }
        for case in cases["peers"].as_array().unwrap() {
            let peer = case["peer"].as_str().unwrap().parse().unwrap();
            assert_eq!(
                address(peer, case["forwarded"].as_str()).as_deref(),
                case["ipAddress"].as_str(),
                "{case}"
            );
        }
    }
}
