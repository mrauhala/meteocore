//! SSRF policy for notification downloads.
//!
//! A notification's `links[rel=canonical].href` is attacker-controlled from
//! this process's point of view: the Global Broker only relays messages from
//! WMO-registered centres, but a compromised or misconfigured centre could
//! point a link at `http://169.254.169.254/` or an internal service. The
//! default policy is therefore:
//!
//! - `https` only;
//! - the host must be a DNS name — never an IP literal, `localhost`, or a
//!   `.local` / `.internal` / `.localhost` name;
//! - connections go only to public addresses ([`is_public`]): the client's
//!   own resolver, [`CheckedResolver`], looks a name up once per connection
//!   and hands the connector nothing else, so a name that answers
//!   differently the next time (DNS rebinding) gains nothing;
//! - the HTTP client follows no redirects (a public host could 302 to an
//!   internal one) and uses no proxy (a proxy would resolve the name itself).
//!
//! An operator can tighten this with `download_allowlist` (URL prefixes):
//! when set, a URL must **also** match one of them, as parsed. A fixed
//! default allowlist is deliberately not shipped — the Global Cache
//! hostnames vary per cache and change without notice, so it would break
//! silently.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;

use ds_core::redact::{self, SourceUrl};
use url::{Host, Url};

use crate::Wis2Error;

#[derive(Debug, Clone)]
pub struct DownloadPolicy {
    /// As the URL parser writes them, so they compare with a parsed link.
    allowlist: Vec<SourceUrl>,
}

impl DownloadPolicy {
    /// `allowlist` entries are URL prefixes (`https://host/path/`), already
    /// validated by `ds_core::config::validate_wis2`.
    pub fn new(allowlist: Vec<SourceUrl>) -> Self {
        // An entry that does not parse stays, matching nothing: dropping it
        // could leave the list empty, which is no allowlist at all.
        let allowlist = allowlist
            .into_iter()
            .map(|entry| match Url::parse(&entry) {
                Ok(url) => String::from(url).into(),
                Err(_) => entry,
            })
            .collect();
        DownloadPolicy { allowlist }
    }

    /// Whether the policy is in allowlist (strict) mode.
    pub fn is_strict(&self) -> bool {
        !self.allowlist.is_empty()
    }

    /// Parse and vet `href` without touching the network (scheme, host
    /// shape, allowlist). Returns the parsed URL on success.
    pub fn check_static(&self, href: &str) -> Result<Url, Wis2Error> {
        // Messages leave out what may be a secret in the link (#1609).
        let shown = redact::url(href);
        let url = Url::parse(href).map_err(|e| Wis2Error::Policy(format!("'{shown}': {e}")))?;
        if url.scheme() != "https" {
            return Err(Wis2Error::Policy(format!(
                "'{shown}': only https downloads are allowed"
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Wis2Error::Policy(format!(
                "'{shown}': credentials in the URL are not allowed"
            )));
        }
        match url.host() {
            Some(Host::Domain(d)) => {
                let d = d.trim_end_matches('.').to_ascii_lowercase();
                if d == "localhost"
                    || d.ends_with(".localhost")
                    || d.ends_with(".local")
                    || d.ends_with(".internal")
                    || d.ends_with(".home.arpa")
                    || !d.contains('.')
                {
                    return Err(Wis2Error::Policy(format!(
                        "'{shown}': host '{d}' is not a public DNS name"
                    )));
                }
            }
            Some(Host::Ipv4(_)) | Some(Host::Ipv6(_)) => {
                return Err(Wis2Error::Policy(format!(
                    "'{shown}': IP-literal hosts are not allowed"
                )));
            }
            None => {
                return Err(Wis2Error::Policy(format!("'{shown}': no host")));
            }
        }
        // The parsed URL is the one requested: the link as written can hold
        // dot segments that lead out of the prefix it starts with.
        let allowed = |url: &Url| {
            let under = |p: &SourceUrl| url.as_str().starts_with(p.as_str());
            self.allowlist.iter().any(under) && !hides_dot_segment(url.path())
        };
        if self.is_strict() && !allowed(&url) {
            return Err(Wis2Error::Policy(format!(
                "'{shown}': not under any download_allowlist prefix"
            )));
        }
        Ok(url)
    }
}

/// The URLs one directory is announced under, for a source that reads its
/// files in place (#1765): a link is only ever turned into a path below that
/// directory, and the source reads the path where it is configured to. So a
/// notification chooses a file, never a host.
#[derive(Debug, Clone)]
pub struct AnnouncedUnder {
    /// As the URL parser writes them, each ending in `/`.
    directories: Vec<Url>,
}

impl AnnouncedUnder {
    /// `directories` are URLs; what is not one (a local path) announces
    /// nothing.
    pub fn new<'a>(directories: impl IntoIterator<Item = &'a str>) -> Self {
        let directories = directories.into_iter().filter_map(|entry| {
            let mut url = Url::parse(entry).ok().filter(Url::has_host)?;
            url.set_query(None);
            url.set_fragment(None);
            let _ = url.set_username("");
            let _ = url.set_password(None);
            if !url.path().ends_with('/') {
                let path = format!("{}/", url.path());
                url.set_path(&path);
            }
            Some(url)
        });
        AnnouncedUnder {
            directories: directories.collect(),
        }
    }

    /// The path of `href` below the directory it is announced under, still
    /// percent-encoded. `None` for any other link, and for one with a query
    /// or a hidden `..`.
    pub fn path_below(&self, href: &str) -> Option<String> {
        let url = Url::parse(href).ok()?;
        if url.query().is_some() || hides_dot_segment(url.path()) {
            return None;
        }
        let mut below = self.directories.iter();
        let path = below.find_map(|dir| url.as_str().strip_prefix(dir.as_str()))?;
        let path = path.split('#').next().unwrap_or_default();
        (!path.is_empty()).then(|| path.to_owned())
    }
}

/// Whether a server that decodes an escaped `/` or `\\` before it resolves
/// dot segments would find a `..` in `path`. The parser resolves `..` and
/// `%2e%2e`, but leaves `..%2f` as part of a name.
fn hides_dot_segment(path: &str) -> bool {
    let path = path.to_ascii_lowercase().replace("%2e", ".");
    path.replace("%2f", "/")
        .replace("%5c", "/")
        .split('/')
        .any(|segment| segment == "..")
}

/// Why [`CheckedResolver`] gave the connector no address.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ResolveError {
    #[error("host resolves to no public address, only to {0}")]
    NotPublic(String),
    #[error("dns: {0}")]
    Dns(String),
}

type Lookup = dyn Fn(&str) -> std::io::Result<Vec<IpAddr>> + Send + Sync;

/// The download client's name resolution, and with it the address check:
/// the connector gets the addresses `accept` passed from one lookup, and
/// has no other way to resolve a name. IP-literal hosts never reach a
/// resolver; [`DownloadPolicy::check_static`] refuses those.
#[derive(Clone)]
pub(crate) struct CheckedResolver {
    lookup: Arc<Lookup>,
    accept: fn(IpAddr) -> bool,
}

impl CheckedResolver {
    /// The system's resolver, public addresses only.
    pub(crate) fn system() -> Self {
        Self::new(
            |host| Ok((host, 0).to_socket_addrs()?.map(|a| a.ip()).collect()),
            is_public,
        )
    }

    pub(crate) fn new(
        lookup: impl Fn(&str) -> std::io::Result<Vec<IpAddr>> + Send + Sync + 'static,
        accept: fn(IpAddr) -> bool,
    ) -> Self {
        CheckedResolver {
            lookup: Arc::new(lookup),
            accept,
        }
    }

    /// The addresses of `host` a download may connect to. Blocking.
    fn addresses(&self, host: &str) -> Result<Vec<SocketAddr>, ResolveError> {
        let found = (self.lookup)(host).map_err(|e| ResolveError::Dns(e.to_string()))?;
        if found.is_empty() {
            return Err(ResolveError::Dns("no addresses".into()));
        }
        let (accepted, refused): (Vec<_>, Vec<_>) =
            found.into_iter().partition(|ip| (self.accept)(*ip));
        if accepted.is_empty() {
            let refused: Vec<String> = refused.iter().take(4).map(IpAddr::to_string).collect();
            return Err(ResolveError::NotPublic(refused.join(", ")));
        }
        // Port 0: the connector fills in the URL's.
        Ok(accepted.into_iter().map(|ip| (ip, 0).into()).collect())
    }
}

impl reqwest::dns::Resolve for CheckedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let resolver = self.clone();
        Box::pin(async move {
            // getaddrinfo blocks, bounded by the OS resolver's timeout; the
            // request's own timeout covers the wait for it.
            let addresses =
                tokio::task::spawn_blocking(move || resolver.addresses(name.as_str())).await??;
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Public-internet address test (the complement of every reserved range a
/// download must never reach). The ranges are the IANA special-purpose
/// address registries'.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_documentation()
        || o[0] == 100 && (64..=127).contains(&o[1]) // CGNAT 100.64/10
        || o[..3] == [192, 0, 0] // IETF protocol assignments
        || o[..3] == [192, 88, 99] // 6to4 relay anycast, deprecated
        || o[0] == 198 && (18..=19).contains(&o[1]) // benchmarking 198.18/15
        || o[0] == 0
        || o[0] >= 240)
}

/// Only 2000::/3 is assigned as global unicast, so everything outside it is
/// refused without being named: loopback, `::/96` (IPv4-compatible), the
/// NAT64 prefix for local use, discard, SRv6, unique-local, link-local,
/// site-local and multicast. The two exceptions carry an IPv4 address and
/// are as public as that is: IPv4-mapped, and `64:ff9b::/96`, NAT64's
/// well-known prefix, which is how an IPv6-only host reaches an IPv4 server.
fn is_public_v6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = v6.segments();
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [.., a, b, c, d] = v6.octets();
        return is_public_v4(Ipv4Addr::new(a, b, c, d));
    }
    s[0] & 0xe000 == 0x2000
        && !(s[0] == 0x2001 && s[1] < 0x200 // protocol assignments, Teredo
            || s[0] == 0x2001 && s[1] == 0x0db8 // documentation
            || s[0] == 0x3fff && s[1] < 0x1000 // documentation
            || s[0] == 0x2002) // 6to4, carries any IPv4 address
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link gives a path below a configured directory, or nothing.
    #[test]
    fn a_link_is_a_path_below_its_directory_or_nothing() {
        let under = AnnouncedUnder::new([
            "https://dd.weather.gc.ca",
            "https://DD1.weather.gc.ca/",
            "http://u:p@files.example/nwp?x=1",
            "/data/grib",
        ]);
        for (href, path) in [
            (
                "https://dd.weather.gc.ca/20261230/a.grib2",
                "20261230/a.grib2",
            ),
            ("https://dd1.weather.gc.ca/a%20b.grib2#x", "a%20b.grib2"),
            ("https://dd1.weather.gc.ca:443/x/../a", "a"),
            ("http://files.example/nwp/a", "a"),
        ] {
            assert_eq!(under.path_below(href).as_deref(), Some(path), "{href}");
        }
        for href in [
            "https://dd2.weather.gc.ca/a",
            "http://dd.weather.gc.ca/a",
            "https://dd.weather.gc.ca.evil.example/a",
            "https://dd.weather.gc.ca@evil.example/a",
            "https://u@dd.weather.gc.ca/a",
            "https://dd.weather.gc.ca:8443/a",
            "https://dd.weather.gc.ca/",
            "https://dd.weather.gc.ca/a?b=c",
            "https://dd.weather.gc.ca/a/..%2f..%2fb",
            "http://files.example/nwp/../secret",
            "http://files.example/nwpx/a",
            "http://169.254.169.254/latest/meta-data",
            "file:///data/grib/a",
            "/data/grib/a",
            "",
        ] {
            assert_eq!(under.path_below(href), None, "{href}");
        }
        assert_eq!(
            AnnouncedUnder::new([]).path_below("https://a.example/b"),
            None
        );
    }

    /// A rejected link is named without its query or userinfo (#1609).
    #[test]
    fn a_rejection_does_not_repeat_the_links_secrets() {
        let policy = DownloadPolicy::new(vec!["https://gc.example.org/data/?sig=s3cret".into()]);
        for bad in [
            "http://gc.example.org/x?sig=s3cret",
            "https://u:s3cret@gc.example.org/x",
            "https://intranet/x?sig=s3cret",
            "https://127.0.0.1/x?sig=s3cret",
            "https://other.example.org/x?sig=s3cret",
            "https://gc.example.org:s3cret/x",
        ] {
            let error = policy.check_static(bad).unwrap_err().to_string();
            assert!(!error.contains("s3cret"), "{bad}: {error}");
        }
        let shown = format!("{policy:?}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }

    /// One lookup's private addresses are dropped, and with no other left
    /// the name is refused.
    #[test]
    fn a_resolver_hands_out_only_accepted_addresses() {
        let answer = |ips: &'static [&'static str]| {
            let lookup = move |_: &str| Ok(ips.iter().map(|ip| ip.parse().unwrap()).collect());
            CheckedResolver::new(lookup, is_public).addresses("gc.example.org")
        };
        let mixed = answer(&["10.0.0.1", "8.8.8.8", "::1", "2a00:1450:4001::1"]).unwrap();
        assert_eq!(
            mixed,
            [
                "8.8.8.8:0".parse().unwrap(),
                "[2a00:1450:4001::1]:0".parse().unwrap()
            ]
        );
        assert!(matches!(
            answer(&["10.0.0.1", "169.254.169.254"]),
            Err(ResolveError::NotPublic(shown)) if shown == "10.0.0.1, 169.254.169.254"
        ));
        assert!(matches!(answer(&[]), Err(ResolveError::Dns(_))));
    }

    #[test]
    fn static_checks() {
        let p = DownloadPolicy::new(vec![]);
        assert!(p
            .check_static("https://gc.wis.cma.cn/20260912/x.bufr4")
            .is_ok());
        assert!(p
            .check_static("https://wis2globalcache.s3.amazonaws.com/data/x.xml")
            .is_ok());
        assert!(p
            .check_static("https://meteo.fra1.digitaloceanspaces.com/a.geojson?AWSAccessKeyId=K&Expires=1&Signature=S%3D")
            .is_ok());
        // Rejected shapes.
        for bad in [
            "http://gc.example.org/x",
            "https://127.0.0.1/x",
            "https://[::1]/x",
            "https://169.254.169.254/latest/meta-data",
            "https://localhost/x",
            "https://foo.localhost/x",
            "https://db.internal/x",
            "https://printer.local/x",
            "https://intranet/x",
            "https://user:pw@gc.example.org/x",
            "ftp://gc.example.org/x",
            "not a url",
        ] {
            assert!(p.check_static(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn allowlist_is_strict_mode() {
        let p = DownloadPolicy::new(vec!["https://gc.example.org/data/".into()]);
        assert!(p.is_strict());
        assert!(p.check_static("https://gc.example.org/data/x.bufr").is_ok());
        assert!(p
            .check_static("https://gc.example.org/other/x.bufr")
            .is_err());
        assert!(p
            .check_static("https://other.example.org/data/x.bufr")
            .is_err());
    }

    /// The prefix is matched on the URL that is requested, not on the link as
    /// written: the parser resolves dot segments, escaped ones too, and
    /// normalises the host, so either spelling of one URL gets one answer.
    #[test]
    fn allowlist_matches_the_parsed_url() {
        let p = DownloadPolicy::new(vec!["https://GC.example.org:443/data/".into()]);
        for good in [
            "https://gc.example.org/data/x.bufr",
            "https://gc.EXAMPLE.org:443/data/x.bufr",
            "https://gc.example.org/data/a/../x.bufr",
            "https://gc.example.org/other/../data/x.bufr",
            "https://gc.example.org/data/a%2Fb%c3%A4..c.bufr?sig=a%2F..%2Fb",
        ] {
            let checked = p.check_static(good);
            assert!(checked.is_ok(), "{good}: {checked:?}");
        }
        for bad in [
            "https://gc.example.org/data/../other/x",
            "https://gc.example.org/data/%2e%2e/other/x",
            "https://gc.example.org/data/%2E%2e/other/x",
            "https://gc.example.org/data/.%2E/other/x",
            "https://gc.example.org/data\\..\\other/x",
            "https://gc.example.org/data/.\t./other/x",
            // Not resolved by the parser, but by a server that decodes the
            // separator.
            "https://gc.example.org/data/..%2fother/x",
            "https://gc.example.org/data/%2E%2e%2Fother/x",
            "https://gc.example.org/data/a%2f..%2F..%2fother/x",
            "https://gc.example.org/data/..%5Cother/x",
            "https://gc.example.org/dat%61/x",
            "https://gc.example.org/data",
            "https://gc.example.org:8443/data/x",
            "https://gc.example.org.evil.example/data/x",
            "https://gc.example.org@evil.example/data/x",
        ] {
            assert!(p.check_static(bad).is_err(), "{bad} should be refused");
        }
    }

    /// Every spelling the parser reads as an address is an IP literal.
    #[test]
    fn odd_ip_literals_are_refused() {
        let p = DownloadPolicy::new(vec![]);
        for bad in [
            "https://2130706433/x",
            "https://0x7f.1/x",
            "https://0177.0.0.1/x",
            "https://127.1./x",
            "https://\u{ff11}\u{ff12}\u{ff17}.0.0.1/x",
            "https://[::ffff:7f00:1]/x",
            "https://LOCALHOST./x",
            "https://db.internal./x",
        ] {
            assert!(p.check_static(bad).is_err(), "{bad} should be refused");
        }
    }

    /// The special-purpose ranges, first and last address of each.
    #[test]
    fn special_purpose_ranges_are_not_public() {
        for (range, first, last) in [
            ("192.0.0.0/24", "192.0.0.0", "192.0.0.255"),
            ("192.88.99.0/24", "192.88.99.0", "192.88.99.255"),
            ("198.18.0.0/15", "198.18.0.0", "198.19.255.255"),
            ("100.64.0.0/10", "100.64.0.0", "100.127.255.255"),
            ("::/96", "::2", "::ffff:ffff"),
            ("::/96 public", "::8.8.8.8", "::8.8.4.4"),
            ("::ffff:0:0:0/96", "::ffff:0:8.8.8.8", "::ffff:0:10.0.0.1"),
            (
                "64:ff9b::/96 private",
                "64:ff9b::10.0.0.1",
                "64:ff9b::169.254.169.254",
            ),
            (
                "64:ff9b::/96 loopback",
                "64:ff9b::127.0.0.1",
                "64:ff9b::198.18.0.1",
            ),
            (
                "64:ff9b:1::/48",
                "64:ff9b:1::",
                "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
            ),
            ("100::/64", "100::", "100::ffff:ffff:ffff:ffff"),
            (
                "2001::/23",
                "2001::",
                "2001:1ff:ffff:ffff:ffff:ffff:ffff:ffff",
            ),
            (
                "2002::/16",
                "2002::",
                "2002:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            ),
            (
                "3fff::/20",
                "3fff::",
                "3fff:fff:ffff:ffff:ffff:ffff:ffff:ffff",
            ),
            (
                "5f00::/16",
                "5f00::",
                "5f00:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            ),
            (
                "fec0::/10",
                "fec0::",
                "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            ),
        ] {
            for a in [first, last] {
                assert!(!is_public(a.parse().unwrap()), "{range}: {a}");
            }
        }
        // Their neighbours, and NAT64 of a public address: what a resolver
        // on an IPv6-only network answers for an IPv4-only cache.
        for a in [
            "192.0.1.0",
            "198.17.255.255",
            "198.20.0.0",
            "100.63.255.255",
            "100.128.0.0",
            "2001:200::1",
            "2003::1",
            "64:ff9b::8.8.8.8",
        ] {
            assert!(is_public(a.parse().unwrap()), "{a}");
        }
    }

    #[test]
    fn public_address_table() {
        let pub_ok = [
            "8.8.8.8",
            "185.15.59.224",
            "2a00:1450:4001::1",
            "::ffff:8.8.8.8",
        ];
        for a in pub_ok {
            assert!(is_public(a.parse().unwrap()), "{a}");
        }
        let private = [
            "10.0.0.1",
            "172.16.5.5",
            "192.168.1.1",
            "127.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12::1",
            "ff02::1",
            "::ffff:10.0.0.1",
            "2001:db8::1",
        ];
        for a in private {
            assert!(!is_public(a.parse().unwrap()), "{a}");
        }
    }
}
