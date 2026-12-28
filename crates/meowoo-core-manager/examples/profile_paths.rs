//! Measure an import through candidate rendering, plus the independent validation passes.
use meowoo_core_manager::{ConfigGenError, config_gen};
use meowoo_helper_proto::{
    parse_yaml_no_duplicate_keys, validate_proxy_entry, verify_and_canonicalize_privileged_config,
};
use meowoo_model::{AppSettings, OutboundMode, SystemHostsSnapshot};
use serde_json::json;
use std::{fmt::Debug, hint::black_box, time::Instant};

fn candidate(
    input: &str,
    settings: &AppSettings,
    hosts: &SystemHostsSnapshot,
) -> Result<(String, usize, String), ConfigGenError> {
    let (mut profile, count) = config_gen::Profile::parse(input)?;
    let config = profile.render_candidate(settings, OutboundMode::Rule, None, hosts, false)?;
    Ok((profile.into_yaml(), count, config))
}

fn run<T: Debug>(name: &str, n: u32, f: impl Fn() -> T) {
    let requested = std::env::args().nth(1).unwrap_or_default();
    if requested == "--dump" {
        println!("{name} {:?}", f());
        return;
    }
    if !requested.is_empty() && requested != name {
        return;
    }
    for _ in 0..3 {
        black_box(f());
    }
    let start = Instant::now();
    for _ in 0..n {
        black_box(f());
    }
    println!("{name} {}", start.elapsed().as_nanos() / u128::from(n));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let requested = std::env::args().nth(1).unwrap_or_default();
    let all = requested.is_empty() || requested == "--dump";
    if let Some(path) = std::env::args_os().nth(2) {
        let yaml = std::fs::read_to_string(path)?;
        match requested.as_str() {
            "strict" | "duplicate" => {
                let parsed = parse_yaml_no_duplicate_keys(&yaml);
                assert_eq!(parsed.is_err(), requested == "duplicate");
                drop(parsed);
                run(&requested, 20, || {
                    parse_yaml_no_duplicate_keys(black_box(&yaml))
                });
            }
            "helper" => {
                verify_and_canonicalize_privileged_config(&yaml)?;
                run(&requested, 16, || {
                    verify_and_canonicalize_privileged_config(black_box(&yaml))
                });
            }
            _ => return Err("a fixture can be specified for strict, duplicate or helper".into()),
        }
        return Ok(());
    }
    let settings = AppSettings::default();
    let hosts = SystemHostsSnapshot::default();
    let parse = |s: &str| candidate(s, &settings, &hosts);
    if all || requested == "links" {
        let links = (0..512)
            .map(|i| {
                format!(
                    "vless://id@server{i}.example.org:443?security=tls&type=ws&host=cdn.example.org&path=%2Fws#Node%20{i}\n"
                )
            })
            .collect::<String>();
        run("links", 16, || parse(black_box(&links)));
        if !all {
            return Ok(());
        }
    }
    let nodes: Vec<_> = (0..512)
        .map(|i| {
            json!({
                "type":"vless","server":format!("edge{i}.example.org"),"port":443,
                "name":format!("P{i}"),"tls":true,"network":"ws",
                "ws-opts":{"path":"/ws","headers":{"Host":"cdn.example.org"}}
            })
        })
        .collect();
    run("nodes512", 180, || {
        black_box(&nodes)
            .iter()
            .enumerate()
            .try_for_each(|(i, node)| validate_proxy_entry(node, i))
    });
    if requested == "nodes512" {
        return Ok(());
    }
    let mut providers = json!({});
    for i in 0..128 {
        providers[format!("feed{i}")] = json!({
            "type":"http","url":format!("https://example.org/sub/{i}"),
            "path":format!("providers/p{i}.yaml"),"interval":3600,
            "health-check":{"enable":true,"url":"https://check.example.org/204","interval":600}
        });
    }
    let full = serde_saphyr::to_string(
        &json!({"proxies":nodes,"proxy-providers":providers,"rules":["MATCH,DIRECT"],"mixed-port":7890}),
    )?;
    drop(providers);
    drop(nodes);
    if matches!(requested.as_str(), "--strict-input" | "--duplicate-input") {
        print!("{full}");
        if requested == "--duplicate-input" {
            print!("\nmixed-port: 8081");
        }
        return Ok(());
    }
    run("profile", 16, || parse(black_box(&full)));
    run("strict", 20, || {
        parse_yaml_no_duplicate_keys(black_box(&full))
    });
    if all || requested == "duplicate" {
        let repeated = format!("{full}\nmixed-port: 8081");
        assert!(parse_yaml_no_duplicate_keys(&repeated).is_err());
        run("duplicate", 20, || {
            parse_yaml_no_duplicate_keys(black_box(&repeated))
        });
    }
    if all || matches!(requested.as_str(), "helper" | "--helper-input") {
        let output = config_gen::build_runtime_config_with_overlay_and_system_hosts(
            &settings,
            OutboundMode::Rule,
            false,
            Some(&full),
            None,
            &hosts,
        )?;
        if requested == "--helper-input" {
            print!("{output}");
            return Ok(());
        }
        drop(full);
        run("helper", 16, || {
            verify_and_canonicalize_privileged_config(black_box(&output))
        });
    }
    Ok(())
}
