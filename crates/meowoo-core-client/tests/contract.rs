//! Contract integration tests against the real `meow` core binary over Unix domain socket.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[cfg(unix)]
mod unix_contract {
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::time::Duration;

    use meowoo_core_client::{ControlEndpoint, CoreClient};
    use meowoo_model::{LogLevel, OutboundMode};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::process::{Child, Command};
    use tokio::sync::mpsc;

    fn find_meow_binary() -> Option<PathBuf> {
        let env_override = std::env::var_os("MEOWOO_CORE_BINARY")
            .filter(|v| !v.to_string_lossy().trim().is_empty())
            .or_else(|| {
                std::env::var_os("MEOW_CORE_BINARY")
                    .filter(|v| !v.to_string_lossy().trim().is_empty())
            });
        if let Some(p) = env_override {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let pb = dir.join("meow");
                if pb.is_file() {
                    return Some(pb);
                }
            }
        }
        for candidate in [
            "/opt/homebrew/bin/meow",
            "/usr/local/bin/meow",
            "/usr/bin/meow",
        ] {
            let pb = PathBuf::from(candidate);
            if pb.is_file() {
                return Some(pb);
            }
        }
        None
    }

    fn free_loopback_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.start_kill();
        }
    }

    async fn wait_for_socket(path: &Path, client: &CoreClient) {
        for _ in 0..50 {
            if path.exists() && client.version().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("meow core did not come up on {}", path.display());
    }

    #[tokio::test]
    async fn real_meow_core_unix_socket_rest_and_websocket_contract() {
        let Some(binary) = find_meow_binary() else {
            eprintln!("skipping contract test: no meow binary installed");
            return;
        };

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let sock = tmp.path().join("controller.sock");
        let secret_file = tmp.path().join("secret");
        let secret = "contract-test-secret-0123456789";
        std::fs::write(&secret_file, secret).unwrap();

        let mixed_port = free_loopback_port();
        let config_path = tmp.path().join("config.yaml");
        let yaml = format!(
            r#"mixed-port: {mixed_port}
mode: rule
log-level: info
allow-lan: false
ipv6: false
dns:
  enable: true
  enhanced-mode: fake-ip
  fake-ip-range: 198.18.0.1/16
  nameserver:
    - 1.1.1.1
hosts:
  contract.test: 203.0.113.42
proxies: []
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - DIRECT
  - name: Auto - Best
    type: select
    proxies:
      - DIRECT
rules:
  - DOMAIN,example.com,DIRECT
  - MATCH,节点选择
"#
        );
        std::fs::write(&config_path, &yaml).unwrap();

        let test_out = Command::new(&binary)
            .arg("-t")
            .arg("-d")
            .arg(&home)
            .arg("-f")
            .arg(&config_path)
            .output()
            .await
            .unwrap();
        assert!(
            test_out.status.success(),
            "meow -t failed: {}",
            String::from_utf8_lossy(&test_out.stderr)
        );

        let child = Command::new(&binary)
            .arg("-d")
            .arg(&home)
            .arg("-f")
            .arg(&config_path)
            .arg("--ext-ctl-unix")
            .arg(&sock)
            .arg("--secret-file")
            .arg(&secret_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _guard = ChildGuard(child);

        let client = CoreClient::new(ControlEndpoint::Unix(sock.clone()), Some(secret.into()));
        wait_for_socket(&sock, &client).await;

        // Unauthorized client must be rejected (401)
        let unauth = CoreClient::new(ControlEndpoint::Unix(sock.clone()), Some("wrong".into()));
        assert!(unauth.version().await.is_err());

        let version = client.version().await.unwrap();
        assert!(version.meta);
        assert!(version.version.contains("0.30"));

        let proxies = client.proxies().await.unwrap();
        assert!(proxies.proxies.contains_key("节点选择"));
        client.select_proxy("节点选择", "DIRECT").await.unwrap();
        client.select_proxy("Auto - Best", "DIRECT").await.unwrap();

        let rules = client.rules().await.unwrap();
        assert_eq!(rules.rules.len(), 2);
        client.set_rule_disabled(0, true).await.unwrap();
        let rules_after = client.rules().await.unwrap();
        assert!(rules_after.rules[0].extra.disabled);

        client
            .append_rule("DOMAIN,test.invalid,DIRECT")
            .await
            .unwrap();
        let rules_appended = client.rules().await.unwrap();
        assert_eq!(rules_appended.rules.len(), 3);
        client.reorder_rule(2, 0).await.unwrap();

        let _providers = client.rule_providers().await.unwrap();
        let _stats = client.statistics().await.unwrap();
        let cfg = client.configs().await.unwrap();
        assert_eq!(cfg.mixed_port, mixed_port);
        assert_eq!(OutboundMode::parse_lenient(&cfg.mode), OutboundMode::Rule);

        client.set_mode(OutboundMode::Global).await.unwrap();
        let cfg2 = client.configs().await.unwrap();
        assert_eq!(
            OutboundMode::parse_lenient(&cfg2.mode),
            OutboundMode::Global
        );
        client.set_mode(OutboundMode::Rule).await.unwrap();

        let dns_ans = client.dns_query("contract.test").await.unwrap();
        assert_eq!(dns_ans.name, "contract.test");
        assert_eq!(dns_ans.answer.as_deref(), Some("203.0.113.42"));
        assert!(!dns_ans.is_fake_ip);
        let _dns_list = client.dns_results(None, 32).await.unwrap();
        client.flush_dns_cache().await.unwrap();
        client.flush_fakeip_cache().await.unwrap();

        let (caps, dns_stats) = client.probe_capabilities().await;
        assert!(caps.statistics);
        assert!(caps.dns_results);
        assert!(caps.rules_disable);
        assert!(!caps.dns_cache_stats);
        assert!(dns_stats.is_none());

        let (traffic_tx, mut traffic_rx) = mpsc::channel(8);
        let _h_traffic = client.spawn_traffic_stream(traffic_tx);
        let sample = tokio::time::timeout(Duration::from_secs(5), traffic_rx.recv())
            .await
            .expect("traffic frame timeout")
            .expect("traffic channel closed");
        let _ = (sample.up, sample.down);

        let (mem_tx, mut mem_rx) = mpsc::channel(8);
        let _h_mem = client.spawn_memory_stream(mem_tx);
        let _mem = tokio::time::timeout(Duration::from_secs(5), mem_rx.recv())
            .await
            .expect("memory frame timeout")
            .expect("memory channel closed");

        let (conn_tx, mut conn_rx) = mpsc::channel(8);
        let _h_conn = client.spawn_connections_stream(250, conn_tx);
        let _conns = tokio::time::timeout(Duration::from_secs(5), conn_rx.recv())
            .await
            .expect("connections frame timeout")
            .expect("connections channel closed");

        let (log_tx, mut log_rx) = mpsc::channel(16);
        let _h_log = client.spawn_logs_stream(LogLevel::Info, log_tx);
        // Trigger a log line via mode switch
        tokio::time::sleep(Duration::from_millis(150)).await;
        client.set_mode(OutboundMode::Direct).await.unwrap();
        let _log = tokio::time::timeout(Duration::from_secs(5), log_rx.recv())
            .await
            .expect("log frame timeout")
            .expect("log channel closed");
    }

    #[tokio::test]
    async fn real_meow_core_active_domain_connection_appears_in_connections_rest_and_ws() {
        let Some(binary) = find_meow_binary() else {
            eprintln!("skipping active connection contract test: no meow binary installed");
            return;
        };

        // Local loopback sink that keeps the proxied TCP connection alive until test teardown.
        let sink_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink_port = sink_listener.local_addr().unwrap().port();
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let sink_task = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    res = sink_listener.accept() => {
                        if let Ok((mut stream, _)) = res {
                            let mut buf = [0u8; 64];
                            let _ = tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buf)).await;
                            held.push(stream);
                        }
                    }
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let sock = tmp.path().join("controller.sock");
        let secret_file = tmp.path().join("secret");
        let secret = "active-conn-contract-secret-0123456789";
        std::fs::write(&secret_file, secret).unwrap();

        let mixed_port = free_loopback_port();
        let target_host = "active-conn.example.test";
        let config_path = tmp.path().join("config.yaml");
        let yaml = format!(
            r#"mixed-port: {mixed_port}
mode: rule
log-level: info
allow-lan: false
ipv6: false
hosts:
  {target_host}: 127.0.0.1
proxies: []
proxy-groups:
  - name: 节点选择
    type: select
    proxies:
      - DIRECT
rules:
  - DOMAIN,{target_host},DIRECT
  - MATCH,节点选择
"#
        );
        std::fs::write(&config_path, &yaml).unwrap();

        let child = Command::new(&binary)
            .arg("-d")
            .arg(&home)
            .arg("-f")
            .arg(&config_path)
            .arg("--ext-ctl-unix")
            .arg(&sock)
            .arg("--secret-file")
            .arg(&secret_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _guard = ChildGuard(child);

        let client = CoreClient::new(ControlEndpoint::Unix(sock.clone()), Some(secret.into()));
        wait_for_socket(&sock, &client).await;

        let (conn_tx, mut conn_rx) = mpsc::channel(16);
        let _h_conn = client.spawn_connections_stream(100, conn_tx);

        let mut proxy_conn = TcpStream::connect(("127.0.0.1", mixed_port)).await.unwrap();
        let connect_req = format!(
            "CONNECT {target_host}:{sink_port} HTTP/1.1\r\nHost: {target_host}:{sink_port}\r\n\r\n"
        );
        proxy_conn.write_all(connect_req.as_bytes()).await.unwrap();

        let mut resp_buf = Vec::new();
        let mut chunk = [0u8; 256];
        tokio::time::timeout(Duration::from_secs(5), async {
            while !resp_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = proxy_conn.read(&mut chunk).await.unwrap();
                assert!(n > 0, "proxy closed before completing CONNECT response");
                resp_buf.extend_from_slice(&chunk[..n]);
            }
        })
        .await
        .expect("CONNECT response timeout");
        let resp_str = String::from_utf8_lossy(&resp_buf);
        assert!(
            resp_str.contains(" 200 "),
            "expected HTTP 200 CONNECT tunnel, got: {resp_str}"
        );
        proxy_conn.write_all(b"ping").await.unwrap();

        // 1. REST `/connections` must parse the live entry (including meow-rs `"destinationIP": null`).
        let rest_snap = client
            .connections()
            .await
            .expect("REST /connections should deserialize active domain entry");
        let rest_entry = rest_snap
            .connections
            .iter()
            .find(|c| c.metadata.host == target_host)
            .unwrap_or_else(|| {
                panic!(
                    "expected REST /connections to contain {target_host}, got {:?}",
                    rest_snap.connections
                )
            });
        assert_eq!(rest_entry.metadata.destination_port, sink_port);
        assert!(
            rest_entry
                .chains
                .iter()
                .any(|c| c.eq_ignore_ascii_case("DIRECT")),
            "expected DIRECT in chains, got {:?}",
            rest_entry.chains
        );
        assert!(
            rest_entry.rule.eq_ignore_ascii_case("DOMAIN"),
            "expected DOMAIN rule, got {:?} (payload {:?})",
            rest_entry.rule,
            rest_entry.rule_payload
        );
        assert_eq!(rest_entry.rule_payload, target_host);

        // 2. WebSocket `/connections?interval=100` stream must deliver the same active entry.
        let ws_entry = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(snap) = conn_rx.recv().await {
                if let Some(found) = snap
                    .connections
                    .into_iter()
                    .find(|c| c.metadata.host == target_host)
                {
                    return found;
                }
            }
            panic!("connections WebSocket stream closed before delivering active entry");
        })
        .await
        .expect("timed out waiting for active domain connection over /connections WebSocket");

        assert_eq!(ws_entry.metadata.host, target_host);
        assert!(
            ws_entry
                .chains
                .iter()
                .any(|c| c.eq_ignore_ascii_case("DIRECT")),
            "expected DIRECT in WS chains, got {:?}",
            ws_entry.chains
        );
        assert!(
            ws_entry.rule.eq_ignore_ascii_case("DOMAIN"),
            "expected DOMAIN rule in WS frame, got {:?}",
            ws_entry.rule
        );
        assert_eq!(ws_entry.rule_payload, target_host);

        drop(proxy_conn);
        let _ = stop_tx.send(());
        let _ = sink_task.await;
    }
}
