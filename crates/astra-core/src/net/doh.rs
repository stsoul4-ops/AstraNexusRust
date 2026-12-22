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
const OS_DNS_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DNS_CACHE_ENTRIES: usize = 256;

type DnsCache = Arc<RwLock<HashMap<String, (Instant, Vec<IpAddr>)>>>;

/// Resilient DNS resolver wired into `AstraHttpClient`:
/// - Uses OS DNS first when VPN is active (preserving TUN/FakeIP routing), falling back to DoH.
/// - When VPN is NOT active, filters stale VPN FakeIPs (`198.18.0.0/15`) and races DoH
///   (`1.1.1.1`, `8.8.8.8`, `9.9.9.9:5053`) if OS DNS fails, times out, or returns only FakeIPs.
/// - Caches resolved IPs in `Arc<RwLock<...>>` for `DNS_CACHE_TTL` (300s) and exposes
///   `clear_cache()` and `set_vpn_active()` for instant recovery on Wi-Fi <-> Cellular / VPN switches.
pub struct AstraDnsResolver {
    doh_client: RwLock<reqwest::Client>,
    doh_endpoints: Vec<String>,
    cache: DnsCache,
    vpn_active: AtomicBool,
}

impl AstraDnsResolver {
    pub fn new(doh_client: reqwest::Client) -> Arc<Self> {
        Arc::new(Self {
            doh_client: RwLock::new(doh_client),
            doh_endpoints: DOH_ENDPOINTS.iter().map(|s| (*s).to_string()).collect(),
            cache: Arc::new(RwLock::new(HashMap::new())),
            vpn_active: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_doh_endpoints(
        doh_client: reqwest::Client,
        doh_endpoints: Vec<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            doh_client: RwLock::new(doh_client),
            doh_endpoints,
            cache: Arc::new(RwLock::new(HashMap::new())),
            vpn_active: AtomicBool::new(false),
        })
    }

    pub fn set_doh_client(&self, doh_client: reqwest::Client) {
        *self.doh_client.write() = doh_client;
    }

    pub fn set_vpn_active(&self, active: bool) {
        self.vpn_active.store(active, Ordering::Relaxed);
    }

    pub fn is_vpn_active(&self) -> bool {
        self.vpn_active.load(Ordering::Relaxed)
    }

    pub fn cache_len(&self) -> usize {
        self.cache.read().len()
    }

    pub fn clear_cache(&self) {
        self.cache.write().clear();
        tracing::debug!("Cleared AstraDnsResolver cache");
    }

    #[cfg(test)]
    pub(crate) fn insert_test_cache_entry(&self, host: &str, ip: IpAddr) {
        store_dns_cache(&self.cache, &host.to_ascii_lowercase(), &[ip]);
    }

    pub async fn resolve_host(&self, host: &str) -> CoreResult<Vec<IpAddr>> {
        let doh_client = self.doh_client.read().clone();
        resolve_host_inner(
            host.to_string(),
            doh_client,
            self.doh_endpoints.clone(),
            self.cache.clone(),
            self.vpn_active.load(Ordering::Relaxed),
        )
        .await
        .map_err(|e| CoreError::Network(e.to_string()))
    }
}

fn store_dns_cache(cache: &DnsCache, host: &str, ips: &[IpAddr]) {
    if ips.is_empty() {
        return;
    }
    let mut map = cache.write();
    if map.len() >= MAX_DNS_CACHE_ENTRIES {
        map.retain(|_, (ts, _)| ts.elapsed() < DNS_CACHE_TTL);
        if map.len() >= MAX_DNS_CACHE_ENTRIES {
            map.clear();
        }
    }
    map.insert(host.to_string(), (Instant::now(), ips.to_vec()));
}

async fn resolve_host_inner(
    raw_host: String,
    doh_client: reqwest::Client,
    doh_endpoints: Vec<String>,
    cache: DnsCache,
    vpn_active: bool,
) -> Result<Vec<IpAddr>, std::io::Error> {
    let host = raw_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }

    if is_loopback_host(&host) {
        let lookup =
            tokio::time::timeout(OS_DNS_TIMEOUT, tokio::net::lookup_host((host.as_str(), 0)))
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("loopback DNS lookup timed out for {host}"),
                    )
                })??;
        let ips: Vec<IpAddr> = lookup.map(|sa| sa.ip()).collect();
        return if ips.is_empty() {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no addresses for loopback host {host}"),
            ))
        } else {
            Ok(ips)
        };
    }

    if let Some((ts, ips)) = cache.read().get(&host).cloned()
        && ts.elapsed() < DNS_CACHE_TTL
        && !ips.is_empty()
    {
        return Ok(ips);
    }

    let os_ips: Vec<IpAddr> = match tokio::time::timeout(
        OS_DNS_TIMEOUT,
        tokio::net::lookup_host((host.as_str(), 0)),
    )
    .await
    {
        Ok(Ok(iter)) => iter.map(|sa| sa.ip()).collect(),
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            tracing::warn!(host = %host, "OS DNS lookup timed out after 2s; falling back to DoH");
            Vec::new()
        }
    };

    if vpn_active && !os_ips.is_empty() {
        store_dns_cache(&cache, &host, &os_ips);
        return Ok(os_ips);
    }

    let public_os = filter_public_ips(os_ips.iter().copied());
    if !public_os.is_empty() {
        store_dns_cache(&cache, &host, &public_os);
        return Ok(public_os);
    }

    // OS DNS failed, timed out, or returned only FakeIP/private addresses (e.g. stale 198.18.0.0/15)
    let endpoint_refs: Vec<&str> = doh_endpoints.iter().map(String::as_str).collect();
    if let Ok(doh_ips) =
        resolve_host_doh_with_endpoints(&doh_client, &host, &endpoint_refs, Duration::from_secs(4))
            .await
        && !doh_ips.is_empty()
    {
        store_dns_cache(&cache, &host, &doh_ips);
        return Ok(doh_ips);
    }

    // Preserve private/LAN self-hosted servers when DoH has no public record
    if !os_ips.is_empty() {
        store_dns_cache(&cache, &host, &os_ips);
        return Ok(os_ips);
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("DNS resolution failed for {host}"),
    ))
}

impl Resolve for AstraDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let doh_client = self.doh_client.read().clone();
        let doh_endpoints = self.doh_endpoints.clone();
        let cache = self.cache.clone();
        let vpn_active = self.vpn_active.load(Ordering::Relaxed);

        Box::pin(async move {
            let ips =
                resolve_host_inner(host, doh_client, doh_endpoints, cache, vpn_active).await?;
            let addrs: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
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

    #[tokio::test]
    async fn resolve_host_falls_back_to_doh_and_caches_result() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = hits.clone();

        let accept_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let hits_inner = hits_c.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    hits_inner.fetch_add(1, Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let body = if path.contains("type=A") && !path.contains("type=AAAA") {
                        r#"{"Status":0,"Answer":[{"type":1,"data":"31.57.13.130"}]}"#
                    } else {
                        r#"{"Status":0,"Answer":[]}"#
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
        let resolver = AstraDnsResolver::with_doh_endpoints(client, vec![endpoint]);

        let expected: IpAddr = "31.57.13.130".parse().unwrap();
        let first = resolver
            .resolve_host("cache-test.invalid")
            .await
            .expect("DoH fallback for .invalid domain");
        assert_eq!(first, vec![expected]);
        let hits_after_first = hits.load(Ordering::SeqCst);
        assert!(hits_after_first >= 1);

        // Shut down mock DoH server: second lookup must be served straight from Arc<RwLock<...>> cache.
        accept_task.abort();
        let second = resolver
            .resolve_host("CACHE-TEST.INVALID")
            .await
            .expect("cached entry must survive after DoH server stops");
        assert_eq!(second, vec![expected]);
        assert_eq!(hits.load(Ordering::SeqCst), hits_after_first);

        resolver.clear_cache();
        assert!(resolver.cache.read().is_empty());
        assert!(resolver.resolve_host("cache-test.invalid").await.is_err());
    }
}
