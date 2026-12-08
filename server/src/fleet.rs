//! Fleet roster and per-host online status.
//! Configured in the main hyprhand.json under the `fleet` key.

use serde_json::Value;

use crate::config::Config;

pub async fn status(cfg: &Config) -> Vec<Value> {
    if cfg.fleet.hosts.is_empty() {
        return vec![];
    }

    // Get Tailscale peer online map.
    let online_map = tailscale_online_map().await;

    cfg.fleet.hosts
        .iter()
        .map(|h| {
            let online = online_map.get(&h.name).copied();
            serde_json::json!({
                "name": h.name,
                "label": h.label.as_deref().unwrap_or(&h.name),
                "url": h.url,
                "online": online,
            })
        })
        .collect()
}

async fn tailscale_status() -> Option<Value> {
    let out = tokio::time::timeout(
        tokio::time::Duration::from_secs(5),
        tokio::process::Command::new("tailscale")
            .args(["status", "--json"])
            .output(),
    )
    .await;
    match out {
        Ok(Ok(o)) if o.status.success() => serde_json::from_slice(&o.stdout).ok(),
        _ => None,
    }
}

/// Where else hyprhand might be: this machine and every online Linux peer on
/// the tailnet, plus the configured fleet. A phone can't list tailnet peers
/// itself (and their 100.64.0.0/10 addresses are too many to probe), so it
/// asks a rig it already knows, then checks each candidate URL on its own.
pub async fn discover(cfg: &Config) -> Vec<Value> {
    let mut out = vec![];
    if let Some(data) = tailscale_status().await {
        let peers = data["Peer"].as_object().into_iter().flat_map(|p| p.values());
        for (node, is_self) in std::iter::once((&data["Self"], true)).chain(peers.map(|p| (p, false))) {
            let linux = node["OS"].as_str() == Some("linux");
            let online = is_self || node["Online"].as_bool() == Some(true);
            let Some(name) = node["HostName"].as_str() else { continue };
            if !linux || !online {
                continue;
            }
            let mut urls = vec![];
            // `tailscale serve` gives HTTPS on the MagicDNS name.
            if let Some(dns) = node["DNSName"].as_str().map(|d| d.trim_end_matches('.')) {
                if !dns.is_empty() {
                    urls.push(format!("https://{dns}"));
                }
            }
            let v4 = node["TailscaleIPs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|ip| ip.as_str())
                .find(|ip| ip.contains('.'));
            if let Some(ip) = v4 {
                urls.push(format!("http://{ip}:{}", cfg.server.port));
            }
            out.push(serde_json::json!({ "name": name, "urls": urls }));
        }
    }
    for h in &cfg.fleet.hosts {
        out.push(serde_json::json!({
            "name": h.label.as_deref().unwrap_or(&h.name),
            "urls": [h.url],
        }));
    }
    out
}

async fn tailscale_online_map() -> std::collections::HashMap<String, bool> {
    let Some(data) = tailscale_status().await else {
        return std::collections::HashMap::new();
    };

    let mut map = std::collections::HashMap::new();

    // Self is always online.
    if let Some(name) = data["Self"]["HostName"].as_str() {
        map.insert(name.to_string(), true);
    }

    if let Some(peers) = data["Peer"].as_object() {
        for peer in peers.values() {
            if let (Some(name), Some(online)) = (peer["HostName"].as_str(), peer["Online"].as_bool()) {
                map.insert(name.to_string(), online);
            }
        }
    }

    map
}
