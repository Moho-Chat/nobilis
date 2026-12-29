//! Fetching an address a stranger chose.
//!
//! A link in a message is whatever its sender wrote, and the daemon sits inside the person's own network: a link to
//! `http://192.168.1.1/` or to `localhost`, or a public name that answers with such an address, or a public page that
//! redirects to one, would have the daemon ask the person's router or printer something on the sender's behalf. So an
//! address from a message is fetched with `get`, which refuses anything that is not on the open internet:
//!
//! - as written, before anything is sent;
//! - as looked up: the check is made on the addresses the name resolved to, in the same lookup the connection uses, so
//!   a name cannot answer one thing to the check and another to the connection;
//! - at every redirect, the same two ways.
//!
//! The one exception is a server the person has an account on, by its exact host and port: somebody who runs one at home
//! sees its pictures.
// Some of its users come in the commits after the one that added it.
#![allow(dead_code)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// How many redirects are followed.
const MOST_REDIRECTS: usize = 10;

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b)) // shared between a provider's customers
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19)))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // An IPv4 address in IPv6 clothes is judged as what it is.
    let inner = |high: u16, low: u16| Ipv4Addr::new((high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8);
    if s[..5] == [0; 5] && matches!(s[5], 0 | 0xffff) {
        return public_v4(inner(s[6], s[7]));
    }
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return public_v4(inner(s[6], s[7]));
    }
    if s[0] == 0x2002 {
        return public_v4(inner(s[1], s[2]));
    }
    // Only what is given out as global: that leaves out loopback, local, link-local and multicast in one.
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && s[1] < 0x200) // Teredo and other protocols' own
        && !(s[0] == 0x2001 && s[1] == 0xdb8)
        && !(s[0] == 0x3fff && s[1] < 0x1000)
}

/// Whether an address is on the open internet, rather than on this machine or the network it is in.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

/// Whether a host is, as written, somewhere other than the open internet. A name that is not can still turn out to be,
/// once it is looked up; through a proxy it is looked up at the far end, and this is all there is to go by.
fn is_local_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(ip) => !public_v4(*ip),
        url::Host::Ipv6(ip) => !public_v6(*ip),
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            let ends = [".localhost", ".local", ".internal", ".lan", ".home", ".home.arpa", ".corp", ".intranet"];
            !name.contains('.') || ends.iter().any(|end| name.ends_with(end))
        }
    }
}

/// The hosts and ports the person has accounts on.
#[derive(Clone, Debug, Default)]
pub struct OwnServers {
    places: Vec<(String, u16)>,
    /// Whole domains, on any port and with any name under them: for XMPP, where an account is on a domain and its
    /// server keeps files beside it (`upload.example.org`, `example.org:5443`).
    domains: Vec<String>,
}

impl OwnServers {
    /// From addresses as accounts keep them: `https://chat.example`, `chat.example`, `10.0.0.4:8448`.
    pub fn new<S: AsRef<str>>(addresses: impl IntoIterator<Item = S>) -> Self {
        let read = |address: S| {
            let address = address.as_ref().trim();
            let with_scheme = if address.contains("://") { address.to_string() } else { format!("https://{address}") };
            place(&url::Url::parse(&with_scheme).ok()?)
        };
        Self { places: addresses.into_iter().filter(|a| !a.as_ref().trim().is_empty()).filter_map(read).collect(), domains: Vec::new() }
    }

    /// The same, and everything on or under these domains.
    pub fn and_domains<S: AsRef<str>>(mut self, domains: impl IntoIterator<Item = S>) -> Self {
        let named = domains.into_iter().map(|d| d.as_ref().trim().trim_matches(['.', '[', ']']).to_ascii_lowercase()).filter(|d| !d.is_empty());
        self.domains.extend(named);
        self
    }

    /// Every server an account here is on.
    pub fn of(state: &crate::state::AppState) -> Self {
        let a = &state.accounts;
        let mut all: Vec<String> = Vec::new();
        all.extend(a.all_matrix().into_iter().map(|c| c.homeserver_url));
        all.extend(a.all_mattermost().into_iter().map(|c| c.server));
        all.extend(a.all_rocketchat().into_iter().map(|c| c.server_url));
        all.extend(a.all_stoat().into_iter().map(|c| c.instance));
        all.extend(a.all_fluxer().into_iter().map(|c| c.instance));
        let xmpp = a.all_xmpp().into_iter().flat_map(|c| [c.jid.rsplit('@').next().unwrap_or("").to_string(), c.host]);
        Self::new(all).and_domains(xmpp)
    }

    fn has(&self, url: &url::Url) -> bool {
        place(url).is_some_and(|(host, port)| {
            let bare = host.trim_matches(['[', ']']);
            let under = |d: &String| bare == d || bare.strip_suffix(d.as_str()).is_some_and(|sub| sub.ends_with('.'));
            self.domains.iter().any(under) || self.places.contains(&(host, port))
        })
    }
}

fn place(url: &url::Url) -> Option<(String, u16)> {
    Some((url.host_str()?.trim_end_matches('.').to_ascii_lowercase(), url.port_or_known_default()?))
}

/// Looks names up as the system does and gives back only the public addresses.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            Ok(Box::new(only_public(found)?.into_iter()) as Addrs)
        })
    }
}

fn only_public(found: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
    let public: Vec<SocketAddr> = found.into_iter().filter(|a| is_public(a.ip())).collect();
    if public.is_empty() {
        return Err("that address is not on the open internet".into());
    }
    Ok(public)
}

/// Whose word an address is, which decides how the client that asks for it looks names up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// One of the person's own servers.
    Own,
    Stranger,
}

/// Sets a client up for `get`: it follows no redirect by itself and, for a stranger's address, only ever connects to
/// the open internet. `routed` is whether it goes through Tor or a proxy, where names are looked up at the far end and
/// the only name looked up here is the proxy's own.
pub fn prepare(builder: reqwest::ClientBuilder, trust: Trust, routed: bool) -> reqwest::ClientBuilder {
    let builder = builder.redirect(reqwest::redirect::Policy::none());
    if trust == Trust::Stranger && !routed {
        builder.dns_resolver(Arc::new(PublicOnly))
    } else {
        builder
    }
}

/// Whether an address may be asked for, and as whose.
fn judge(url: &url::Url, own: &OwnServers, https_only: bool) -> Result<Trust> {
    if !(url.scheme() == "https" || (url.scheme() == "http" && !https_only)) {
        bail!("only {} addresses are fetched", if https_only { "https" } else { "web" });
    }
    if own.has(url) {
        return Ok(Trust::Own);
    }
    let host = url.host().context("that address names no server")?;
    if is_local_host(&host) {
        bail!("that address is not on the open internet");
    }
    Ok(Trust::Stranger)
}

/// Whether an address may be asked for at all, for a client that goes there some other way: a web address (https, when
/// only that will do) that is not, as written, on this machine or its network.
pub fn check(url: &url::Url, https_only: bool) -> Result<()> {
    judge(url, &OwnServers::default(), https_only).map(|_| ())
}

/// GETs an address that came from somebody else, following redirects, with each stop held to the rules above.
///
/// `client` gives the client for each: built with `prepare`, and otherwise as the service builds its own. Nothing but
/// the address is sent: no cookie and no token, so nothing needs taking off when a redirect leaves the first server.
pub async fn get(url: &str, own: &OwnServers, https_only: bool, client: impl Fn(Trust) -> reqwest::Client) -> Result<reqwest::Response> {
    let mut at = url::Url::parse(url).context("that is not an address")?;
    for _ in 0..=MOST_REDIRECTS {
        let trust = judge(&at, own, https_only)?;
        let response = client(trust).get(at.clone()).send().await.map_err(|e| e.without_url()).context("fetching it")?;
        let redirected = matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308);
        let next = response.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()).map(str::to_string);
        match next {
            Some(next) if redirected => at = at.join(&next).context("it redirected to something that is not an address")?,
            _ => return Ok(response),
        }
    }
    bail!("it redirected too many times")
}

/// `get` for a service whose client needs nothing of its own, over the route `routed` says.
pub async fn get_for(service: [&'static str; 2], routed: bool, url: &str, own: &OwnServers, https_only: bool) -> Result<reqwest::Response> {
    get(url, own, https_only, |trust| {
        let key = service[usize::from(trust == Trust::Own)];
        crate::net::route::router().client_if(key, routed, |builder| {
            let builder = builder
                .user_agent(concat!("moho/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(std::time::Duration::from_secs(30))
                .read_timeout(std::time::Duration::from_secs(90));
            prepare(builder, trust, routed)
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn the_open_internet_is_told_from_this_machine_and_its_network() {
        for public in ["1.1.1.1", "8.8.8.8", "172.32.0.1", "100.128.0.1", "192.0.1.1", "2606:4700::1111", "2a00:1450::1", "::ffff:1.1.1.1", "64:ff9b::101:101", "2002:101:101::1"] {
            assert!(is_public(ip(public)), "{public}");
        }
        for local in [
            "0.0.0.0", "0.1.2.3", "127.0.0.1", "127.9.9.9", "10.1.2.3", "172.16.0.1", "172.31.255.255", "192.168.1.1", "169.254.169.254", "100.64.0.1", "192.0.0.1", "192.0.2.1", "198.18.0.1",
            "198.51.100.1", "203.0.113.1", "224.0.0.1", "240.0.0.1", "255.255.255.255", //
            "::", "::1", "::ffff:127.0.0.1", "::ffff:192.168.1.1", "::7f00:1", "fc00::1", "fd12::1", "fe80::1", "fec0::1", "ff02::1", "64:ff9b::7f00:1", "64:ff9b:1::1", "2002:c0a8:101::1", "2001::1",
            "2001:db8::1",
        ] {
            assert!(!is_public(ip(local)), "{local}");
        }
    }

    fn refused(url: &str) -> bool {
        judge(&url::Url::parse(url).unwrap(), &OwnServers::default(), false).is_err()
    }

    #[test]
    fn an_address_on_the_network_is_refused_however_it_is_written() {
        for no in [
            "http://192.168.1.1/x.jpg", "http://127.0.0.1:8080/", "http://2130706433/", "http://0x7f.1/", "http://0177.0.0.1/", "http://127.1/", "http://[::1]/", "http://[::ffff:10.0.0.1]/", "http://localhost/",
            "http://LOCALHOST./", "http://a.localhost/", "http://printer/", "http://nas.local/", "http://router.lan/", "http://x.home.arpa/", "file:///etc/passwd", "ftp://example.org/x", "http://\u{ff11}27.0.0.1/",
        ] {
            assert!(refused(no), "{no}");
        }
        for yes in ["https://example.org/a.png", "http://example.org:8080/", "http://1.1.1.1/", "http://abcdefghij.onion/x", "https://local.example.org/"] {
            assert!(!refused(yes), "{yes}");
        }
        assert!(judge(&url::Url::parse("http://example.org/").unwrap(), &OwnServers::default(), true).is_err(), "https only means it");
    }

    #[test]
    fn a_name_that_answers_with_a_local_address_leads_nowhere() {
        let at = |text: &str| SocketAddr::new(ip(text), 0);
        assert!(only_public(vec![at("192.168.1.1"), at("::1")]).is_err());
        assert_eq!(only_public(vec![at("127.0.0.1"), at("1.1.1.1")]).unwrap(), vec![at("1.1.1.1")]);
    }

    /// The lookup itself refuses, so what is connected to is what was checked.
    #[tokio::test]
    async fn the_resolver_gives_no_local_address() {
        let answer = PublicOnly.resolve("localhost".parse().unwrap()).await;
        assert!(answer.is_err(), "localhost was looked up for a stranger");
    }

    #[test]
    fn ones_own_server_is_its_exact_host_and_port() {
        let own = OwnServers::new(["http://10.0.0.4:8008", "chat.lan", "", "https://Chat.Example.org"]);
        let trust = |url: &str| judge(&url::Url::parse(url).unwrap(), &own, false);
        assert_eq!(trust("http://10.0.0.4:8008/x").unwrap(), Trust::Own);
        assert_eq!(trust("https://chat.lan/x").unwrap(), Trust::Own);
        assert_eq!(trust("https://chat.example.org/x").unwrap(), Trust::Own);
        assert!(trust("http://10.0.0.4/x").is_err(), "another port of the same machine is another service");
        assert!(trust("http://10.0.0.5:8008/x").is_err());
        assert_eq!(trust("https://example.org/x").unwrap(), Trust::Stranger);
    }

    #[test]
    fn a_domain_of_ones_own_is_every_name_under_it() {
        let own = OwnServers::default().and_domains(["home.lan", "10.0.0.7", ""]);
        let trust = |url: &str| judge(&url::Url::parse(url).unwrap(), &own, true);
        for mine in ["https://home.lan:5443/upload/x", "https://upload.home.lan/x", "https://10.0.0.7:5281/x"] {
            assert_eq!(trust(mine).unwrap(), Trust::Own, "{mine}");
        }
        for not in ["https://nothome.lan/x", "https://10.0.0.8/x", "https://110.0.0.7.lan/x", "https://localhost/x"] {
            assert!(trust(not).is_err(), "{not}");
        }
    }

    fn client(trust: Trust) -> reqwest::Client {
        prepare(reqwest::Client::builder().no_proxy(), trust, false).build().unwrap()
    }

    /// Finding D12: a redirect is judged as the first address is.
    #[tokio::test]
    async fn a_redirect_into_the_network_is_not_followed() {
        let secret = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = secret.local_addr().unwrap();
        let head: &'static str = Box::leak(format!("HTTP/1.1 302 Found\r\nLocation: http://{to}/admin").into_boxed_str());
        let public = crate::net::body::serving(head, Vec::new(), Some(0)).await;
        // Stands in for a public server by being one of the person's own; where it points is not.
        let own = OwnServers::new([format!("http://{public}")]);
        let answer = get(&format!("http://{public}/x.png"), &own, false, client).await;
        assert!(answer.unwrap_err().to_string().contains("open internet"));
        let asked = tokio::time::timeout(std::time::Duration::from_millis(200), secret.accept()).await;
        assert!(asked.is_err(), "the redirect was followed");
    }

    #[tokio::test]
    async fn ones_own_server_at_home_is_reached_and_its_own_redirects_followed() {
        let at = crate::net::body::serving("HTTP/1.1 200 OK", b"picture".to_vec(), Some(1)).await;
        let own = OwnServers::new([format!("http://{at}")]);
        let response = get(&format!("http://{at}/x.png"), &own, false, client).await.unwrap();
        assert_eq!(response.status(), 200);
        assert!(get(&format!("http://{at}/x.png"), &OwnServers::default(), false, client).await.is_err(), "but not for a stranger");
    }

    #[tokio::test]
    async fn redirects_end_somewhere() {
        let at = crate::net::body::serving("HTTP/1.1 302 Found\r\nLocation: /again", Vec::new(), Some(0)).await;
        let own = OwnServers::new([format!("http://{at}")]);
        assert!(get(&format!("http://{at}/"), &own, false, client).await.unwrap_err().to_string().contains("too many"));
    }
}
