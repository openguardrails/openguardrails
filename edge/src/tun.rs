//! TUN capture. Managed hosts are resolved, and their addresses routed
//! into a TUN device; everything else on the machine is untouched. The device is not persistent, so if the process dies
//! the kernel removes it and its routes, and traffic flows normally again.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use ipstack::{IpStack, IpStackConfig, IpStackStream, TcpConfig};

use tun::AbstractDevice as _;

use crate::engine::Engine;
use crate::net;

const V4: &str = "198.18.79.71";
const V6: &str = "fd6f:6772:6564:6765::1";
const MTU: u16 = 1500;
const RESOLVE_EVERY: Duration = Duration::from_secs(30);
/// Keep routing an address this long after DNS last returned it: clients cache.
const KEEP: Duration = Duration::from_secs(3600);

fn exec(program: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        bail!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Linux: a private routing table consulted by one policy rule.
#[cfg(target_os = "linux")]
mod os {
    use super::*;

    const DEV: &str = "ogr-edge0";
    const TABLE: &str = "20295"; // 0x4f47

    fn ip(args: &[&str]) -> anyhow::Result<()> {
        exec("ip", args).map(|_| ())
    }

    pub fn configure(c: &mut tun::Configuration) {
        c.tun_name(DEV).address(V4).netmask("255.255.255.255");
    }

    /// Locally generated (`iif lo`), unmarked traffic to a managed port consults
    /// our table, ahead of VPN clients (sing-box uses 7000+, wg-quick 32765).
    /// Marked traffic is our own, or a VPN client's outer packets, and must not
    /// loop in; it follows the machine's other rules, so a proxy keeps working.
    /// Only managed ports: ssh, ping and the rest to the same address are not ours.
    fn rule(family: &str, op: &str, proto: &str, port: u16) -> anyhow::Result<()> {
        let port = port.to_string();
        ip(&[
            family,
            "rule",
            op,
            "pref",
            "5000",
            "fwmark",
            "0/0xffffffff",
            "iif",
            "lo",
            "ipproto",
            proto,
            "dport",
            &port,
            "lookup",
            TABLE,
        ])
    }

    fn protocols(port: u16) -> &'static [&'static str] {
        // QUIC: captured to be dropped, so clients fall back to TCP.
        // Numbers, not names: minimal systems have no /etc/protocols.
        if port == 443 { &["6", "17"] } else { &["6"] }
    }

    /// Whether our own connection to `a` would leave through WireGuard. Such
    /// networks are private links between machines, not AI vendors.
    pub fn via_wireguard(a: &IpAddr) -> bool {
        let f = if a.is_ipv4() { "-4" } else { "-6" };
        let mark = net::MARK.to_string();
        let Ok(route) = exec("ip", &[f, "route", "get", &a.to_string(), "mark", &mark]) else {
            return false;
        };
        let mut words = route.split_whitespace();
        let Some(dev) = words.find(|w| *w == "dev").and_then(|_| words.next()) else {
            return false;
        };
        exec("ip", &["-o", "link", "show", "type", "wireguard"])
            .is_ok_and(|o| o.lines().any(|l| l.split(": ").nth(1) == Some(dev)))
    }

    /// Undo whatever an earlier run left, whatever its ports were.
    pub fn cleanup() {
        for f in ["-4", "-6"] {
            while ip(&[f, "rule", "del", "pref", "5000", "lookup", TABLE]).is_ok() {}
            let _ = ip(&[f, "route", "flush", "table", TABLE]);
        }
    }

    /// Returns whether IPv6 can be captured.
    pub fn start(_dev: &str) -> anyhow::Result<bool> {
        let addr = format!("{V6}/128");
        Ok(ip(&["-6", "addr", "add", &addr, "dev", DEV, "nodad"])
            .inspect_err(|e| tracing::warn!(error = %e, "IPv6 capture unavailable"))
            .is_ok())
    }

    /// Make the policy rules cover exactly `want`.
    pub fn set_ports(have: &mut BTreeSet<u16>, want: &BTreeSet<u16>, v6: bool) {
        let families: &[&str] = if v6 { &["-4", "-6"] } else { &["-4"] };
        let apply = |op: &str, port: u16| {
            families.iter().all(|f| {
                protocols(port).iter().all(|p| {
                    rule(f, op, p, port)
                        .inspect_err(|e| tracing::warn!(error = %e, "policy rule change failed"))
                        .is_ok()
                })
            })
        };
        for port in have.difference(want).copied().collect::<Vec<_>>() {
            apply("del", port);
            have.remove(&port);
        }
        for port in want.difference(have).copied().collect::<Vec<_>>() {
            if apply("add", port) {
                have.insert(port);
            }
        }
    }

    pub fn route(_dev: &str, a: &IpAddr, add: bool) -> anyhow::Result<()> {
        let (f, len) = if a.is_ipv4() { ("-4", 32) } else { ("-6", 128) };
        let net = format!("{a}/{len}");
        let op = if add { "replace" } else { "del" };
        ip(&[f, "route", op, &net, "dev", DEV, "table", TABLE])
    }
}

/// macOS: host routes to the utun device. The kernel drops them with the
/// device, so a crash restores the network.
#[cfg(target_os = "macos")]
mod os {
    use super::*;

    pub fn configure(c: &mut tun::Configuration) {
        c.address(V4).destination(V4).netmask("255.255.255.255");
        c.platform_config(|p| {
            p.enable_routing(false);
        });
    }

    pub fn cleanup() {}

    /// macOS shows every VPN as a utun, which vendors are often reached through.
    pub fn via_wireguard(_: &IpAddr) -> bool {
        false
    }

    /// Host routes have no ports; everything to a captured address comes in.
    pub fn set_ports(_: &mut BTreeSet<u16>, _: &BTreeSet<u16>, _: bool) {}

    pub fn start(dev: &str) -> anyhow::Result<bool> {
        Ok(
            exec("ifconfig", &[dev, "inet6", V6, "prefixlen", "128", "alias"])
                .inspect_err(|e| tracing::warn!(error = %e, "IPv6 capture unavailable"))
                .is_ok(),
        )
    }

    /// The interface traffic to `a` uses now (a VPN's utun, en0, …).
    fn interface(a: &IpAddr) -> Option<String> {
        let fam = if a.is_ipv4() { "-inet" } else { "-inet6" };
        exec("route", &["-n", "get", fam, &a.to_string()])
            .ok()?
            .lines()
            .find_map(|l| l.trim().strip_prefix("interface: ").map(String::from))
    }

    pub fn route(dev: &str, a: &IpAddr, add: bool) -> anyhow::Result<()> {
        let fam = if a.is_ipv4() { "-inet" } else { "-inet6" };
        let dst = a.to_string();
        if add {
            // Our own connections keep the path this address had before.
            let via = interface(a).filter(|i| i != dev);
            let via = via.with_context(|| format!("no route to {a}"))?;
            net::set_egress(*a, Some(&via))?;
            exec(
                "route",
                &["-n", "add", fam, "-host", &dst, "-interface", dev],
            )?;
        } else {
            exec(
                "route",
                &["-n", "delete", fam, "-host", &dst, "-interface", dev],
            )?;
            net::set_egress(*a, None)?;
        }
        Ok(())
    }
}

struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        os::cleanup();
    }
}

pub async fn run(engine: Arc<Engine>) -> anyhow::Result<()> {
    net::protect_sockets();
    os::cleanup(); // left over from a crash
    let mut c = tun::Configuration::default();
    c.mtu(MTU).up();
    os::configure(&mut c);
    let dev = tun::create_as_async(&c).context("creating the TUN device (root required)")?;
    let name = dev.tun_name()?;
    let _guard = Guard;
    let v6 = os::start(&name)?;

    let mut cfg = IpStackConfig::default();
    cfg.mtu(MTU).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut tcp = TcpConfig::default();
    // LLM streams can be silent for minutes while a model thinks.
    tcp.timeout = Duration::from_secs(900);
    cfg.with_tcp_config(tcp);
    let mut stack = IpStack::new(cfg, dev);
    let mut routes = tokio::spawn(keep_routes(engine.clone(), name.clone(), v6));
    let stop = crate::shutdown();
    tokio::pin!(stop);
    tracing::info!(dev = %name, ipv6 = v6, "TUN capture running");
    crate::health::update(|h| {
        h.capture_running = true;
        h.capture_error = None;
    });
    loop {
        tokio::select! {
            s = stack.accept() => match s {
                Ok(IpStackStream::Tcp(t)) => {
                    let (src, dst) = (t.local_addr(), t.peer_addr());
                    tokio::spawn(engine.clone().handle(t, src, dst));
                }
                // QUIC would bypass inspection; dropping it makes clients use TCP.
                Ok(_) => {}
                Err(e) => bail!("TUN stack stopped: {e}"),
            },
            r = &mut routes => bail!("route keeper stopped: {r:?}"),
            _ = &mut stop => {
                routes.abort();
                return Ok(());
            }
        }
    }
}

/// Routable unicast only: a poisoned answer must not capture loopback.
pub fn routable(a: &IpAddr) -> bool {
    if a.is_loopback() || a.is_unspecified() || a.is_multicast() {
        return false;
    }
    match a {
        IpAddr::V4(v) => !v.is_link_local() && !v.is_broadcast(),
        IpAddr::V6(v) => !v.is_unicast_link_local() && v.to_ipv4_mapped().is_none(),
    }
}

async fn keep_routes(engine: Arc<Engine>, dev: String, v6: bool) {
    // Address → when DNS last returned it, and for which host.
    let mut seen: HashMap<IpAddr, (Instant, String)> = HashMap::new();
    let mut ports = BTreeSet::new();
    // Never capture the path to the gateway itself.
    let gw: Option<String> = engine
        .control
        .gateway
        .parse::<hyper::Uri>()
        .ok()
        .and_then(|u| u.host().map(String::from));
    loop {
        let settings = engine.policy().config.settings.clone();
        let policy = engine.policy();
        let remote = engine.blocked_remote(&policy);
        let wanted: BTreeSet<u16> = if settings.interception {
            settings
                .domains
                .iter()
                .map(|d| d.port)
                .chain(remote.iter().map(|r| r.port))
                .collect()
        } else {
            BTreeSet::new()
        };
        os::set_ports(&mut ports, &wanted, v6);
        let mut want = Vec::new();
        let mut total = 0;
        let mut resolved = 0;
        if settings.interception {
            let hosts = settings
                .domains
                .iter()
                .map(|d| (d.host.clone(), d.port))
                .chain(remote.iter().map(|r| (r.host.clone(), r.port)));
            for (dhost, dport) in hosts {
                let d = ogr_edge_proto::DomainRule {
                    host: dhost,
                    port: dport,
                    tls: true,
                    only_apps: vec![],
                    mode: ogr_edge_proto::Mode::Gateway,
                    routes: vec![],
                };
                let d = &d;
                if gw
                    .as_deref()
                    .is_some_and(|g| g.eq_ignore_ascii_case(&d.host))
                {
                    continue;
                }
                total += 1;
                let look = tokio::net::lookup_host((d.host.as_str(), d.port));
                match tokio::time::timeout(Duration::from_secs(3), look).await {
                    Ok(Ok(a)) => {
                        resolved += 1;
                        want.extend(a.map(|a| (a.ip(), d.host.clone())));
                    }
                    _ => tracing::warn!(host = %d.host, "cannot resolve managed host"),
                }
            }
        } else {
            // Kill switch: stop capturing at once, don't wait out KEEP.
            for a in seen.keys() {
                route(&dev, a, false);
            }
            seen.clear();
        }
        for (a, host) in want {
            if !routable(&a) || (a.is_ipv6() && !v6) {
                continue;
            }
            // A rule that names the address itself means it.
            if !seen.contains_key(&a) && host.parse::<IpAddr>().is_err() && os::via_wireguard(&a) {
                tracing::info!(addr = %a, %host, "reached through WireGuard; not captured");
                continue;
            }
            if !seen.contains_key(&a) && !route(&dev, &a, true) {
                continue;
            }
            seen.insert(a, (Instant::now(), host));
        }
        seen.retain(|a, (t, host)| {
            // A host taken out of the policy is let go at once.
            let managed = settings.domains.iter().any(|d| &d.host == host);
            let keep = managed && t.elapsed() < KEEP;
            if !keep {
                route(&dev, a, false);
            }
            keep
        });
        let routes = seen.len();
        crate::health::update(|h| {
            h.domains_total = total;
            h.domains_resolved = resolved;
            h.routes = routes;
        });
        tokio::time::sleep(RESOLVE_EVERY).await;
    }
}

fn route(dev: &str, a: &IpAddr, add: bool) -> bool {
    os::route(dev, a, add)
        .inspect_err(|e| tracing::warn!(error = %format!("{e:#}"), "route change failed"))
        .inspect(|()| tracing::info!(addr = %a, add, "route"))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unicast_is_routed() {
        for bad in [
            "127.0.0.1",
            "0.0.0.0",
            "169.254.1.1",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!routable(&bad.parse().unwrap()), "{bad}");
        }
        assert!(routable(&"160.79.104.10".parse().unwrap()));
    }
}
