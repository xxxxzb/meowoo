//! Offline converter from node share URIs and Base64 subscription bodies into Clash/mihomo YAML.
//!
//! Supports `ss://`, `trojan://`, `vless://`, `vmess://`, `hysteria2://`, `hy2://`, and `anytls://`
//! without sending credentials to any third-party conversion server.

use std::collections::{BTreeMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use url::Url;

const SUPPORTED_SCHEMES: &[&str] = &[
    "ss://",
    "trojan://",
    "vless://",
    "vmess://",
    "hysteria2://",
    "hy2://",
    "anytls://",
];

const RESERVED_PROXY_NAMES: &[&str] = &[
    "节点选择",
    "自动选择",
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "PASS",
    "COMPATIBLE",
    "GLOBAL",
];

/// Returns true if `input` starts with a recognized proxy share link scheme.
#[must_use]
pub fn looks_like_proxy_uri(input: &str) -> bool {
    let lower = input
        .trim_start_matches('\u{feff}')
        .trim()
        .to_ascii_lowercase();
    SUPPORTED_SCHEMES.iter().any(|s| lower.starts_with(s))
}

/// Attempts to parse plaintext or Base64-encoded proxy URI lines into a Clash YAML profile.
/// Returns `(yaml, node_count)` when at least one valid node is extracted.
#[must_use]
pub fn convert_uri_subscription_to_yaml(raw: &str) -> Option<(String, usize)> {
    let text = raw.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return None;
    }

    let decoded_raw = if text.lines().any(looks_like_proxy_uri) {
        text.to_string()
    } else {
        decode_base64_utf8(text)?
    };
    let decoded = decoded_raw.trim_start_matches('\u{feff}');

    let mut proxies: Vec<Value> = Vec::new();
    let mut used_names: HashSet<String> = RESERVED_PROXY_NAMES
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    for line in decoded.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(mut node) = parse_single_uri(trimmed) {
            let base_name = node
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Node")
                .to_string();
            if crate::config_gen::is_subscription_notice(&base_name) {
                continue;
            }
            let unique_name = deduplicate_name(&base_name, &mut used_names);
            if let Some(obj) = node.as_object_mut() {
                obj.insert("name".into(), Value::String(unique_name));
            }
            proxies.push(node);
        }
    }

    if proxies.is_empty() {
        return None;
    }

    let names: Vec<Value> = proxies
        .iter()
        .filter_map(|p| p.get("name").cloned())
        .collect();
    let mut select_members = vec![Value::String("自动选择".into())];
    select_members.extend(names.clone());
    select_members.push(Value::String("DIRECT".into()));

    let mut root: BTreeMap<String, Value> = BTreeMap::new();
    root.insert("proxies".into(), Value::Array(proxies));
    root.insert(
        "proxy-groups".into(),
        json!([
            {
                "name": "节点选择",
                "type": "select",
                "proxies": select_members,
            },
            {
                "name": "自动选择",
                "type": "url-test",
                "proxies": names,
                "url": "https://www.gstatic.com/generate_204",
                "interval": 300,
            }
        ]),
    );
    root.insert("rules".into(), json!(["MATCH,节点选择"]));

    let count = root["proxies"].as_array().map_or(0, Vec::len);
    let yaml = serde_saphyr::to_string(&root).ok()?;
    Some((yaml, count))
}

fn is_reserved_proxy_name(name: &str) -> bool {
    RESERVED_PROXY_NAMES
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(name))
}

fn deduplicate_name(base: &str, used: &mut HashSet<String>) -> String {
    if !is_reserved_proxy_name(base) && used.insert(base.to_string()) {
        return base.to_string();
    }
    for n in 2..=9999 {
        let candidate = format!("{base} ({n})");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    format!("{base}-dup")
}

fn decode_base64_utf8(input: &str) -> Option<String> {
    let compact: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    let bytes = STANDARD
        .decode(&compact)
        .or_else(|_| STANDARD_NO_PAD.decode(&compact))
        .or_else(|_| URL_SAFE.decode(&compact))
        .or_else(|_| URL_SAFE_NO_PAD.decode(&compact))
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn parse_single_uri(uri: &str) -> Option<Value> {
    let lower = uri.to_ascii_lowercase();
    if lower.starts_with("ss://") {
        parse_ss(uri)
    } else if lower.starts_with("trojan://") {
        parse_trojan(uri)
    } else if lower.starts_with("vless://") {
        parse_vless(uri)
    } else if lower.starts_with("vmess://") {
        parse_vmess(uri)
    } else if lower.starts_with("hysteria2://") || lower.starts_with("hy2://") {
        parse_hysteria2(uri)
    } else if lower.starts_with("anytls://") {
        parse_anytls(uri)
    } else {
        None
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn strip_scheme_ci<'a>(uri: &'a str, scheme: &str) -> Option<&'a str> {
    let prefix = uri.get(..scheme.len())?;
    prefix
        .eq_ignore_ascii_case(scheme)
        .then(|| &uri[scheme.len()..])
}

fn clean_host(host: &str) -> Option<String> {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    (!unbracketed.is_empty()).then(|| unbracketed.to_string())
}

fn extract_userinfo_password(url: &Url) -> String {
    let user = percent_decode(url.username());
    match url.password() {
        Some(pass) => format!("{user}:{}", percent_decode(pass)),
        None => user,
    }
}

fn parse_ss_host_port(hostport: &str) -> Option<(String, u16)> {
    let authority = hostport.trim().trim_end_matches('/');
    // Use non-special `ss://` scheme so `url::Url` never drops default HTTP/HTTPS ports like 80/443.
    let parsed = Url::parse(&format!("ss://{authority}")).ok()?;
    let server = parsed.host_str().and_then(clean_host)?;
    let port = parsed.port()?;
    Some((server, port))
}

fn query_map(url: &Url) -> BTreeMap<String, String> {
    url.query_pairs()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.into_owned()))
        .collect()
}

fn is_truthy(val: Option<&String>) -> bool {
    matches!(
        val.map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn parse_ss(uri: &str) -> Option<Value> {
    let rest = strip_scheme_ci(uri, "ss://")?;
    let (main, frag) = match rest.split_once('#') {
        Some((m, f)) => (m, Some(percent_decode(f))),
        None => (rest, None),
    };
    let (main_no_q, _q) = main.split_once('?').unwrap_or((main, ""));

    let (method, password, server, port) = if let Some((userinfo, hostport)) =
        main_no_q.split_once('@')
    {
        let decoded_ui = decode_base64_utf8(userinfo).unwrap_or_else(|| percent_decode(userinfo));
        let (m, p) = decoded_ui.split_once(':')?;
        let (server, port) = parse_ss_host_port(hostport)?;
        (m.to_string(), p.to_string(), server, port)
    } else {
        let decoded = decode_base64_utf8(main_no_q)?;
        let (ui, hostport) = decoded.rsplit_once('@')?;
        let (m, p) = ui.split_once(':')?;
        let (server, port) = parse_ss_host_port(hostport)?;
        (m.to_string(), p.to_string(), server, port)
    };

    let name = frag.unwrap_or_else(|| format!("SS {server}:{port}"));
    Some(json!({
        "name": name,
        "type": "ss",
        "server": server,
        "port": port,
        "cipher": method,
        "password": password,
        "udp": true,
    }))
}

fn parse_trojan(uri: &str) -> Option<Value> {
    let url = Url::parse(uri).ok()?;
    let server = url.host_str().and_then(clean_host)?;
    let port = url.port().unwrap_or(443);
    let password = extract_userinfo_password(&url);
    if password.is_empty() {
        return None;
    }
    let q = query_map(&url);
    let name = url
        .fragment()
        .map(percent_decode)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Trojan {server}:{port}"));

    let mut obj = Map::new();
    obj.insert("name".into(), json!(name));
    obj.insert("type".into(), json!("trojan"));
    obj.insert("server".into(), json!(server));
    obj.insert("port".into(), json!(port));
    obj.insert("password".into(), json!(password));
    obj.insert("udp".into(), json!(true));
    if let Some(sni) = q.get("sni").or_else(|| q.get("peer"))
        && !sni.is_empty()
    {
        obj.insert("sni".into(), json!(sni));
    }
    if is_truthy(q.get("allowinsecure").or_else(|| q.get("insecure"))) {
        obj.insert("skip-cert-verify".into(), json!(true));
    }
    if let Some(fp) = q.get("fp")
        && !fp.is_empty()
    {
        obj.insert("client-fingerprint".into(), json!(fp));
    }
    apply_transport_opts(&mut obj, &q);
    Some(Value::Object(obj))
}

fn parse_vless(uri: &str) -> Option<Value> {
    let url = Url::parse(uri).ok()?;
    let server = url.host_str().and_then(clean_host)?;
    let port = url.port().unwrap_or(443);
    let uuid = percent_decode(url.username());
    if uuid.is_empty() {
        return None;
    }
    let q = query_map(&url);
    let name = url
        .fragment()
        .map(percent_decode)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("VLESS {server}:{port}"));

    let security = q.get("security").map(String::as_str).unwrap_or("none");
    let mut obj = Map::new();
    obj.insert("name".into(), json!(name));
    obj.insert("type".into(), json!("vless"));
    obj.insert("server".into(), json!(server));
    obj.insert("port".into(), json!(port));
    obj.insert("uuid".into(), json!(uuid));
    obj.insert("udp".into(), json!(true));
    obj.insert("tls".into(), json!(matches!(security, "tls" | "reality")));

    if let Some(sni) = q.get("sni").or_else(|| q.get("servername"))
        && !sni.is_empty()
    {
        obj.insert("servername".into(), json!(sni));
    }
    if let Some(flow) = q.get("flow")
        && !flow.is_empty()
    {
        obj.insert("flow".into(), json!(flow));
    }
    if let Some(fp) = q.get("fp")
        && !fp.is_empty()
    {
        obj.insert("client-fingerprint".into(), json!(fp));
    }
    if is_truthy(q.get("allowinsecure").or_else(|| q.get("insecure"))) {
        obj.insert("skip-cert-verify".into(), json!(true));
    }
    if security == "reality" {
        let mut ropts = Map::new();
        if let Some(pbk) = q.get("pbk") {
            ropts.insert("public-key".into(), json!(pbk));
        }
        if let Some(sid) = q.get("sid") {
            ropts.insert("short-id".into(), json!(sid));
        }
        if !ropts.is_empty() {
            obj.insert("reality-opts".into(), Value::Object(ropts));
        }
    }
    apply_transport_opts(&mut obj, &q);
    Some(Value::Object(obj))
}

fn parse_vmess(uri: &str) -> Option<Value> {
    let payload = strip_scheme_ci(uri, "vmess://")?;
    let decoded = decode_base64_utf8(payload)?;
    let v: Value = serde_json::from_str(&decoded).ok()?;
    let server = v.get("add").and_then(Value::as_str).and_then(clean_host)?;
    let port: u16 = match v.get("port")? {
        Value::Number(n) => n.as_u64()?.try_into().ok()?,
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    let uuid = v.get("id").and_then(Value::as_str)?.to_string();
    let alter_id: u64 = match v.get("aid") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    };
    let name = v
        .get("ps")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("VMess {server}:{port}"));

    let mut obj = Map::new();
    obj.insert("name".into(), json!(name));
    obj.insert("type".into(), json!("vmess"));
    obj.insert("server".into(), json!(server));
    obj.insert("port".into(), json!(port));
    obj.insert("uuid".into(), json!(uuid));
    obj.insert("alterId".into(), json!(alter_id));
    obj.insert(
        "cipher".into(),
        json!(v.get("scy").and_then(Value::as_str).unwrap_or("auto")),
    );
    obj.insert("udp".into(), json!(true));

    if v.get("tls").and_then(Value::as_str) == Some("tls") {
        obj.insert("tls".into(), json!(true));
        if let Some(sni) = v
            .get("sni")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            obj.insert("servername".into(), json!(sni));
        }
    }
    if let Some(net) = v.get("net").and_then(Value::as_str)
        && net == "ws"
    {
        obj.insert("network".into(), json!("ws"));
        let mut ws = Map::new();
        if let Some(path) = v
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            ws.insert("path".into(), json!(path));
        }
        if let Some(host) = v
            .get("host")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            ws.insert("headers".into(), json!({ "Host": host }));
        }
        obj.insert("ws-opts".into(), Value::Object(ws));
    }
    Some(Value::Object(obj))
}

fn parse_hysteria2(uri: &str) -> Option<Value> {
    let normalized = if let Some(rest) = strip_scheme_ci(uri, "hy2://") {
        format!("hysteria2://{rest}")
    } else {
        uri.to_string()
    };
    let url = Url::parse(&normalized).ok()?;
    let server = url.host_str().and_then(clean_host)?;
    let port = url.port().unwrap_or(443);
    let password = extract_userinfo_password(&url);
    let q = query_map(&url);
    let name = url
        .fragment()
        .map(percent_decode)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Hysteria2 {server}:{port}"));

    let mut obj = Map::new();
    obj.insert("name".into(), json!(name));
    obj.insert("type".into(), json!("hysteria2"));
    obj.insert("server".into(), json!(server));
    obj.insert("port".into(), json!(port));
    obj.insert("password".into(), json!(password));
    if let Some(sni) = q.get("sni")
        && !sni.is_empty()
    {
        obj.insert("sni".into(), json!(sni));
    }
    if is_truthy(q.get("insecure").or_else(|| q.get("allowinsecure"))) {
        obj.insert("skip-cert-verify".into(), json!(true));
    }
    if let Some(obfs) = q.get("obfs")
        && !obfs.is_empty()
    {
        obj.insert("obfs".into(), json!(obfs));
        if let Some(pw) = q.get("obfs-password") {
            obj.insert("obfs-password".into(), json!(pw));
        }
    }
    Some(Value::Object(obj))
}

fn parse_anytls(uri: &str) -> Option<Value> {
    let url = Url::parse(uri).ok()?;
    let server = url.host_str().and_then(clean_host)?;
    let port = url.port().unwrap_or(443);
    let password = extract_userinfo_password(&url);
    let q = query_map(&url);
    let name = url
        .fragment()
        .map(percent_decode)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("AnyTLS {server}:{port}"));

    let mut obj = Map::new();
    obj.insert("name".into(), json!(name));
    obj.insert("type".into(), json!("anytls"));
    obj.insert("server".into(), json!(server));
    obj.insert("port".into(), json!(port));
    obj.insert("password".into(), json!(password));
    obj.insert("udp".into(), json!(true));
    if let Some(sni) = q.get("sni")
        && !sni.is_empty()
    {
        obj.insert("sni".into(), json!(sni));
    }
    if is_truthy(q.get("insecure").or_else(|| q.get("allowinsecure"))) {
        obj.insert("skip-cert-verify".into(), json!(true));
    }
    Some(Value::Object(obj))
}

fn apply_transport_opts(obj: &mut Map<String, Value>, q: &BTreeMap<String, String>) {
    match q.get("type").map(String::as_str) {
        Some("ws") => {
            obj.insert("network".into(), json!("ws"));
            let mut ws = Map::new();
            if let Some(path) = q.get("path")
                && !path.is_empty()
            {
                ws.insert("path".into(), json!(path));
            }
            if let Some(host) = q.get("host")
                && !host.is_empty()
            {
                ws.insert("headers".into(), json!({ "Host": host }));
            }
            obj.insert("ws-opts".into(), Value::Object(ws));
        }
        Some("grpc") => {
            obj.insert("network".into(), json!("grpc"));
            if let Some(svc) = q.get("servicename")
                && !svc.is_empty()
            {
                obj.insert("grpc-opts".into(), json!({ "grpc-service-name": svc }));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_ss_trojan_vless_hysteria2_and_base64_subscriptions() {
        let ss_ui = STANDARD_NO_PAD.encode("aes-256-gcm:secret-pass");
        let vmess_json = json!({
            "v": "2",
            "ps": "SG 01",
            "add": "sg.example.com",
            "port": 443,
            "id": "11111111-1111-1111-1111-111111111111",
            "aid": 0,
            "net": "ws",
            "path": "/ws",
            "tls": "tls"
        })
        .to_string();
        let links = [
            format!("ss://{ss_ui}@hk.example.com:8388#HK%2001"),
            "trojan://pass123@jp.example.com:443?sni=jp.example.com#JP%2001".to_string(),
            "vless://22222222-2222-2222-2222-222222222222@us.example.com:443?security=reality&sni=www.apple.com&pbk=abc&sid=01&flow=xtls-rprx-vision#US%2001".to_string(),
            format!("vmess://{}", STANDARD.encode(vmess_json)),
            "hy2://pw456@de.example.com:443?sni=de.example.com#DE%2001".to_string(),
        ]
        .join("\n");

        // Plaintext URI list
        let (yaml, count) = convert_uri_subscription_to_yaml(&links).expect("plain URIs");
        assert_eq!(count, 5);
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert_eq!(parsed["proxies"][0]["name"], "HK 01");
        assert_eq!(parsed["proxies"][0]["type"], "ss");
        assert_eq!(parsed["proxies"][2]["type"], "vless");
        assert_eq!(parsed["proxies"][2]["reality-opts"]["public-key"], "abc");
        assert_eq!(parsed["proxies"][4]["type"], "hysteria2");

        // Base64-encoded subscription body
        let b64 = STANDARD.encode(&links);
        let (_, b64_count) = convert_uri_subscription_to_yaml(&b64).expect("base64 URIs");
        assert_eq!(b64_count, 5);
    }

    #[test]
    fn handles_percent_decode_amp_plus_bom_ss_port_80_ipv6_colon_passwords_and_reserved_names() {
        let ss_ui = STANDARD_NO_PAD.encode("aes-256-gcm:p+w&1");
        let vmess_v6 = json!({
            "v": "2",
            "ps": "VMess+IPv6&Test",
            "add": "[2001:db8::9]",
            "port": 443,
            "id": "11111111-1111-1111-1111-111111111111",
            "aid": 0
        })
        .to_string();
        let links = [
            format!("\u{feff}ss://{ss_ui}@ss80.example.com:80#US+01&Fast%20Node"),
            format!("ss://{ss_ui}@[2001:db8::1]:80#自动选择"),
            "trojan://user%2B1:pass%262@[2001:db8::2]:443#节点选择".to_string(),
            "hy2://huser:h%3Apass@[2001:db8::3]:8443#DIRECT".to_string(),
            "anytls://auser:apass+1@[2001:db8::4]:443#direct".to_string(),
            "vless://22222222-2222-2222-2222-222222222222@[2001:db8::5]:443#GLOBAL".to_string(),
            format!("vmess://{}", STANDARD.encode(vmess_v6)),
        ]
        .join("\n");

        let (yaml, count) = convert_uri_subscription_to_yaml(&links).expect("parse edge-case URIs");
        assert_eq!(count, 7);
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        let proxies = parsed["proxies"].as_array().unwrap();

        assert_eq!(proxies[0]["name"], "US+01&Fast Node");
        assert_eq!(proxies[0]["server"], "ss80.example.com");
        assert_eq!(proxies[0]["port"], 80);

        assert_eq!(proxies[1]["name"], "自动选择 (2)");
        assert_eq!(proxies[1]["server"], "2001:db8::1");
        assert_eq!(proxies[1]["port"], 80);

        assert_eq!(proxies[2]["name"], "节点选择 (2)");
        assert_eq!(proxies[2]["server"], "2001:db8::2");
        assert_eq!(proxies[2]["password"], "user+1:pass&2");

        assert_eq!(proxies[3]["name"], "DIRECT (2)");
        assert_eq!(proxies[3]["server"], "2001:db8::3");
        assert_eq!(proxies[3]["password"], "huser:h:pass");

        assert_eq!(proxies[4]["name"], "direct (2)");
        assert_eq!(proxies[4]["server"], "2001:db8::4");
        assert_eq!(proxies[4]["password"], "auser:apass+1");

        assert_eq!(proxies[5]["name"], "GLOBAL (2)");
        assert_eq!(proxies[5]["server"], "2001:db8::5");

        assert_eq!(proxies[6]["name"], "VMess+IPv6&Test");
        assert_eq!(proxies[6]["server"], "2001:db8::9");

        // Ensure proxy-groups have no self-reference or duplicate built-in group collision.
        let auto_members = parsed["proxy-groups"][1]["proxies"].as_array().unwrap();
        assert!(
            !auto_members
                .iter()
                .any(|v| v == "自动选择" || v == "节点选择"),
            "auto group must never contain circular references: {auto_members:?}"
        );

        // Leading BOM inside Base64 payload is also stripped cleanly.
        let b64_with_bom = STANDARD.encode(format!("\u{feff}{links}"));
        let (_, b64_count) = convert_uri_subscription_to_yaml(&format!("\u{feff}{b64_with_bom}"))
            .expect("base64 with BOM");
        assert_eq!(b64_count, 7);
    }
}
