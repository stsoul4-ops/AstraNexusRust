use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use futures_util::future::select_all;
use serde::Deserialize;

use crate::config::DOH_ENDPOINTS;
use crate::error::{CoreError, CoreResult};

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

    let mut futs = Vec::new();
    for &endpoint in endpoints {
        for qtype in ["A", "AAAA"] {
            let cli = client.clone();
            let url = format!("{endpoint}?name={clean_host}&type={qtype}");
            futs.push(Box::pin(async move {
                let resp = cli
                    .get(&url)
                    .header("Accept", "application/dns-json")
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(|e| CoreError::Network(e.to_string()))?;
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
                let ips: Vec<IpAddr> = parsed
                    .answer
                    .into_iter()
                    .filter(|a| a.record_type == 1 || a.record_type == 28)
                    .filter_map(|a| a.data.trim().parse::<IpAddr>().ok())
                    .collect();
                let public = filter_public_ips(ips);
                if public.is_empty() {
                    return Err(CoreError::Network("DoH returned no public IPs".into()));
                }
                Ok::<Vec<IpAddr>, CoreError>(public)
            }));
        }
    }

    let mut remaining = futs;
    let mut last_err = CoreError::Network("all DoH queries failed".into());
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
}
