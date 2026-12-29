//! Which servers a person's own accounts are on.
//!
//! A frontend that fetches links other people send refuses addresses on this machine and its own network, or a link
//! could reach a router or a printer. A server somebody runs at home is on that network too, and its pictures must
//! still load, so this says where those servers are. Only the services where the person names a server are here: the
//! rest are always somewhere public.

use crate::accounts::AccountStore;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountServer {
    pub account_id: String,
    /// A name or an address: lower case, an IPv6 one without its brackets.
    pub host: String,
    /// The port of a server given as a web address. None where the service has no web address of its own (IRC, XMPP):
    /// its files are then on some other port of the same host.
    pub port: Option<u16>,
}

/// The host and port of a web address, or of a bare `host` or `host:port`, which is taken for https.
fn place(raw: &str) -> Option<(String, Option<u16>)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let url = if raw.contains("://") { url::Url::parse(raw) } else { url::Url::parse(&format!("https://{raw}")) }.ok()?;
    let host = match url.host()? {
        url::Host::Domain(d) => d.trim_end_matches('.').to_ascii_lowercase(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };
    (!host.is_empty()).then(|| (host, url.port_or_known_default()))
}

pub fn list(accounts: &AccountStore) -> Vec<AccountServer> {
    let mut out: Vec<AccountServer> = Vec::new();
    let mut add = |account_id: String, raw: &str, with_port: bool| {
        if let Some((host, port)) = place(raw) {
            let server = AccountServer { account_id, host, port: port.filter(|_| with_port) };
            if !out.contains(&server) {
                out.push(server);
            }
        }
    };
    for a in accounts.all_irc() {
        // An IPv6 address is given bare here, and a web address wants it in brackets.
        let host = if a.host.contains(':') && !a.host.starts_with('[') { format!("[{}]", a.host) } else { a.host.clone() };
        add(a.account_id(), &host, false);
    }
    for a in accounts.all_matrix() {
        add(a.account_id(), &a.homeserver_url, true);
    }
    for a in accounts.all_stoat() {
        add(a.account_id(), &a.instance, true);
    }
    for a in accounts.all_fluxer() {
        add(a.account_id(), &a.instance, true);
    }
    for a in accounts.all_mattermost() {
        add(a.account_id(), &a.server, true);
    }
    for a in accounts.all_rocketchat() {
        add(a.account_id(), &a.server_url, true);
    }
    for a in accounts.all_xmpp() {
        add(a.account_id(), a.jid.rsplit('@').next().unwrap_or(""), false);
        add(a.account_id(), &a.host, false);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::place;

    #[test]
    fn a_server_is_read_however_it_was_written() {
        for (raw, host, port) in [
            ("https://Chat.Example.org", "chat.example.org", 443),
            ("http://192.168.1.5:8065/", "192.168.1.5", 8065),
            ("https://[fd00::5]:8443/api", "fd00::5", 8443),
            ("wss://xmpp.example.org/ws", "xmpp.example.org", 443),
            ("example.org.", "example.org", 443),
            ("nas.lan:8443", "nas.lan", 8443),
        ] {
            assert_eq!(place(raw), Some((host.to_string(), Some(port))), "{raw}");
        }
        for raw in ["", "  ", "https://", "::", "not a host"] {
            assert_eq!(place(raw), None, "{raw}");
        }
    }
}
