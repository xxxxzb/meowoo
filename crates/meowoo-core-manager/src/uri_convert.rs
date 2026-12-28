//! Offline converter from node share URIs and Base64 subscription bodies into Clash/mihomo YAML.
//!
//! Supports `ss://`, `trojan://`, `vless://`, `vmess://`, `hysteria2://`, `hy2://`, and `anytls://`
//! without sending credentials to any third-party conversion server.

use std::borrow::Cow;
use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use url::Url;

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
    proxy_scheme(clean_link(input)).is_some()
}

fn clean_link(line: &str) -> &str {
    line.trim_start_matches('\u{feff}').trim()
}

fn proxy_scheme(uri: &str) -> Option<&'static str> {
    meowoo_model::PROXY_URI_SCHEMES
        .iter()
        .copied()
        .find(|scheme| {
            uri.get(..scheme.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
        })
}

/// Converts plaintext or Base64 share links to a Clash YAML profile and node count.
#[must_use]
pub fn convert_uri_subscription_to_yaml(raw: &str) -> Option<(String, usize)> {
    let (value, count) = subscription_from_uris(raw)?;
    Some((serde_saphyr::to_string(&value).ok()?, count))
}

pub(crate) fn subscription_from_uris(raw: &str) -> Option<(serde_json::Map<String, Value>, usize)> {
    let text = clean_link(raw);
    let lines = if text.contains(':') {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(decode_base64_utf8(text)?)
    };
    let mut proxies: Vec<_> = lines
        .lines()
        .map(clean_link)
        .filter_map(parse_single_uri)
        .filter(|node| !crate::config_gen::is_notice_entry(node))
        .collect();
    drop(lines);
    let count = proxies.len();
    if count == 0 {
        return None;
    }
    let mut members = Vec::with_capacity(count + 2);
    members.push("自动选择");
    let mut next_suffix = HashMap::with_capacity(count);
    for node in &mut proxies {
        let Value::String(name) = &mut node["name"] else {
            return None;
        };
        members.push(deduplicate_name(name, &mut next_suffix));
    }
    drop(next_suffix);
    members.push("DIRECT");
    let mut root = json!({
        "proxy-groups": [
            {"name": "节点选择", "type": "select", "proxies": members},
            {
                "name": "自动选择",
                "type": "url-test",
                "proxies": &members[1..=count],
                "url": "https://www.gstatic.com/generate_204",
                "interval": 300,
            }
        ],
        "rules": ["MATCH,节点选择"],
    });
    root["proxies"] = Value::Array(proxies);
    let Value::Object(profile) = root else {
        return None;
    };
    Some((profile, count))
}

fn deduplicate_name<'a>(name: &'a mut String, next: &mut HashMap<&'a str, u16>) -> &'a str {
    let trimmed = name.trim();
    let base = if trimmed.is_empty() { "Node" } else { trimmed };
    let start = next.get(base).copied().or_else(|| {
        RESERVED_PROXY_NAMES
            .iter()
            .any(|s| s.eq_ignore_ascii_case(base))
            .then_some(2)
    });
    if let Some(start) = start {
        let len = base.len();
        let Some((n, unique)) = (start..=9999)
            .map(|n| (n, format!("{base} ({n})")))
            .find(|(_, s)| !next.contains_key(s.as_str()))
        else {
            *name = format!("{base}-dup");
            return name;
        };
        *name = unique;
        next.insert(&name[..len], n + 1);
    } else if trimmed.is_empty() || trimmed.len() != name.len() {
        *name = base.to_owned();
    }
    next.insert(name, 2);
    name
}

fn decode_base64_utf8(input: &str) -> Option<String> {
    let input = if input.contains(char::is_whitespace) {
        Cow::Owned(input.split_whitespace().collect::<String>())
    } else {
        Cow::Borrowed(input)
    };
    if input.is_empty() {
        return None;
    }
    let engine = match (input.contains(['-', '_']), input.ends_with('=')) {
        (false, true) => STANDARD,
        (false, false) => STANDARD_NO_PAD,
        (true, true) => URL_SAFE,
        (true, false) => URL_SAFE_NO_PAD,
    };
    String::from_utf8(engine.decode(input.as_bytes()).ok()?).ok()
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_owned();
    }
    let mut parts = s.split('%');
    let mut out = Vec::with_capacity(s.len());
    out.extend_from_slice(parts.next().unwrap_or_default().as_bytes());
    for part in parts {
        let mut decoded = [0];
        if let Some((pair, rest)) = part.as_bytes().split_at_checked(2)
            && hex::decode_to_slice(pair, &mut decoded).is_ok()
        {
            out.push(decoded[0]);
            out.extend_from_slice(rest);
        } else {
            out.push(b'%');
            out.extend_from_slice(part.as_bytes());
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn clean_host(host: &str) -> Option<&str> {
    let host = crate::unbracketed(host.trim());
    (!host.is_empty()).then_some(host)
}

fn proxy_node(kind: &str, label: &str, server: &str, port: u16, name: Option<String>) -> Value {
    let mut node = json!({"type":kind, "server":server, "port":port});
    node["name"] = name
        .unwrap_or_else(|| format!("{label} {server}:{port}"))
        .into();
    if kind != "hysteria2" {
        node["udp"] = true.into();
    }
    node
}

fn parse_ss(rest: &str) -> Option<Value> {
    let (main, frag) = rest
        .split_once('#')
        .map_or((rest, None), |(m, f)| (m, Some(percent_decode(f))));
    let main = main.split_once('?').map_or(main, |(m, _)| m);
    let decoded;
    let (userinfo, authority) = if let Some((user, host)) = main.split_once('@') {
        decoded = decode_base64_utf8(user).unwrap_or_else(|| percent_decode(user));
        (decoded.as_str(), host)
    } else {
        decoded = decode_base64_utf8(main)?;
        decoded.rsplit_once('@')?
    };
    let (method, password) = userinfo.split_once(':')?;
    // Non-special scheme preserves explicit ports 80 and 443.
    let authority = authority.trim().trim_end_matches('/');
    let url = Url::parse(&format!("ss://{authority}")).ok()?;
    let server = clean_host(url.host_str()?)?;
    let port = url.port()?;
    let mut node = proxy_node("ss", "SS", server, port, frag);
    node["cipher"] = method.into();
    node["password"] = password.into();
    Some(node)
}

fn parse_single_uri(uri: &str) -> Option<Value> {
    let scheme = proxy_scheme(uri)?;
    let payload = &uri[scheme.len()..];
    let (kind, label) = match scheme {
        "ss://" => return parse_ss(payload),
        "vmess://" => return parse_vmess(payload),
        "trojan://" => ("trojan", "Trojan"),
        "vless://" => ("vless", "VLESS"),
        "hysteria2://" | "hy2://" => ("hysteria2", "Hysteria2"),
        "anytls://" => ("anytls", "AnyTLS"),
        _ => return None,
    };
    let url = Url::parse(uri).ok()?;
    let server = clean_host(url.host_str()?)?;
    let port = url.port().unwrap_or(443);
    let vless = kind == "vless";
    let transport = vless || kind == "trojan";
    let mut credential = percent_decode(url.username());
    if !vless && let Some(pass) = url.password() {
        credential.push(':');
        credential.push_str(&percent_decode(pass));
    }
    if transport && credential.is_empty() {
        return None;
    }
    let name = url.fragment().filter(|s| !s.is_empty()).map(percent_decode);
    let mut node = proxy_node(kind, label, server, port, name);
    node[if vless { "uuid" } else { "password" }] = credential.into();
    // Keep only fields this protocol understands. Later values replace earlier ones, even when empty.
    let (mut sni, mut alias, mut allow, mut insecure) = Default::default();
    let (mut tls, mut flow, mut pbk, mut sid) = Default::default();
    let (mut network, mut path, mut host, mut service, mut fp) = Default::default();
    let (mut obfs, mut password) = Default::default();
    for (mut key, value) in url.query_pairs() {
        if key.bytes().any(|b| b.is_ascii_uppercase()) {
            key.to_mut().make_ascii_lowercase();
        }
        let slot = match key.as_ref() {
            "sni" => &mut sni,
            "peer" if kind == "trojan" => &mut alias,
            "servername" if vless => &mut alias,
            "allowinsecure" => &mut allow,
            "insecure" => &mut insecure,
            "security" if vless => &mut tls,
            "flow" if vless => &mut flow,
            "pbk" if vless => &mut pbk,
            "sid" if vless => &mut sid,
            "fp" if transport => &mut fp,
            "type" if transport => &mut network,
            "path" if transport => &mut path,
            "host" if transport => &mut host,
            "servicename" if transport => &mut service,
            "obfs" if kind == "hysteria2" => &mut obfs,
            "obfs-password" if kind == "hysteria2" => &mut password,
            _ => continue,
        };
        *slot = Some(value);
    }
    let sni_key = if vless { "servername" } else { "sni" };
    put(&mut node, sni_key, sni.or(alias));
    let skip = if transport {
        allow.or(insecure)
    } else {
        insecure.or(allow)
    };
    if skip.is_some_and(|s| {
        s == "1" || s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("yes")
    }) {
        node["skip-cert-verify"] = true.into();
    }
    if vless {
        node["tls"] = matches!(tls.as_deref(), Some("tls" | "reality")).into();
        put(&mut node, "flow", flow);
        if tls.as_deref() == Some("reality") {
            for (key, value) in [("public-key", pbk), ("short-id", sid)] {
                if let Some(value) = value {
                    node["reality-opts"][key] = value.into();
                }
            }
        }
    }
    put(&mut node, "client-fingerprint", fp);
    match network.as_deref() {
        Some("ws") => apply_ws(&mut node, path, host),
        Some("grpc") => {
            node["network"] = "grpc".into();
            if let Some(svc) = service.filter(|s| !s.is_empty()) {
                node["grpc-opts"]["grpc-service-name"] = svc.into();
            }
        }
        _ => {}
    }
    if let Some(obfs) = obfs.filter(|s| !s.is_empty()) {
        node["obfs"] = obfs.into();
        if let Some(password) = password {
            node["obfs-password"] = password.into();
        }
    }
    Some(node)
}

fn parse_vmess(payload: &str) -> Option<Value> {
    let decoded = decode_base64_utf8(payload)?;
    let v: Value = serde_json::from_str(&decoded).ok()?;
    let string = |key: &str| v[key].as_str().filter(|s| !s.is_empty());
    let server = clean_host(v["add"].as_str()?)?;
    let number = |key: &str| v[key].as_u64().or_else(|| string(key)?.trim().parse().ok());
    let port = u16::try_from(number("port")?).ok()?;
    let name = string("ps").map(str::to_owned);
    let mut node = proxy_node("vmess", "VMess", server, port, name);
    node["uuid"] = v["id"].as_str()?.into();
    node["alterId"] = number("aid").unwrap_or_default().into();
    node["cipher"] = v["scy"].as_str().unwrap_or("auto").into();
    if string("tls") == Some("tls") {
        node["tls"] = true.into();
        put(&mut node, "servername", string("sni"));
    }
    if string("net") == Some("ws") {
        apply_ws(&mut node, string("path"), string("host"));
    }
    Some(node)
}

fn apply_ws<S: AsRef<str> + Into<String>>(node: &mut Value, path: Option<S>, host: Option<S>) {
    node["network"] = "ws".into();
    node["ws-opts"] = json!({});
    put(&mut node["ws-opts"], "path", path);
    if let Some(host) = host.filter(|s| !s.as_ref().is_empty()) {
        node["ws-opts"]["headers"]["Host"] = Value::String(host.into());
    }
}

fn put(node: &mut Value, key: &str, value: Option<impl AsRef<str> + Into<String>>) {
    if let Some(value) = value.filter(|s| !s.as_ref().is_empty()) {
        node[key] = Value::String(value.into());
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

        let (yaml, count) = convert_uri_subscription_to_yaml(&links).expect("plain URIs");
        assert_eq!(count, 5);
        let parsed: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert_eq!(parsed["proxies"][0]["name"], "HK 01");
        assert_eq!(parsed["proxies"][0]["type"], "ss");
        assert_eq!(parsed["proxies"][2]["type"], "vless");
        assert_eq!(parsed["proxies"][2]["reality-opts"]["public-key"], "abc");
        assert_eq!(parsed["proxies"][4]["type"], "hysteria2");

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

        let b64_with_bom = STANDARD.encode(format!("\u{feff}{links}"));
        let (_, b64_count) = convert_uri_subscription_to_yaml(&format!("\u{feff}{b64_with_bom}"))
            .expect("base64 with BOM");
        assert_eq!(b64_count, 7);
    }

    #[test]
    fn query_aliases_and_transport_options_stay_protocol_specific() {
        for scheme in ["trojan", "vless"] {
            assert!(parse_single_uri(&format!("{scheme}://host.test")).is_none());
            let link = format!(
                "{scheme}://user:pass@host.test?insecure=1&allowInsecure=false&SNI=&peer=ignored&servername=ignored&fp=first&FP=last&type=grpc&serviceName=svc"
            );
            let node = parse_single_uri(&link).unwrap();
            assert_eq!(node["port"], 443);
            assert!(node.get("skip-cert-verify").is_none());
            assert!(node.get("sni").is_none());
            assert!(node.get("servername").is_none());
            assert_eq!(node["client-fingerprint"], "last");
            assert_eq!(node["grpc-opts"]["grpc-service-name"], "svc");
            if scheme == "trojan" {
                assert_eq!(node["password"], "user:pass");
            } else {
                assert_eq!(node["uuid"], "user");
                assert_eq!(node["tls"], false);
            }
        }
        for scheme in ["Hy2", "HYSTERIA2", "anytls"] {
            let node = parse_single_uri(&format!("{scheme}://host.test?insecure=Yes&allowInsecure=false&type=ws&fp=ignored&obfs=salamander&obfs-password=")).unwrap();
            assert_eq!(node["password"], "");
            assert_eq!(node["skip-cert-verify"], true);
            assert!(node.get("network").is_none());
            assert!(node.get("client-fingerprint").is_none());
            if scheme == "anytls" {
                assert!(node.get("obfs").is_none());
                assert_eq!(node["udp"], true);
            } else {
                assert_eq!(node["obfs-password"], "");
                assert!(node.get("udp").is_none());
            }
        }
    }

    #[test]
    fn conversion_preserves_ws_options_and_order_of_both_groups() {
        let vmess = STANDARD.encode(r#"{"add":"host.test","port":" 80 ","id":"id","aid":"12","net":"ws","host":"cdn","path":"/a+b","ps":"same"}"#);
        let links = format!(
            "vmess://{vmess}\nvless://id@host.test?type=ws&host=cdn&path=%2Fa%2Bb&security=reality&sid=#same"
        );
        let (yaml, count) = convert_uri_subscription_to_yaml(&links).unwrap();
        let profile: Value = serde_saphyr::from_str(&yaml).unwrap();
        assert_eq!(count, 2);
        assert_eq!(profile["proxies"][0]["alterId"], 12);
        assert_eq!(profile["proxies"][1]["reality-opts"]["short-id"], "");
        for node in profile["proxies"].as_array().unwrap() {
            assert_eq!(
                node["ws-opts"],
                json!({"headers":{"Host":"cdn"},"path":"/a+b"})
            );
        }
        assert_eq!(
            profile["proxy-groups"][0]["proxies"],
            json!(["自动选择", "same", "same (2)", "DIRECT"])
        );
        assert_eq!(
            profile["proxy-groups"][1]["proxies"],
            json!(["same", "same (2)"])
        );
    }

    #[test]
    fn suffixes_skip_explicit_names_and_keep_case_sensitive_counters() {
        let mut names = [
            "A (2)", "A", "A", "A (3)", "A", "DIRECT", "direct", "DIRECT", " ", " Node ",
        ]
        .map(str::to_owned);
        let mut next = HashMap::new();
        for name in &mut names {
            deduplicate_name(name, &mut next);
        }
        assert_eq!(
            names,
            [
                "A (2)",
                "A",
                "A (3)",
                "A (3) (2)",
                "A (4)",
                "DIRECT (2)",
                "direct (2)",
                "DIRECT (3)",
                "Node",
                "Node (2)"
            ]
        );
    }

    #[test]
    fn component_decoding_preserves_literal_delimiters_and_invalid_escapes() {
        assert_eq!(percent_decode("a+%2B%26=b%3D%23"), "a++&=b=#");
        assert_eq!(percent_decode("%+1%z%%41%4%"), "%+1%z%A%4%");
        assert_eq!(percent_decode("%E8%8A%82点%FF%猫"), "节点�%猫");
        for engine in [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD] {
            for text in ["\u{ffff}", "节?/", "节点>>", "node"] {
                let encoded = engine.encode(text);
                let (start, end) = encoded.split_at(2);
                assert_eq!(
                    decode_base64_utf8(&format!(" {start} \n{end} ")).as_deref(),
                    Some(text)
                );
            }
        }
        assert!(decode_base64_utf8("YWJj-/+/").is_none());
    }

    #[test]
    fn query_decoding_keeps_last_case_insensitive_value_and_empty_aliases() {
        let uri = "vless://id@host.test?SNI=first&%73ni=&servername=other&type=ws&path=A+B&%50ATH=%2F%2B&HOST=one&host=two";
        let node = parse_single_uri(uri).unwrap();
        assert!(node.get("servername").is_none());
        assert_eq!(
            node["ws-opts"],
            json!({"path":"/+","headers":{"Host":"two"}})
        );
        assert_eq!(
            parse_single_uri("ss://YWVzOnB3@host.test:80#").unwrap()["name"],
            ""
        );
        assert_eq!(
            parse_single_uri("hy2://host.test#").unwrap()["name"],
            "Hysteria2 host.test:443"
        );
    }

    #[test]
    fn unused_query_fields_do_not_change_credentials_or_duplicate_precedence() {
        use std::fmt::Write as _;
        let mut noisy = String::from("vless://id@host.test?sni=old&type=grpc&fp=foo&sid=first");
        for i in 0..4096 {
            write!(noisy, "&unused{i}=%2B%20").unwrap();
        }
        noisy.push_str("&%53NI=&servername=old&%46P=&type=ws&path=%2F%E8%8A%82&HOST=a%2Bb&security=reality&pbk=&sid=");
        let node = parse_single_uri(&noisy).unwrap();
        assert_eq!(
            node,
            json!({
                "type":"vless", "server":"host.test", "port":443, "uuid":"id",
                "name":"VLESS host.test:443", "udp":true, "network":"ws", "tls":true,
                "ws-opts":{"path":"/节", "headers":{"Host":"a+b"}},
                "reality-opts":{"public-key":"", "short-id":""}
            })
        );
        let hy = parse_single_uri(
            "hy2://u@h?obfs=foo&obfs-password=%2B&OBFS=&insecure=&allowinsecure=1",
        )
        .unwrap();
        for key in ["obfs", "obfs-password", "skip-cert-verify"] {
            assert!(hy.get(key).is_none());
        }
    }
}
