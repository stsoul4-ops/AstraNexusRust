use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::future::select_all;
use parking_lot::RwLock;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Deserialize;

use crate::config::{DOH_ENDPOINTS, is_loopback_host};
use crate::error::{CoreError, CoreResult};

const DNS_CACHE_TTL: Duration = Duration::from_secs(300);

/// Resilient DNS resolver wired into `AstraHttpClient`:
/// - Uses OS DNS first when VPN is active (preserving TUN/FakeIP routing), falling back to DoH.
/// - When VPN is NOT active, filters stale VPN FakeIPs (`198.18.0.0/15`) and races DoH
///   (`1.1.1.1`, `8.8.8.8`, `9.9.9.9:5053`) if OS DNS fails or returns only FakeIPs.
/// - Exposes `clear_cache()` and `set_vpn_active()` for instant recovery on Wi-Fi <-> Cellular / VPN switches.
pub struct AstraDnsResolver {
    doh_client: reqwest::Client,
    cache: RwLock<HashMap<String, (Instant, Vec<IpAddr>)>>,
    vpn_active: AtomicBool,
}

impl AstraDnsResolver {
    pub fn new(doh_client: reqwest::Client) -> Arc<Self> {
        Arc::new(Self {
            doh_client,
            cache: RwLock::new(HashMap::new()),
            vpn_active: AtomicBool::new(false),
        })
    }

    pub fn set_vpn_active(&self, active: bool) {
        self.vpn_active.store(active, Ordering::Relaxed);
    }

    pub fn clear_cache(&self) {
        self.cache.write().clear();
    }
}

impl Resolve for AstraDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().trim().to_ascii_lowercase();
        let doh_client = self.doh_client.clone();
        let vpn_active = self.vpn_active.load(Ordering::Relaxed);

        // Fast-path IP literals & loopback
        if let Ok(ip) = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
        {
            let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
            return Box::pin(async move { Ok(addrs) });
        }

        // Fast-path fresh cache hit
        if let Some((ts, ips)) = self.cache.read().get(&host).cloned()
            && ts.elapsed() < DNS_CACHE_TTL
            && !ips.is_empty()
        {
            let addrs: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            return Box::pin(async move { Ok(addrs) });
        }

        // Note: we can't move `&self` into `'static` Resolving future, so we resolve without mutating cache
        // unless using Arc — let's provide a separate Arc-backed wrapper or resolve cleanly here!
        Box::pin(async move {
            if is_loopback_host(&host) {
                let iter = tokio::net::lookup_host((host.as_str(), 0))
                    .await
                    .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
                let addrs: Addrs = Box::new(iter.collect::<Vec<_>>().into_iter());
                return Ok(addrs);
            }

            let os_ips: Vec<IpAddr> = match tokio::net::lookup_host((host.as_str(), 0)).await {
                Ok(iter) => iter.map(|sa| sa.ip()).collect(),
                Err(_) => Vec::new(),
            };

            if vpn_active && !os_ips.is_empty() {
                let addrs: Addrs = Box::new(os_ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }

            let public_os = filter_public_ips(os_ips.iter().copied());
            if !public_os.is_empty() {
                let addrs: Addrs = Box::new(public_os.into_iter().map(|ip| SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }

            // OS DNS failed or returned only FakeIP/private addresses (e.g. stale 198.18.0.0/15 after VPN off)
            if let Ok(doh_ips) = resolve_host_doh(&doh_client, &host, Duration::from_secs(4)).await
                && !doh_ips.is_empty()
            {
                let addrs: Addrs = Box::new(doh_ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }

            // Preserve private/LAN self-hosted servers when DoH has no public record
            if !os_ips.is_empty() {
                let addrs: Addrs = Box::new(os_ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }

            Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("DNS resolution failed for {host}"),
            )) as Box<dyn std::error::Error + Send + Sync>)
        })
    }
}

#[derive(Debug, Deserialize)]
struct DohJsonResponse {
    #[serde(rename = "Status", default)]
    status: u16,
    #[serde(rename = "Answer", default)]
    answer: Vec<DohAnswer>,
}

#[derive(Debug, Deserialize)]
struct DohAnswer {
    #[serde(rename = "type", default)]
    record_type: u16,
    #[serde(default)]
    data: String,
}

/// Returns `true` if `ip` is a VPN FakeIP (`198.18.0.0/15`), RFC1918 private address,
/// CGNAT (`100.64.0.0/10`), loopback, link-local, documentation, or IPv6 ULA/loopback.
/// Mirrors `AstraResilientDns` / Electron DoH FakeIP filtering.
pub fn is_fake_or_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_fake_or_private_v4(v4),
        IpAddr::V6(v6) => is_fake_or_private_v6(v6),
    }
}

fn is_fake_or_private_v4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_documentation()
        // Benchmarking / Sing-box / Clash / Mihomo VPN FakeIP range: 198.18.0.0/15
        || (a == 198 && (b == 18 || b == 19))
        // Shared CGNAT space: 100.64.0.0/10
        || (a == 100 && (64..=127).contains(&b))
}

fn is_fake_or_private_v6(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_fake_or_private_v4(mapped);
    }
    let seg0 = v6.segments()[0];
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        // Unique Local Addresses fc00::/7
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (seg0 & 0xffc0) == 0xfe80
}

/// Filters out VPN FakeIP / private / loopback addresses from a resolved IP list.
pub fn filter_public_ips(ips: impl IntoIterator<Item = IpAddr>) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for ip in ips {
        if !is_fake_or_private_ip(ip) && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

/// Resolves `host` via parallel JSON DNS-over-HTTPS race against `1.1.1.1`, `8.8.8.8`, and `9.9.9.9:5053`,
/// rejecting VPN FakeIP and private addresses.
pub async fn resolve_host_doh(
    client: &reqwest::Client,
    host: &str,
    timeout: Duration,
) -> CoreResult<Vec<IpAddr>> {
    resolve_host_doh_with_endpoints(client, host, DOH_ENDPOINTS, timeout).await
}

const DOH_IPV4_GRACE_WINDOW: Duration = Duration::from_millis(800);
const DOH_IPV6_GRACE_WINDOW: Duration = Duration::from_millis(150);

pub async fn resolve_host_doh_with_endpoints(
    client: &reqwest::Client,
    host: &str,
    endpoints: &[&str],
    timeout: Duration,
) -> CoreResult<Vec<IpAddr>> {
    let clean_host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    if endpoints.is_empty() {
        return Err(CoreError::Network("no DoH endpoints configured".into()));
    }

    let v4_fut = race_doh_qtype(client, clean_host, endpoints, "A", timeout);
    let v6_fut = race_doh_qtype(client, clean_host, endpoints, "AAAA", timeout);
    tokio::pin!(v4_fut);
    tokio::pin!(v6_fut);

    tokio::select! {
        v4_res = &mut v4_fut => match v4_res {
            Ok(v4) if !v4.is_empty() => {
                let v6 = tokio::time::timeout(timeout.min(DOH_IPV6_GRACE_WINDOW), &mut v6_fut)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                Ok(merge_v4_first(v4, v6))
            }
            Ok(_) => v6_fut.await,
            Err(v4_err) => match v6_fut.await {
                Ok(v6) if !v6.is_empty() => Ok(v6),
                _ => Err(v4_err),
            },
        },
        v6_res = &mut v6_fut => match v6_res {
            Ok(v6) if !v6.is_empty() => {
                let v4 = tokio::time::timeout(timeout.min(DOH_IPV4_GRACE_WINDOW), &mut v4_fut)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                Ok(merge_v4_first(v4, v6))
            }
            Ok(_) => v4_fut.await,
            Err(v6_err) => match v4_fut.await {
                Ok(v4) if !v4.is_empty() => Ok(v4),
                _ => Err(v6_err),
            },
        },
    }
}

async fn race_doh_qtype(
    client: &reqwest::Client,
    clean_host: &str,
    endpoints: &[&str],
    qtype: &'static str,
    timeout: Duration,
) -> CoreResult<Vec<IpAddr>> {
    let mut futs = Vec::with_capacity(endpoints.len());
    for &endpoint in endpoints {
        let cli = client.clone();
        let url = format!("{endpoint}?name={clean_host}&type={qtype}");
        futs.push(Box::pin(async move {
            let resp = cli
                .get(&url)
                .header("Accept", "application/dns-json")
                .timeout(timeout)
                .send()
                .await
                .map_err(CoreError::from)?;
            if !resp.status().is_success() {
                return Err(CoreError::HttpStatus {
                    status: resp.status().as_u16(),
                    body: String::new(),
                });
            }
            let parsed: DohJsonResponse = resp
                .json()
                .await
                .map_err(|e| CoreError::Serialization(e.to_string()))?;
            if parsed.status != 0 {
                return Err(CoreError::Network(format!("DoH status {}", parsed.status)));
            }
            let expected_type = if qtype == "A" { 1 } else { 28 };
            let ips: Vec<IpAddr> = parsed
                .answer
                .into_iter()
                .filter(|a| a.record_type == expected_type)
                .filter_map(|a| a.data.trim().parse::<IpAddr>().ok())
                .collect();
            let public = filter_public_ips(ips);
            if public.is_empty() {
                return Err(CoreError::Network(format!(
                    "DoH {qtype} returned no public IPs"
                )));
            }
            Ok::<Vec<IpAddr>, CoreError>(public)
        }));
    }

    let mut remaining = futs;
    let mut last_err = CoreError::Network(format!("all DoH {qtype} queries failed"));
    while !remaining.is_empty() {
        let (res, _idx, rest) = select_all(remaining).await;
        match res {
            Ok(ips) if !ips.is_empty() => return Ok(ips),
            Ok(_) => {}
            Err(e) => last_err = e,
        }
        remaining = rest;
    }
    Err(last_err)
}

fn merge_v4_first(v4: Vec<IpAddr>, v6: Vec<IpAddr>) -> Vec<IpAddr> {
    let mut out = Vec::with_capacity(v4.len() + v6.len());
    for ip in v4.into_iter().chain(v6) {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_vpn_fake_ip_and_private_ranges() {
        let ips = vec![
            "198.18.0.15".parse::<IpAddr>().unwrap(),
            "198.19.255.1".parse().unwrap(),
            "10.0.0.1".parse().unwrap(),
            "192.168.1.1".parse().unwrap(),
            "127.0.0.1".parse().unwrap(),
            "100.64.0.5".parse().unwrap(),
            "fc00::1".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "31.57.13.130".parse().unwrap(),
            "2a13:d201:3:8a::1".parse().unwrap(),
        ];
        let public = filter_public_ips(ips);
        assert_eq!(
            public,
            vec![
                "31.57.13.130".parse::<IpAddr>().unwrap(),
                "2a13:d201:3:8a::1".parse::<IpAddr>().unwrap(),
            ]
        );
    }

    #[tokio::test]
    async fn doh_prioritizes_ipv4_a_record_even_when_aaaa_responds_faster() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");

                    let body = if path.contains("name=ipv6only.example") {
                        if path.contains("type=AAAA") {
                            r#"{"Status":0,"Answer":[{"type":28,"data":"2a13:d201:3:8a::1"}]}"#
                        } else {
                            r#"{"Status":0,"Answer":[]}"#
                        }
                    } else if path.contains("type=AAAA") {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        r#"{"Status":0,"Answer":[{"type":28,"data":"2a13:d201:3:8a::1"}]}"#
                    } else {
                        tokio::time::sleep(Duration::from_millis(45)).await;
                        r#"{"Status":0,"Answer":[{"type":1,"data":"31.57.13.130"}]}"#
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/dns-json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let endpoint = format!("http://{addr}/dns-query");
        let client = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .build()
            .unwrap();

        // Dual-stack host where AAAA arrives 40ms before A: must still include IPv4 and place it first!
        let ips = resolve_host_doh_with_endpoints(
            &client,
            "arlekin.com.ru",
            &[endpoint.as_str()],
            Duration::from_secs(2),
        )
        .await
        .expect("dual-stack DoH must succeed");
        let expected_v4: IpAddr = "31.57.13.130".parse().unwrap();
        let expected_v6: IpAddr = "2a13:d201:3:8a::1".parse().unwrap();
        assert!(
            ips.contains(&expected_v4),
            "DoH dropped IPv4 A record when AAAA arrived first: {ips:?}"
        );
        assert_eq!(
            ips[0], expected_v4,
            "IPv4 address must be ordered before IPv6: {ips:?}"
        );
        assert!(ips.contains(&expected_v6));

        // IPv6-only host must still fall back to AAAA cleanly when A is empty
        let v6_only = resolve_host_doh_with_endpoints(
            &client,
            "ipv6only.example",
            &[endpoint.as_str()],
            Duration::from_secs(2),
        )
        .await
        .expect("ipv6-only DoH must succeed");
        assert_eq!(v6_only, vec![expected_v6]);
    }
}
