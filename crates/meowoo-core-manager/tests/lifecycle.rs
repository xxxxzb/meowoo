//! Integration test covering config generation -> `-t` check -> spawn -> health check -> stop.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[cfg(unix)]
mod lifecycle_tests {
    use std::net::{TcpListener, UdpSocket};
    use std::path::PathBuf;
    use std::time::Duration;

    use meowoo_core_client::{ControlEndpoint, CoreClient};
    use meowoo_core_manager::paths::{AppDirs, atomic_write_private};
    use meowoo_core_manager::process::{
        ManagedCore, ensure_secret_file, health_check, validate_config, validate_version,
    };
    use meowoo_core_manager::{CoreStore, build_runtime_config};
    use meowoo_model::{AppSettings, OutboundMode, Port};

    fn free_port() -> Port {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        Port::try_new(l.local_addr().unwrap().port()).unwrap()
    }

    fn reserve_dns_port() -> (Port, (TcpListener, UdpSocket)) {
        for _ in 0..32 {
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = tcp.local_addr().unwrap();
            match UdpSocket::bind(addr) {
                Ok(udp) => return (Port::try_new(addr.port()).unwrap(), (tcp, udp)),
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => continue,
                Err(err) => panic!("cannot reserve UDP DNS listener: {err}"),
            }
        }
        panic!("no loopback port available for both TCP and UDP DNS");
    }

    async fn meow_test_output(
        binary: &std::path::Path,
        home: &std::path::Path,
        config: &std::path::Path,
    ) -> String {
        let out = tokio::process::Command::new(binary)
            .arg("-t")
            .arg("-d")
            .arg(home)
            .arg("-f")
            .arg(config)
            .output()
            .await
            .expect("spawn meow -t");
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success(),
            "meow -t failed with status {:?}:\n{combined}",
            out.status.code()
        );
        combined
    }

    #[tokio::test]
    async fn generated_config_validates_spawns_and_health_checks_real_meow() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping lifecycle test: no meow binary installed");
            return;
        };

        let ver = validate_version(&binary).await.unwrap();
        assert!(ver.major == 0 && ver.minor >= 30);

        let mixed_port = free_port();
        let settings = AppSettings {
            mixed_port,
            ..AppSettings::default()
        };
        let yaml = build_runtime_config(&settings, OutboundMode::Rule, false, None).unwrap();
        atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();

        validate_config(&binary, &dirs.home_dir, &dirs.config_yaml)
            .await
            .unwrap();

        let secret = ensure_secret_file(&dirs).unwrap();
        assert!(!secret.is_empty());

        let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
        assert!(core.pid().is_some());
        assert!(dirs.pid_file.exists());

        let client = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret),
        );
        let live_ver = health_check(&client, mixed_port.get(), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(live_ver.contains("0.30"));

        core.stop_gracefully().await;
        assert!(!dirs.control_sock.exists());
        assert!(!dirs.pid_file.exists());
    }

    #[tokio::test]
    async fn generated_tun_config_passes_real_meow_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping tun config validation test: no meow binary installed");
            return;
        };

        let settings = AppSettings {
            mixed_port: free_port(),
            ..AppSettings::default()
        };
        let tun_yaml = build_runtime_config(&settings, OutboundMode::Rule, true, None).unwrap();
        atomic_write_private(&dirs.config_yaml, tun_yaml.as_bytes()).unwrap();

        validate_config(&binary, &dirs.home_dir, &dirs.config_yaml)
            .await
            .expect("generated TUN config must pass real `meow -t` validation");
    }

    #[tokio::test]
    async fn subscription_dns_and_hosts_preserve_and_override_pass_real_meow() {
        use meowoo_model::DnsConfigStrategy;

        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping subscription DNS/hosts lifecycle test: no meow binary installed");
            return;
        };

        let (dns_port, dns_reservation) = reserve_dns_port();
        let sub_yaml = format!(
            r#"
hosts:
  edge-alias.example.test: edge-origin.example.test
  static.example.test: 198.51.100.10
dns:
  enable: true
  ipv6: true
  use-hosts: true
  listen: 127.0.0.1:{dns_port}
  enhanced-mode: fake-ip
  fake-ip-range: 198.18.0.1/16
  fake-ip-filter:
    - "*.lan"
    - "*.local"
    - "services.example.test"
  default-nameserver:
    - 223.5.5.5
    - 119.29.29.29
  proxy-server-nameserver:
    - udp://127.0.0.1:{dns_port}
  nameserver:
    - https://223.5.5.5/dns-query
  respect-rules: true
  nftset:
    cn: inet#table#set
proxies:
  - name: "流量：10.5G / 100G"
    type: direct
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - "流量：10.5G / 100G"
      - DIRECT
rules:
  - MATCH,节点选择
"#
        );

        let mixed_port = free_port();
        let sub_settings = AppSettings {
            mixed_port,
            dns_strategy: DnsConfigStrategy::Subscription,
            ipv6: false,
            ..AppSettings::default()
        };
        let preserved_yaml =
            build_runtime_config(&sub_settings, OutboundMode::Rule, false, Some(&sub_yaml))
                .unwrap();
        let parsed: serde_json::Value = serde_saphyr::from_str(&preserved_yaml).unwrap();
        assert_eq!(parsed["ipv6"], false);
        assert!(parsed["dns"].get("ipv6").is_none());
        assert!(parsed["dns"].get("respect-rules").is_none());
        assert_eq!(parsed["dns"]["use-hosts"], true);
        assert_eq!(parsed["dns"]["listen"], format!("127.0.0.1:{dns_port}"));
        assert!(parsed["dns"].get("nftset").is_none());
        assert_eq!(
            parsed["hosts"]["edge-alias.example.test"],
            "edge-origin.example.test"
        );

        atomic_write_private(&dirs.config_yaml, preserved_yaml.as_bytes()).unwrap();
        let sub_check_log = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;
        assert!(
            !sub_check_log.contains("unknown keys in dns"),
            "unexpected unknown DNS key warning:\n{sub_check_log}"
        );

        let secret = ensure_secret_file(&dirs).unwrap();
        drop(dns_reservation);
        let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
        let client = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret.clone()),
        );
        health_check(&client, mixed_port.get(), Duration::from_secs(5))
            .await
            .expect("real meow should run cleanly with preserved subscription DNS & hosts");
        let live_cfg = client.configs().await.unwrap();
        assert!(!live_cfg.ipv6);
        core.stop_gracefully().await;

        let override_mixed_port = free_port();
        let override_settings = AppSettings {
            mixed_port: override_mixed_port,
            dns_strategy: DnsConfigStrategy::Override,
            ipv6: true,
            ..AppSettings::default()
        };
        let override_yaml = build_runtime_config(
            &override_settings,
            OutboundMode::Rule,
            false,
            Some(&sub_yaml),
        )
        .unwrap();
        let override_parsed: serde_json::Value = serde_saphyr::from_str(&override_yaml).unwrap();
        assert_eq!(override_parsed["ipv6"], true);
        assert!(override_parsed["dns"].get("ipv6").is_none());
        assert!(override_parsed.get("hosts").is_none());
        assert!(override_parsed["dns"].get("listen").is_none());
        atomic_write_private(&dirs.config_yaml, override_yaml.as_bytes()).unwrap();
        let override_check_log = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;
        assert!(
            !override_check_log.contains("unknown keys in dns"),
            "unexpected unknown DNS key warning in override config:\n{override_check_log}"
        );

        let mut core_v6 = ManagedCore::spawn(&binary, &dirs).unwrap();
        let client_v6 = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret),
        );
        health_check(
            &client_v6,
            override_mixed_port.get(),
            Duration::from_secs(5),
        )
        .await
        .expect("real meow should run cleanly with override DNS and ipv6=true");
        let live_cfg_v6 = client_v6.configs().await.unwrap();
        assert!(live_cfg_v6.ipv6);
        core_v6.stop_gracefully().await;
    }

    #[tokio::test]
    async fn empty_nameserver_and_tun_disabled_dns_fall_back_and_resolve_on_real_meow() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping empty-nameserver lifecycle test: no meow binary installed");
            return;
        };

        let secret = ensure_secret_file(&dirs).unwrap();
        for (label, sub_yaml) in [
            (
                "empty nameserver",
                "dns:\n  enable: true\n  nameserver: []\nproxies: []\nrules:\n  - MATCH,DIRECT\n",
            ),
            (
                "omitted nameserver",
                "dns:\n  enable: true\n  enhanced-mode: fake-ip\nproxies: []\nrules:\n  - MATCH,DIRECT\n",
            ),
        ] {
            let mixed_port = free_port();
            let settings = AppSettings {
                mixed_port,
                ..AppSettings::default()
            };
            let yaml =
                build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_yaml)).unwrap();
            atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
            let check_log = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;
            assert!(!check_log.contains("unknown keys in dns"), "{label}");

            let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
            let client = CoreClient::new(
                ControlEndpoint::Unix(dirs.control_sock.clone()),
                Some(secret.clone()),
            );
            health_check(&client, mixed_port.get(), Duration::from_secs(5))
                .await
                .unwrap();
            let ans = client.dns_query("example.com").await.unwrap();
            assert!(
                ans.answer.is_some(),
                "{label}: expected DNS answer instead of blackhole, got {ans:?}"
            );
            core.stop_gracefully().await;
        }

        // Under TUN, `dns: { enable: false }` without nameservers must also fall back and pass `-t`.
        let tun_settings = AppSettings {
            mixed_port: free_port(),
            ..AppSettings::default()
        };
        let tun_yaml = build_runtime_config(
            &tun_settings,
            OutboundMode::Rule,
            true,
            Some("dns:\n  enable: false\nproxies: []\nrules:\n  - MATCH,DIRECT\n"),
        )
        .unwrap();
        let tun_parsed: serde_json::Value = serde_saphyr::from_str(&tun_yaml).unwrap();
        assert_eq!(tun_parsed["dns"]["enable"], true);
        assert_eq!(
            tun_parsed["dns"]["nameserver"],
            serde_json::json!(["https://223.5.5.5/dns-query"])
        );
        atomic_write_private(&dirs.config_yaml, tun_yaml.as_bytes()).unwrap();
        let tun_log = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;
        assert!(!tun_log.contains("unknown keys in dns"));
    }

    #[tokio::test]
    async fn unsafe_dns_listen_and_torture_hosts_fixture_pass_real_meow() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping unsafe dns.listen/hosts lifecycle test: no meow binary installed");
            return;
        };

        let secret = ensure_secret_file(&dirs).unwrap();

        // 1. Unprivileged wildcard/localhost listens rewrite to loopback and actually answer
        //    loopback DNS queries on the rewritten port while `proxy-server-nameserver` works.
        for raw_listen_prefix in ["0.0.0.0", "localhost"] {
            let (dns_port, dns_reservation) = reserve_dns_port();
            let mixed_port = free_port();
            let sub = format!(
                r#"
hosts:
  loop.example.test: 198.51.100.77
dns:
  enable: true
  use-hosts: true
  listen: {raw_listen_prefix}:{dns_port}
  proxy-server-nameserver:
    - udp://127.0.0.1:{dns_port}
  nameserver:
    - https://223.5.5.5/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#
            );
            let settings = AppSettings {
                mixed_port,
                ..AppSettings::default()
            };
            let yaml =
                build_runtime_config(&settings, OutboundMode::Rule, false, Some(&sub)).unwrap();
            let parsed: serde_json::Value = serde_saphyr::from_str(&yaml).unwrap();
            assert_eq!(parsed["dns"]["listen"], format!("127.0.0.1:{dns_port}"));

            atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
            let check_log = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;
            assert!(!check_log.contains("unknown keys in dns"));

            drop(dns_reservation);
            let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
            let client = CoreClient::new(
                ControlEndpoint::Unix(dirs.control_sock.clone()),
                Some(secret.clone()),
            );
            health_check(&client, mixed_port.get(), Duration::from_secs(5))
                .await
                .unwrap();

            let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let query_pkt: &[u8] = &[
                0x12, 0x34, // ID
                0x01, 0x00, // RD=1
                0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 1 question
                4, b'l', b'o', b'o', b'p', 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 4, b't',
                b'e', b's', b't', 0, // loop.example.test
                0x00, 0x01, 0x00, 0x01, // QTYPE=A, QCLASS=IN
            ];
            udp.send_to(query_pkt, format!("127.0.0.1:{dns_port}"))
                .await
                .unwrap();
            let mut resp = [0u8; 512];
            let (n, _) = tokio::time::timeout(Duration::from_secs(3), udp.recv_from(&mut resp))
                .await
                .expect("rewritten loopback dns.listen must answer UDP DNS queries")
                .unwrap();
            assert!(n >= 12);
            assert_eq!(&resp[0..2], &[0x12, 0x34]);
            assert!(
                resp[..n].windows(4).any(|w| w == [198, 51, 100, 77]),
                "expected 198.51.100.77 A record in UDP DNS response"
            );

            let ans = client.dns_query("example.com").await.unwrap();
            assert!(ans.answer.is_some());
            core.stop_gracefully().await;
        }

        // 2. Privileged listens (`0.0.0.0:53`, `127.0.0.1:53`) are stripped and dangling loopback
        //    `proxy-server-nameserver` entries are pruned so `meow` runs and proxies cleanly.
        let echo_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        let echo_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut s, _)) = echo_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                    let _ = s.flush().await;
                });
            }
        });

        for priv_listen in ["0.0.0.0:53", "127.0.0.1:53"] {
            let mixed_port = free_port();
            let sub = format!(
                r#"
hosts:
  local-echo.example.test: 127.0.0.1
dns:
  enable: true
  use-hosts: true
  listen: {priv_listen}
  proxy-server-nameserver:
    - udp://127.0.0.1:53
  nameserver:
    - https://223.5.5.5/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#
            );
            let settings = AppSettings {
                mixed_port,
                ..AppSettings::default()
            };
            let yaml =
                build_runtime_config(&settings, OutboundMode::Rule, false, Some(&sub)).unwrap();
            let parsed: serde_json::Value = serde_saphyr::from_str(&yaml).unwrap();
            assert!(parsed["dns"].get("listen").is_none());
            assert!(parsed["dns"].get("proxy-server-nameserver").is_none());

            atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
            let check_log = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;
            assert!(!check_log.contains("unknown keys in dns"));

            let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
            let client = CoreClient::new(
                ControlEndpoint::Unix(dirs.control_sock.clone()),
                Some(secret.clone()),
            );
            health_check(&client, mixed_port.get(), Duration::from_secs(5))
                .await
                .unwrap();
            let ans = client.dns_query("example.com").await.unwrap();
            assert!(ans.answer.is_some());

            {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", mixed_port.get()))
                    .await
                    .unwrap();
                let req = format!(
                    "GET http://local-echo.example.test:{echo_port}/ping HTTP/1.1\r\nHost: local-echo.example.test:{echo_port}\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut body = Vec::new();
                tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut body))
                    .await
                    .expect("HTTP proxy request must complete cleanly")
                    .unwrap();
                let text = String::from_utf8_lossy(&body);
                assert!(
                    text.starts_with("HTTP/1.1 200") && text.ends_with("ok"),
                    "unexpected proxy HTTP response: {text}"
                );
            }
            core.stop_gracefully().await;
        }
        echo_task.abort();

        // 3. Torture Clash `hosts` fixture: incompatible Clash entries are sanitized away while
        //    valid IPs, dotted domain aliases, and IP arrays pass real `meow -t` cleanly.
        let torture_hosts_sub = r#"
hosts:
  bad-localhost.example.test: localhost
  bad-system.example.test: system
  bad-dhcp.example.test: dhcp://en0
  bad-comma.example.test: 1.1.1.1,8.8.8.8
  bad-cidr.example.test: 192.168.1.0/24
  bad-bracket.example.test: "[::1]"
  mixed-array.example.test:
    - 198.51.100.1
    - target.example.test
    - "2001:db8::1"
  valid-ip.example.test: 198.51.100.10
  valid-alias.example.test: target.example.test
  valid-fqdn.example.test: target.example.test.
  "*.lan": 127.0.0.1
  "+.corp.example.test": "::1"
  valid-ip-array.example.test:
    - 198.51.100.20
    - "2001:db8::20"
dns:
  enable: true
  use-hosts: true
  nameserver:
    - https://223.5.5.5/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let settings = AppSettings {
            mixed_port: free_port(),
            ..AppSettings::default()
        };
        let torture_yaml = build_runtime_config(
            &settings,
            OutboundMode::Rule,
            false,
            Some(torture_hosts_sub),
        )
        .unwrap();
        let torture_parsed: serde_json::Value = serde_saphyr::from_str(&torture_yaml).unwrap();
        let hosts = torture_parsed["hosts"].as_object().unwrap();
        assert!(!hosts.contains_key("bad-localhost.example.test"));
        assert!(!hosts.contains_key("bad-system.example.test"));
        assert!(!hosts.contains_key("bad-dhcp.example.test"));
        assert!(!hosts.contains_key("bad-comma.example.test"));
        assert!(!hosts.contains_key("bad-cidr.example.test"));
        assert!(!hosts.contains_key("bad-bracket.example.test"));
        assert_eq!(
            hosts["mixed-array.example.test"],
            serde_json::json!(["198.51.100.1", "2001:db8::1"])
        );
        assert_eq!(hosts["valid-ip.example.test"], "198.51.100.10");
        assert_eq!(hosts["valid-alias.example.test"], "target.example.test");
        assert_eq!(hosts["valid-fqdn.example.test"], "target.example.test.");
        assert_eq!(hosts["*.lan"], "127.0.0.1");
        assert_eq!(hosts["+.corp.example.test"], "::1");
        assert_eq!(
            hosts["valid-ip-array.example.test"],
            serde_json::json!(["198.51.100.20", "2001:db8::20"])
        );

        atomic_write_private(&dirs.config_yaml, torture_yaml.as_bytes()).unwrap();
        let torture_log = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;
        assert!(!torture_log.contains("unknown keys in dns"));
        assert!(!torture_log.contains("WARN"));
    }

    #[tokio::test]
    async fn rule_overlay_config_validates_spawns_and_replays_disabled_on_real_meow() {
        use meowoo_core_manager::{extract_base_rules, resolve_runtime_rules};
        use meowoo_model::{RulePlacement, RuleRef};

        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping rule overlay lifecycle test: no meow binary installed");
            return;
        };

        let sub_yaml = r#"
proxies: []
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - DIRECT
rules:
  - DOMAIN-SUFFIX,alpha.test,DIRECT
  - IP-CIDR,10.0.0.0/8,DIRECT,no-resolve
  - MATCH,节点选择
"#;
        let base_rules = extract_base_rules(Some(sub_yaml)).unwrap();
        let mixed_port = free_port();
        let mut settings = AppSettings {
            mixed_port,
            active_subscription_id: Some("sub-overlay".into()),
            ..AppSettings::default()
        };
        {
            let ov = settings.active_rule_overlay_mut();
            ov.record_append("DOMAIN-SUFFIX,pinned.test,节点选择");
            ov.record_move(
                RuleRef::new("DOMAIN-SUFFIX,pinned.test,节点选择", 0),
                RulePlacement::Top,
                &base_rules,
            );
            ov.set_disabled(RuleRef::new("DOMAIN-SUFFIX,pinned.test,节点选择", 0), true);
            ov.set_disabled(
                RuleRef::new("IP-CIDR,10.0.0.0/8,DIRECT,no-resolve", 0),
                true,
            );
        }

        let yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_yaml)).unwrap();
        atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
        validate_config(&binary, &dirs.home_dir, &dirs.config_yaml)
            .await
            .expect("rule overlay config must pass real `meow -t`");

        let secret = ensure_secret_file(&dirs).unwrap();
        let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
        let client = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret),
        );
        health_check(&client, mixed_port.get(), Duration::from_secs(5))
            .await
            .unwrap();

        let live_before = client.rules().await.unwrap();
        let resolved =
            resolve_runtime_rules(Some(sub_yaml), settings.active_rule_overlay()).unwrap();
        let disabled_indices: Vec<(usize, bool)> = resolved
            .live_disabled_indices(&live_before.rules)
            .into_iter()
            .map(|idx| (idx, true))
            .collect();
        assert_eq!(disabled_indices, vec![(0, true), (2, true)]);
        client.set_rules_disabled(&disabled_indices).await.unwrap();

        let live_after = client.rules().await.unwrap();
        let summary: Vec<(&str, &str, bool)> = live_after
            .rules
            .iter()
            .map(|r| (r.payload.as_str(), r.proxy.as_str(), r.extra.disabled))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("pinned.test", "节点选择", true),
                ("alpha.test", "DIRECT", false),
                ("10.0.0.0/8", "DIRECT", true),
                ("", "节点选择", false),
            ]
        );

        core.stop_gracefully().await;
    }

    /// Builds a minimal valid MaxMind DB v2 `Country.mmdb` (~222 bytes) so GEOIP lifecycle tests
    /// load deterministically offline instead of downloading ~7.6 MiB from the public internet.
    fn minimal_test_country_mmdb() -> Vec<u8> {
        fn encode_uint(v: u64, typ: u8) -> Vec<u8> {
            let bytes = if v == 0 {
                Vec::new()
            } else {
                let raw = v.to_be_bytes();
                let first = raw.iter().position(|&b| b != 0).unwrap_or(raw.len());
                raw[first..].to_vec()
            };
            let mut out = Vec::with_capacity(bytes.len() + 2);
            if typ < 8 {
                out.push((typ << 5) | (bytes.len() as u8));
            } else {
                out.push(bytes.len() as u8);
                out.push(typ - 7);
            }
            out.extend_from_slice(&bytes);
            out
        }

        fn encode_str(s: &str) -> Vec<u8> {
            let b = s.as_bytes();
            assert!(b.len() < 29);
            let mut out = Vec::with_capacity(b.len() + 1);
            out.push((2 << 5) | (b.len() as u8));
            out.extend_from_slice(b);
            out
        }

        fn encode_array(items: &[Vec<u8>]) -> Vec<u8> {
            assert!(items.len() < 29);
            let mut out = vec![items.len() as u8, 11 - 7];
            for item in items {
                out.extend_from_slice(item);
            }
            out
        }

        fn encode_map(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
            assert!(entries.len() < 29);
            let mut out = vec![(7 << 5) | (entries.len() as u8)];
            for (k, v) in entries {
                out.extend_from_slice(&encode_str(k));
                out.extend_from_slice(v);
            }
            out
        }

        let mut buf = Vec::with_capacity(256);
        // 1 node (24-bit records): both left & right point to node_count (1) => "not found".
        buf.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x01]);
        buf.extend_from_slice(&[0u8; 16]); // MaxMind DB data-section separator
        buf.extend_from_slice(&encode_map(&[]));
        buf.extend_from_slice(b"\xab\xcd\xefMaxMind.com");
        buf.extend_from_slice(&encode_map(&[
            ("binary_format_major_version", encode_uint(2, 5)),
            ("binary_format_minor_version", encode_uint(0, 5)),
            ("build_epoch", encode_uint(1_700_000_000, 9)),
            ("database_type", encode_str("GeoLite2-Country")),
            ("description", encode_map(&[("en", encode_str("test"))])),
            ("ip_version", encode_uint(6, 5)),
            ("languages", encode_array(&[encode_str("en")])),
            ("node_count", encode_uint(1, 6)),
            ("record_size", encode_uint(24, 5)),
        ]));
        buf
    }

    #[tokio::test]
    async fn aligns_and_replays_disabled_ipcidr6_geoip_mixed_case_and_logic_rules_with_skipped_line_on_real_meow()
     {
        use meowoo_core_manager::resolve_runtime_rules;
        use meowoo_model::RuleRef;

        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping real meow alignment lifecycle test: no meow binary installed");
            return;
        };

        // Includes `FINAL,节点选择` which `meow` warns and skips, forcing subsequence alignment.
        let sub_yaml = r#"
proxies: []
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - DIRECT
rules:
  - FINAL,节点选择
  - IP-CIDR6,2001:0db8:0000::1/32,DIRECT,no-resolve
  - GEOIP,cn,DIRECT
  - DOMAIN-SUFFIX,Sub.Example.COM,DIRECT
  - AND,((DOMAIN-SUFFIX,Google.COM),(DST-PORT,443)),DIRECT
  - OR,((DOMAIN,A.Test),(NOT,((DOMAIN,B.Test)))),DIRECT
  - NOT,((GEOIP,cn)),DIRECT
  - MATCH,节点选择
"#;
        let mixed_port = free_port();
        let mut settings = AppSettings {
            mixed_port,
            active_subscription_id: Some("sub-align".into()),
            ..AppSettings::default()
        };
        let to_disable = [
            "IP-CIDR6,2001:0db8:0000::1/32,DIRECT,no-resolve",
            "GEOIP,cn,DIRECT",
            "DOMAIN-SUFFIX,Sub.Example.COM,DIRECT",
            "AND,((DOMAIN-SUFFIX,Google.COM),(DST-PORT,443)),DIRECT",
            "OR,((DOMAIN,A.Test),(NOT,((DOMAIN,B.Test)))),DIRECT",
            "NOT,((GEOIP,cn)),DIRECT",
        ];
        {
            let ov = settings.active_rule_overlay_mut();
            for rule in to_disable {
                ov.set_disabled(RuleRef::new(rule, 0), true);
            }
        }

        let mmdb_bytes = minimal_test_country_mmdb();
        let mmdb_path = dirs.home_dir.join("Country.mmdb");
        atomic_write_private(&mmdb_path, &mmdb_bytes).unwrap();

        let yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(sub_yaml)).unwrap();
        atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
        validate_config(&binary, &dirs.home_dir, &dirs.config_yaml)
            .await
            .unwrap();

        let secret = ensure_secret_file(&dirs).unwrap();
        let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
        let client = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret),
        );
        health_check(&client, mixed_port.get(), Duration::from_secs(5))
            .await
            .unwrap();

        let live_before = client.rules().await.unwrap();
        assert_eq!(
            live_before.rules.len(),
            7,
            "meow drops FINAL and loads the 7 valid rules"
        );

        let resolved =
            resolve_runtime_rules(Some(sub_yaml), settings.active_rule_overlay()).unwrap();
        assert_eq!(resolved.entries.len(), 8);

        let disabled_indices: Vec<(usize, bool)> = resolved
            .live_disabled_indices(&live_before.rules)
            .into_iter()
            .map(|idx| (idx, true))
            .collect();
        assert_eq!(
            disabled_indices,
            vec![
                (0, true),
                (1, true),
                (2, true),
                (3, true),
                (4, true),
                (5, true)
            ]
        );
        client.set_rules_disabled(&disabled_indices).await.unwrap();

        let live_after = client.rules().await.unwrap();
        let flags: Vec<bool> = live_after.rules.iter().map(|r| r.extra.disabled).collect();
        assert_eq!(flags, vec![true, true, true, true, true, true, false]);

        core.stop_gracefully().await;
        assert_eq!(
            std::fs::read(&mmdb_path).unwrap(),
            mmdb_bytes,
            "GEOIP lifecycle test must use the local synthetic Country.mmdb offline without downloading"
        );
    }

    #[test]
    fn bundled_binary_resolution_prefers_current_pointer_over_bundled() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let bundled = tmp.path().join("bundled-meow");
        std::fs::write(&bundled, b"bundled").unwrap();
        let store = CoreStore::new(dirs.clone(), Some(bundled.clone()));
        assert_eq!(store.resolve_binary().unwrap(), bundled);

        let v_dir = dirs.cores_dir.join("0.30.1");
        std::fs::create_dir_all(&v_dir).unwrap();
        let upgraded: PathBuf = v_dir.join("meow");
        std::fs::write(&upgraded, b"upgraded").unwrap();
        store.commit_version("0.30.1", "abc").unwrap();
        assert_eq!(store.resolve_binary().unwrap(), upgraded);
    }

    #[tokio::test]
    async fn non_localhost_loopback_dns_listen_cold_starts_cleanly_on_real_meow() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();

        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping non-localhost loopback dns.listen test: no meow binary installed");
            return;
        };

        let secret = ensure_secret_file(&dirs).unwrap();

        // Case A: 127.0.0.53:1053 + dangling proxy-server-nameserver must be stripped/pruned so
        // real `meow` cold-starts cleanly on macOS (no `os error 49`) and resolves DNS.
        let mixed_port_a = free_port();
        let sub_53 = r#"
hosts:
  local-check.example.test: 198.51.100.88
dns:
  enable: true
  use-hosts: true
  listen: 127.0.0.53:1053
  proxy-server-nameserver:
    - udp://127.0.0.53:1053
  nameserver:
    - https://223.5.5.5/dns-query
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let settings_a = AppSettings {
            mixed_port: mixed_port_a,
            ..AppSettings::default()
        };
        let yaml_a =
            build_runtime_config(&settings_a, OutboundMode::Rule, false, Some(sub_53)).unwrap();
        let parsed_a: serde_json::Value = serde_saphyr::from_str(&yaml_a).unwrap();
        assert!(parsed_a["dns"].get("listen").is_none());
        assert!(parsed_a["dns"].get("proxy-server-nameserver").is_none());

        atomic_write_private(&dirs.config_yaml, yaml_a.as_bytes()).unwrap();
        let check_log_a = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;
        assert!(!check_log_a.contains("unknown keys in dns"));

        let mut core_a = ManagedCore::spawn(&binary, &dirs).unwrap();
        let client_a = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret.clone()),
        );
        health_check(&client_a, mixed_port_a.get(), Duration::from_secs(5))
            .await
            .expect("meow cold-start must succeed after stripping 127.0.0.53:1053");
        let host_ans = client_a
            .dns_query("local-check.example.test")
            .await
            .unwrap();
        assert!(
            host_ans
                .answer
                .as_deref()
                .is_some_and(|a| a.contains("198.51.100.88")),
            "expected hosts record 198.51.100.88, got {host_ans:?}"
        );
        let live_ans = client_a.dns_query("example.com").await.unwrap();
        assert!(live_ans.answer.is_some());
        core_a.stop_gracefully().await;

        // Case B: 127.0.0.2:7874 where pruning empties `nameserver` falls back to built-in
        // domestic-first DNS and cold-starts cleanly on real `meow`.
        let mixed_port_b = free_port();
        let sub_2 = r#"
dns:
  enable: true
  listen: 127.0.0.2:7874
  proxy-server-nameserver:
    - udp://127.0.0.2:7874
  nameserver:
    - udp://127.0.0.2:7874
proxies: []
rules:
  - MATCH,DIRECT
"#;
        let settings_b = AppSettings {
            mixed_port: mixed_port_b,
            ..AppSettings::default()
        };
        let yaml_b =
            build_runtime_config(&settings_b, OutboundMode::Rule, false, Some(sub_2)).unwrap();
        let parsed_b: serde_json::Value = serde_saphyr::from_str(&yaml_b).unwrap();
        assert!(parsed_b["dns"].get("listen").is_none());
        assert!(parsed_b["dns"].get("proxy-server-nameserver").is_none());
        assert_eq!(
            parsed_b["dns"]["nameserver"],
            serde_json::json!([meowoo_model::DEFAULT_DNS_UPSTREAM])
        );

        atomic_write_private(&dirs.config_yaml, yaml_b.as_bytes()).unwrap();
        let _ = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;

        let mut core_b = ManagedCore::spawn(&binary, &dirs).unwrap();
        let client_b = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret),
        );
        health_check(&client_b, mixed_port_b.get(), Duration::from_secs(5))
            .await
            .expect("meow cold-start must succeed after fallback from 127.0.0.2:7874");
        let ans_b = client_b.dns_query("example.com").await.unwrap();
        assert!(ans_b.answer.is_some());
        core_b.stop_gracefully().await;
    }

    #[tokio::test]
    async fn live_meow_honors_system_hosts_overrides_direct_rules_and_overlay_alignment() {
        use meowoo_core_manager::{
            build_runtime_config_with_system_hosts, resolve_runtime_rules_with_system_hosts,
        };
        use meowoo_model::{RuleRef, parse_system_hosts};

        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().to_path_buf());
        dirs.ensure_layout().unwrap();
        let store = CoreStore::new(dirs.clone(), None);
        let Ok(binary) = store.resolve_binary() else {
            eprintln!("skipping live system-hosts lifecycle test: no meow binary installed");
            return;
        };
        let secret = ensure_secret_file(&dirs).unwrap();
        let mixed_port = free_port();

        let sub_yaml = r#"
dns:
  enable: true
  use-hosts: false
  use-system-hosts: false
  nameserver:
    - https://223.5.5.5/dns-query
hosts:
  "api.dev.test": 198.51.100.99
  "*.wild.test": 198.51.100.88
proxies: []
rules:
  - DOMAIN-SUFFIX,example.test,节点选择
  - MATCH,节点选择
"#;
        let system_hosts = parse_system_hosts(
            "\
127.0.0.1 localhost
0.0.0.0 ads.blackhole.test
198.51.100.11 api.dev.test
198.51.100.22 app.wild.test
198.51.100.33 custom.dev.test
",
        );

        let mut settings = AppSettings {
            mixed_port,
            ..AppSettings::default()
        };
        settings
            .active_rule_overlay_mut()
            .set_disabled(RuleRef::new("DOMAIN-SUFFIX,example.test,节点选择", 0), true);

        let yaml = build_runtime_config_with_system_hosts(
            &settings,
            OutboundMode::Rule,
            false,
            Some(sub_yaml),
            &system_hosts,
        )
        .unwrap();
        atomic_write_private(&dirs.config_yaml, yaml.as_bytes()).unwrap();
        let _ = meow_test_output(&binary, &dirs.home_dir, &dirs.config_yaml).await;

        let mut core = ManagedCore::spawn(&binary, &dirs).unwrap();
        let client = CoreClient::new(
            ControlEndpoint::Unix(dirs.control_sock.clone()),
            Some(secret),
        );
        health_check(&client, mixed_port.get(), Duration::from_secs(5))
            .await
            .expect("meow must start with system hosts overrides and use-system-hosts");

        let api_ans = client.dns_query("api.dev.test").await.unwrap();
        assert!(
            api_ans
                .answer
                .as_deref()
                .is_some_and(|a| a.contains("198.51.100.11")),
            "expected /etc/hosts override 198.51.100.11 for api.dev.test, got {api_ans:?}"
        );
        let wild_ans = client.dns_query("app.wild.test").await.unwrap();
        assert!(
            wild_ans
                .answer
                .as_deref()
                .is_some_and(|a| a.contains("198.51.100.22")),
            "expected /etc/hosts wildcard override 198.51.100.22 for app.wild.test, got {wild_ans:?}"
        );

        let live_rules = client.rules().await.unwrap();
        assert_eq!(live_rules.rules.len(), 5);
        assert_eq!(live_rules.rules[0].payload, "api.dev.test");
        assert_eq!(live_rules.rules[0].proxy, "DIRECT");
        assert_eq!(live_rules.rules[1].payload, "app.wild.test");
        assert_eq!(live_rules.rules[2].payload, "custom.dev.test");
        assert_eq!(live_rules.rules[3].payload, "example.test");

        let resolved = resolve_runtime_rules_with_system_hosts(
            Some(sub_yaml),
            settings.active_rule_overlay(),
            &system_hosts,
        )
        .unwrap();
        assert_eq!(resolved.live_disabled_indices(&live_rules.rules), vec![3]);

        core.stop_gracefully().await;
    }
}
