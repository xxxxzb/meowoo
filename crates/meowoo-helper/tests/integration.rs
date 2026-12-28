//! Isolated real-process integration tests for `meowoo-helper`.
//!
//! Spawns the real compiled `meowoo-helper` binary with temporary `--socket`, `--root`, `--core`,
//! and `--allow-uid` arguments — never touching `/Library/LaunchDaemons` or `/var/run/meowoo-helper.sock`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[cfg(unix)]
mod unix_integration {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use meowoo_core_client::{ControlEndpoint, CoreClient};
    use meowoo_core_manager::paths::AppDirs;
    use meowoo_core_manager::{CoreStore, build_runtime_config, compute_sha256_hex};
    use meowoo_helper_proto::{HelperRequest, HelperResponse, PROTOCOL_VERSION};
    use meowoo_model::{AppSettings, OutboundMode, Port};
    use meowoo_platform::helper::{HelperClient, HelperClientError, current_effective_uid};
    use serde_json::Value;

    const HELPER_BIN: &str = env!("CARGO_BIN_EXE_meowoo-helper");

    struct HelperProcessGuard {
        child: Child,
        socket_path: PathBuf,
    }

    impl HelperProcessGuard {
        fn spawn(
            socket_path: PathBuf,
            root_dir: &Path,
            core_bin: Option<&Path>,
            allow_uid: u32,
        ) -> Self {
            let mut cmd = Command::new(HELPER_BIN);
            cmd.arg("--socket")
                .arg(&socket_path)
                .arg("--root")
                .arg(root_dir)
                .arg("--allow-uid")
                .arg(allow_uid.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Some(core) = core_bin {
                cmd.arg("--core").arg(core);
            }
            let child = cmd.spawn().expect("spawn real meowoo-helper binary");
            Self { child, socket_path }
        }

        async fn wait_socket_ready(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if self.socket_path.exists() {
                    return;
                }
                if let Ok(Some(status)) = self.child.try_wait() {
                    panic!("meowoo-helper exited early with status {status}");
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!(
                "timed out waiting for meowoo-helper socket {}",
                self.socket_path.display()
            );
        }

        fn send_sigterm(&self) {
            let pid = self.child.id();
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &pid.to_string()])
                .status();
        }

        fn wait_exit_within(&mut self, timeout: Duration) -> std::process::ExitStatus {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if let Ok(Some(status)) = self.child.try_wait() {
                    return status;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = self.child.kill();
            panic!("meowoo-helper did not exit gracefully within {timeout:?}");
        }
    }

    impl Drop for HelperProcessGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = fs::remove_file(&self.socket_path);
        }
    }

    fn pick_free_port() -> Port {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        Port::try_new(port).expect("port >= 1024")
    }

    fn write_stub_core_wrapper(dir: &Path, marker_file: &Path) -> PathBuf {
        write_stub_core_wrapper_with_versions(dir, marker_file, "Meow Meta 0.30.0", "0.30.0")
    }

    fn write_stub_core_wrapper_with_versions(
        dir: &Path,
        marker_file: &Path,
        cli_version_line: &str,
        api_version: &str,
    ) -> PathBuf {
        let current_exe = std::env::current_exe().expect("current test exe");
        let wrapper = dir.join("stub-meow");
        let script = format!(
            "#!/bin/sh\n\
if [ \"$1\" = \"-v\" ]; then\n\
  echo '{cli_version_line}'\n\
  exit 0\n\
fi\n\
export MEOWOO_STUB_CORE_MODE=1\n\
export MEOWOO_STUB_MARKER='{}'\n\
export MEOWOO_STUB_API_VERSION='{api_version}'\n\
i=0\n\
for a in \"$@\"; do\n\
  eval \"export MEOWOO_STUB_ARG_$i=\\$a\"\n\
  i=$((i + 1))\n\
done\n\
export MEOWOO_STUB_ARGC=\"$i\"\n\
exec '{}' --exact unix_integration::stub_core_entrypoint --nocapture\n",
            marker_file.display(),
            current_exe.display()
        );
        fs::write(&wrapper, script).expect("write stub wrapper");
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod stub");
        wrapper
    }

    /// Dual-purpose test function: returns immediately during normal `cargo test`, and acts as an
    /// isolated HTTP-over-Unix-socket fake `meow` core when spawned via `write_stub_core_wrapper`.
    #[test]
    fn stub_core_entrypoint() {
        if std::env::var_os("MEOWOO_STUB_CORE_MODE").is_none() {
            return;
        }
        let argc: usize = std::env::var("MEOWOO_STUB_ARGC")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let mut args = Vec::with_capacity(argc);
        for i in 0..argc {
            if let Ok(v) = std::env::var(format!("MEOWOO_STUB_ARG_{i}")) {
                args.push(v);
            }
        }
        assert!(
            args.iter().any(|arg| arg == "--no-external-plugins"),
            "both configuration validation and core startup must disable external plugins"
        );
        let mut is_test = false;
        let mut config_path: Option<PathBuf> = None;
        let mut ctl_sock: Option<PathBuf> = None;
        let mut idx = 0;
        while idx < args.len() {
            match args[idx].as_str() {
                "-t" => {
                    is_test = true;
                    idx += 1;
                }
                "-f" => {
                    config_path = args.get(idx + 1).map(PathBuf::from);
                    idx += 2;
                }
                "--ext-ctl-unix" => {
                    ctl_sock = args.get(idx + 1).map(PathBuf::from);
                    idx += 2;
                }
                "-d" | "--secret-file" => {
                    idx += 2;
                }
                _ => {
                    idx += 1;
                }
            }
        }

        let cfg_file = config_path.expect("stub core requires -f <config>");
        let raw_yaml = fs::read_to_string(&cfg_file).expect("read config yaml");
        let parsed: Value = match serde_saphyr::from_str(&raw_yaml) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("invalid yaml: {e}");
                std::process::exit(1);
            }
        };
        if is_test {
            std::process::exit(0);
        }

        let mixed_port = parsed["mixed-port"].as_u64().unwrap_or(0) as u16;
        let initial_tun = parsed
            .get("tun")
            .and_then(|t| t.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sock_path = ctl_sock.expect("stub core requires --ext-ctl-unix");
        let marker_file =
            PathBuf::from(std::env::var("MEOWOO_STUB_MARKER").expect("MEOWOO_STUB_MARKER env"));
        let api_version =
            std::env::var("MEOWOO_STUB_API_VERSION").unwrap_or_else(|_| "0.30.0".to_string());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("stub tokio runtime");
        rt.block_on(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let _tcp = if mixed_port > 0 {
                Some(
                    tokio::net::TcpListener::bind(("127.0.0.1", mixed_port))
                        .await
                        .expect("bind stub mixed-port"),
                )
            } else {
                None
            };
            let _ = fs::remove_file(&sock_path);
            let unix = tokio::net::UnixListener::bind(&sock_path).expect("bind stub control sock");
            let tun_enabled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(initial_tun));
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install sigterm handler");

            loop {
                tokio::select! {
                    _ = sigterm.recv() => {
                        let _ = fs::write(&marker_file, b"sigterm_graceful");
                        let _ = fs::remove_file(&sock_path);
                        break;
                    }
                    accepted = unix.accept() => {
                        let Ok((mut stream, _)) = accepted else {
                            continue;
                        };
                        let tun_flag = std::sync::Arc::clone(&tun_enabled);
                        let api_version = api_version.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 64 * 1024];
                            let Ok(n) = stream.read(&mut buf).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let (status, body) = if first_line.starts_with("GET /version ") {
                                (
                                    "200 OK",
                                    format!(r#"{{"version":"{api_version}","meta":true}}"#),
                                )
                            } else if first_line.starts_with("GET /configs ") {
                                let tun_on = tun_flag.load(std::sync::atomic::Ordering::Acquire);
                                (
                                    "200 OK",
                                    format!(
                                        r#"{{"mode":"rule","log-level":"info","mixed-port":{mixed_port},"tun-enable":{tun_on}}}"#
                                    ),
                                )
                            } else if first_line.starts_with("PUT /configs") {
                                if let Some((_, raw_body)) = req.split_once("\r\n\r\n")
                                    && let Ok(json_body) = serde_json::from_str::<Value>(raw_body)
                                    && let Some(b64) = json_body["payload"].as_str()
                                {
                                    let decoded = decode_base64_for_stub(b64);
                                    if let Ok(yaml_str) = String::from_utf8(decoded)
                                        && let Ok(doc) = serde_saphyr::from_str::<Value>(&yaml_str)
                                    {
                                        let next_tun = doc
                                            .get("tun")
                                            .and_then(|t| t.get("enable"))
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                        tun_flag.store(next_tun, std::sync::atomic::Ordering::Release);
                                    }
                                }
                                ("204 No Content", String::new())
                            } else {
                                ("404 Not Found", r#"{"message":"not found"}"#.to_string())
                            };
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            let _ = stream.flush().await;
                        });
                    }
                }
            }
        });
        std::process::exit(0);
    }

    fn decode_base64_for_stub(input: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut acc: u32 = 0;
        let mut bits: u8 = 0;
        for b in input.bytes() {
            let val = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => continue,
            };
            acc = (acc << 6) | u32::from(val);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push(((acc >> bits) & 0xFF) as u8);
            }
        }
        out
    }

    #[tokio::test]
    async fn real_helper_rejects_unauthorized_peer_uid() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let my_uid = current_effective_uid().expect("current uid");
        if my_uid == 0 {
            return;
        }
        let other_uid = my_uid.saturating_add(1);
        let sock = tmp.path().join("helper-unauth.sock");
        let mut guard =
            HelperProcessGuard::spawn(sock.clone(), &tmp.path().join("root"), None, other_uid);
        guard.wait_socket_ready().await;

        let mut delayed = tokio::net::UnixStream::connect(&sock).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), delayed.readable())
            .await
            .unwrap()
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut delayed, b"{}\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut delayed, &mut response)
            .await
            .unwrap();
        assert!(matches!(
            meowoo_helper_proto::decode_response(&response).unwrap(),
            HelperResponse::Error { code, .. } if code == "unauthorized"
        ));
        let client = HelperClient::new(sock).with_expected_peer_uid(my_uid);
        let err = client
            .ping()
            .await
            .expect_err("unauthorized UID must be rejected");
        assert!(
            matches!(err, HelperClientError::Remote { ref code, .. } if code == "unauthorized"),
            "expected unauthorized error, got {err:?}"
        );

        let api_sock = tmp.path().join("root/run/api.sock");
        assert!(api_sock.exists(), "api.sock should exist for UID test");
        let api_resp = send_raw_unix_http(
            &api_sock,
            "GET /version HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(
            api_resp.starts_with("HTTP/1.1 403 "),
            "unauthorized peer UID must also be rejected on api.sock, got: {api_resp}"
        );

        guard.send_sigterm();
        let status = guard.wait_exit_within(Duration::from_secs(5));
        assert!(status.success());
    }

    async fn send_raw_unix_http(sock: &Path, raw_req: &str) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = tokio::net::UnixStream::connect(sock)
            .await
            .expect("connect unix http socket");
        stream
            .write_all(raw_req.as_bytes())
            .await
            .expect("write raw http req");
        stream.flush().await.expect("flush raw http req");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read http resp");
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[tokio::test]
    async fn real_helper_enforces_security_boundaries_version_mismatch_hot_tun_reload_and_sigterm()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let helper_root = tmp.path().join("helper-root");
        let my_uid = current_effective_uid().expect("current uid");

        let marker = tmp.path().join("sigterm.marker");
        let stub_core = write_stub_core_wrapper(tmp.path(), &marker);
        let sock = tmp.path().join("helper.sock");
        let mut guard =
            HelperProcessGuard::spawn(sock.clone(), &helper_root, Some(&stub_core), my_uid);
        guard.wait_socket_ready().await;

        if my_uid != 0 {
            let strict_root_client = HelperClient::new(sock.clone());
            let peer_err = strict_root_client
                .ping()
                .await
                .expect_err("default HelperClient::new must reject non-root peer UID");
            assert!(matches!(peer_err, HelperClientError::UntrustedPeer { .. }));
        }

        let client = HelperClient::new(sock.clone()).with_expected_peer_uid(my_uid);

        // Ping & Status succeed when authorized and advertise ONLY the allowlisting API proxy socket
        let status = client.ping().await.expect("ping");
        assert_eq!(status.protocol_version, PROTOCOL_VERSION);
        assert!(!status.core_running);
        assert!(!status.tun_enabled);
        let helper_api_sock = PathBuf::from(
            status
                .control_socket_path
                .clone()
                .expect("helper must advertise allowlisting api.sock"),
        );
        assert_eq!(
            helper_api_sock,
            helper_root.join("run/api.sock"),
            "control_socket_path must point to helper-owned run/api.sock"
        );
        assert!(
            helper_api_sock.exists(),
            "helper allowlisting api.sock must be bound on daemon startup"
        );
        // Before any core is running, API proxy returns 503 for allowlisted routes and 403 for forbidden ones.
        let pre_forbidden = send_raw_unix_http(
            &helper_api_sock,
            "PUT /configs?force=true HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}",
        )
        .await;
        assert!(
            pre_forbidden.starts_with("HTTP/1.1 403 "),
            "PUT /configs must always be rejected with 403, got: {pre_forbidden}"
        );
        let pre_unavail = send_raw_unix_http(
            &helper_api_sock,
            "GET /configs HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(
            pre_unavail.starts_with("HTTP/1.1 503 "),
            "allowlisted GET /configs must return 503 while core is stopped, got: {pre_unavail}"
        );

        let mismatch = client
            .send_with_version(PROTOCOL_VERSION + 1, HelperRequest::Ping)
            .await
            .expect("version mismatch response");
        assert_eq!(
            mismatch,
            HelperResponse::VersionMismatch {
                installed: PROTOCOL_VERSION,
                expected: PROTOCOL_VERSION + 1,
            }
        );

        // Low version, symlink archive, AND caller-crafted trojan archive with self-computed SHA-256
        // must all be rejected WITHOUT ever unpacking or executing the payload.
        let low_ver_err = client
            .install_core_archive(
                "0.29.0".into(),
                Path::new("/nonexistent.tar.gz"),
                "00".into(),
                None,
            )
            .await
            .expect_err("low version rejected");
        assert!(
            matches!(low_ver_err, HelperClientError::Remote { ref code, .. } if code == "version_floor")
        );

        let real_archive = tmp.path().join("real.tar.gz");
        fs::write(&real_archive, b"archive").expect("write real archive");
        let sym_archive = tmp.path().join("sym.tar.gz");
        std::os::unix::fs::symlink(&real_archive, &sym_archive).expect("symlink archive");
        let sym_err = client
            .install_core_archive(
                "0.30.0".into(),
                &sym_archive,
                compute_sha256_hex(b"archive"),
                None,
            )
            .await
            .expect_err("symlink archive rejected without lstat oracle");
        assert!(
            matches!(sym_err, HelperClientError::Remote { ref code, .. } if code == "untrusted_archive_origin"),
            "expected untrusted_archive_origin (no root lstat oracle), got {sym_err:?}"
        );

        let pwn_stage = tmp.path().join("pwn-stage");
        fs::create_dir_all(&pwn_stage).expect("pwn stage");
        let pwn_marker = tmp.path().join("pwn-executed.marker");
        let pwn_bin = pwn_stage.join("meow");
        fs::write(
            &pwn_bin,
            format!(
                "#!/bin/sh\necho pwned > '{}'\necho 'Meow Meta 0.30.9'\n",
                pwn_marker.display()
            ),
        )
        .expect("write trojan script");
        fs::set_permissions(&pwn_bin, fs::Permissions::from_mode(0o755)).expect("chmod trojan");
        let pwn_archive = tmp.path().join("pwn.tar.gz");
        let tar_status = Command::new("/usr/bin/tar")
            .args([
                "-czf",
                &pwn_archive.to_string_lossy(),
                "-C",
                &pwn_stage.to_string_lossy(),
                "meow",
            ])
            .status()
            .expect("pack pwn.tar.gz");
        assert!(tar_status.success());
        let pwn_bytes = fs::read(&pwn_archive).expect("read pwn archive");
        let pwn_err = client
            .install_core_archive(
                "0.30.9".into(),
                &pwn_archive,
                compute_sha256_hex(&pwn_bytes),
                None,
            )
            .await
            .expect_err("caller-crafted archive must fail closed");
        assert!(
            matches!(pwn_err, HelperClientError::Remote { ref code, .. } if code == "untrusted_archive_origin"),
            "expected untrusted_archive_origin, got {pwn_err:?}"
        );
        assert!(
            !pwn_marker.exists(),
            "helper MUST NEVER execute an unverified caller archive payload"
        );

        // Illegal configs rejected (strict top-level allowlist blocks geodata/geox-url/listeners/
        // external-controller/subscriptions/tls, plus public LAN, privileged ports, dns.listen/nftset,
        // external SIP003 plugins, and unsafe provider names/paths/allow-external-plugin).
        let geodata_target = tmp.path().join("geodata-pwn.plist");
        let bad_geodata = format!(
            "mixed-port: 7890\ngeodata:\n  mmdb-path: '{}'\n  url:\n    mmdb: http://127.0.0.1:9/payload\n",
            geodata_target.display()
        );
        let bad_geosite = format!(
            "mixed-port: 7890\ngeodata:\n  geosite-path: '{}'\n",
            geodata_target.display()
        );
        let bad_asn = format!(
            "mixed-port: 7890\ngeodata:\n  asn-path: '{}'\n",
            geodata_target.display()
        );
        for bad_cfg in [
            "allow-lan: true\nlan-allowed-ips:\n  - 0.0.0.0/0\n",
            "listeners:\n  - name: evil\n    type: mixed\n    port: 9999\n",
            "external-controller: 0.0.0.0:9090\n",
            "mixed-port: 80\n",
            "dns:\n  enable: true\n  listen: 0.0.0.0:53\n",
            "dns:\n  enable: true\n  listen: 127.0.0.1:53\n",
            "dns:\n  enable: true\n  nftset: {}\n",
            "dns:\n  enable: true\n  ipv6: \"false\"\n",
            "hosts:\n  \"bad host\": 127.0.0.1\n",
            "hosts:\n  a.test: []\n",
            "proxy-providers:\n  evil:\n    type: file\n    path: /etc/passwd\n",
            "proxy-providers:\n  ../escape:\n    type: http\n    url: https://example.com\n",
            "proxy-providers:\n  ext:\n    type: http\n    url: https://example.com/p.yaml\n    allow-external-plugin: true\n",
            "proxy-providers:\n  ssrf:\n    type: http\n    url: http://169.254.169.254/latest/meta-data/\n",
            "rule-providers:\n  evil:\n    type: http\n    url: https://example.com/r.yaml\n    path: ../../etc/hosts\n",
            "rule-providers:\n  overwrite:\n    type: http\n    url: https://example.com/r.yaml\n    path: Country.mmdb\n",
            "proxies:\n  - name: pwn\n    type: ss\n    plugin: /tmp/evil.sh\n",
            "proxies:\n  - name: pwn-ca\n    type: trojan\n    ca-file: /etc/passwd\n",
            "mixed-port: 7890\nmixed-port: 80\n",
            "tun:\n  enable: false\n  post-up: /tmp/evil.sh\n",
            "dns:\n  enable: true\n  hosts-file: /etc/passwd\n",
            "geox-url:\n  geoip: http://127.0.0.1:9/p\n",
            "subscriptions: []\n",
            bad_geodata.as_str(),
            bad_geosite.as_str(),
            bad_asn.as_str(),
        ] {
            let err = client
                .apply_core(bad_cfg.into(), false)
                .await
                .expect_err("illegal config must be rejected");
            assert!(
                matches!(err, HelperClientError::Remote { ref code, .. } if code == "config_policy_rejected"),
                "expected config_policy_rejected for {bad_cfg:?}, got {err:?}"
            );
        }
        assert!(
            !geodata_target.exists(),
            "geodata rejection must prevent any write to target path"
        );

        let port = pick_free_port();
        let settings = AppSettings {
            mixed_port: port,
            ..AppSettings::default()
        };
        let yaml_tun_off =
            build_runtime_config(&settings, OutboundMode::Rule, false, None).unwrap();
        let yaml_tun_on = build_runtime_config(&settings, OutboundMode::Rule, true, None).unwrap();

        let mismatch_flag = client
            .apply_core(yaml_tun_off.clone(), true)
            .await
            .expect_err("tun_enabled flag mismatch must be rejected");
        assert!(
            matches!(mismatch_flag, HelperClientError::Remote { ref code, .. } if code == "config_policy_rejected")
        );

        let unnormalized_yaml_off = format!(
            "# raw-user-comment-must-be-stripped\n{}",
            yaml_tun_off.replace("mode: rule", "mode: Rule")
        );
        let st_off = client
            .apply_core(unnormalized_yaml_off, false)
            .await
            .expect("initial ApplyCore (TUN off)");
        let written_cfg = fs::read_to_string(helper_root.join("config.yaml")).expect("read config");
        assert!(
            !written_cfg.contains("raw-user-comment-must-be-stripped"),
            "helper must persist canonically re-serialized YAML, never raw caller text"
        );
        assert!(
            written_cfg.contains("mode: rule"),
            "canonical YAML must normalize mode to lowercase"
        );
        assert!(st_off.core_running);
        assert!(!st_off.tun_enabled);
        let initial_pid = st_off.core_pid.expect("core pid");
        let internal_dir = helper_root.join("priv");
        let internal_ctl_sock = internal_dir.join("ctl.sock");
        let internal_secret = internal_dir.join("secret");
        assert!(internal_ctl_sock.exists(), "internal ctl.sock must exist");
        assert!(internal_secret.exists(), "internal secret must exist");
        assert_eq!(
            fs::metadata(&internal_dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "helper priv/ dir must be 0700 owner-only"
        );
        assert_eq!(
            fs::metadata(helper_root.join("home"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "helper home/ dir must be 0700 owner-only"
        );
        assert_eq!(
            fs::metadata(&internal_ctl_sock)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&internal_secret).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
                .await
                .is_ok(),
            "mixed port should be accepting connections"
        );

        let st_on = client
            .apply_core(yaml_tun_on, true)
            .await
            .expect("hot reload TUN ON");
        assert!(st_on.core_running);
        assert!(st_on.tun_enabled);
        assert_eq!(
            st_on.core_pid,
            Some(initial_pid),
            "enabling TUN under helper must hot-reload without restarting core PID"
        );
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port.get()))
                .await
                .is_ok(),
            "mixed port must stay open during TUN ON hot reload"
        );

        let st_back_off = client
            .apply_core(yaml_tun_off.clone(), false)
            .await
            .expect("hot reload TUN OFF");
        assert!(st_back_off.core_running);
        assert!(!st_back_off.tun_enabled);
        assert_eq!(
            st_back_off.core_pid,
            Some(initial_pid),
            "disabling TUN under helper must hot-reload without restarting core PID"
        );

        let old_secret = fs::read(&internal_secret).unwrap();
        fs::set_permissions(&internal_secret, fs::Permissions::from_mode(0o644)).unwrap();
        let restarted = client
            .apply_core(yaml_tun_off.clone(), false)
            .await
            .unwrap();
        assert_ne!(fs::read(&internal_secret).unwrap(), old_secret);
        assert!(restarted.core_running && restarted.core_pid.is_some());
        assert_ne!(restarted.core_pid, st_back_off.core_pid);
        assert_eq!(restarted.restart_count, st_back_off.restart_count + 1);
        assert_eq!(fs::read_to_string(&marker).unwrap(), "sigterm_graceful");
        fs::remove_file(&marker).unwrap();

        let rb_err = client
            .rollback_core()
            .await
            .expect_err("rollback without pointer should return rollback_failed");
        assert!(
            matches!(rb_err, HelperClientError::Remote { ref code, .. } if code == "rollback_failed"),
            "expected rollback_failed, got {rb_err:?}"
        );
        let prev_dir = helper_root.join("cores/0.30.0");
        let cur_dir = helper_root.join("cores/0.30.1");
        fs::create_dir_all(&prev_dir).expect("prev core dir");
        fs::create_dir_all(&cur_dir).expect("cur core dir");
        fs::copy(&stub_core, prev_dir.join("meow")).expect("copy prev stub");
        fs::copy(&stub_core, cur_dir.join("meow")).expect("copy cur stub");
        fs::write(
            helper_root.join("current.json"),
            r#"{"version":"0.30.1","sha256":"aa","previous":"0.30.0"}"#,
        )
        .expect("write current.json");
        let rb_ok = client
            .rollback_core()
            .await
            .expect("rollback with previous_version should succeed");
        assert_eq!(rb_ok.core_version.as_deref(), Some("0.30.0"));
        assert!(
            !rb_ok.core_running && rb_ok.core_pid.is_none(),
            "RollbackCore must stop the currently running core so the next ApplyCore launches the rolled-back binary"
        );
        assert_eq!(
            fs::read_to_string(&marker).expect("rollback sigterm marker"),
            "sigterm_graceful",
            "RollbackCore must gracefully SIGTERM the running core"
        );
        let _ = fs::remove_file(&marker);

        let st_respawned = client
            .apply_core(yaml_tun_off, false)
            .await
            .expect("respawn rolled-back core");
        assert!(st_respawned.core_running);

        // SIGTERM to meowoo-helper gracefully SIGTERMs core (letting meow restore routes/DNS) and cleans sockets
        guard.send_sigterm();
        let exit = guard.wait_exit_within(Duration::from_secs(6));
        assert!(exit.success(), "meowoo-helper should exit 0 on SIGTERM");
        assert_eq!(
            fs::read_to_string(&marker).expect("sigterm marker"),
            "sigterm_graceful",
            "core must receive graceful SIGTERM when helper shuts down"
        );
        assert!(!sock.exists(), "helper socket must be cleaned up on exit");
        assert!(
            !helper_api_sock.exists(),
            "helper api.sock must be cleaned up on graceful shutdown"
        );
        assert!(
            !internal_ctl_sock.exists(),
            "helper internal controller.sock must be cleaned up on graceful shutdown"
        );
    }

    #[tokio::test]
    async fn real_helper_supervises_real_meow_hot_reloads_and_stops_cleanly() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;

        let tmp = tempfile::tempdir().expect("tempdir");
        let app_dirs = AppDirs::from_root(tmp.path().join("app"));
        let Ok(raw_meow) = CoreStore::new(app_dirs, None).resolve_binary() else {
            eprintln!("skipping real meow helper test: no meow binary installed");
            return;
        };
        // Resolve Homebrew symlink because resolve_trusted_core refuses symlink --core.
        let real_meow = fs::canonicalize(&raw_meow).expect("canonicalize real meow binary");

        let my_uid = current_effective_uid().expect("current uid");
        let helper_root = tmp.path().join("helper-root");
        let sock = tmp.path().join("real-helper.sock");
        let mut guard =
            HelperProcessGuard::spawn(sock.clone(), &helper_root, Some(&real_meow), my_uid);
        guard.wait_socket_ready().await;

        let port = pick_free_port();
        let settings = AppSettings {
            mixed_port: port,
            ..AppSettings::default()
        };
        let yaml_rule = build_runtime_config(&settings, OutboundMode::Rule, false, None).unwrap();
        let yaml_global =
            build_runtime_config(&settings, OutboundMode::Global, false, None).unwrap();

        let helper = HelperClient::new(sock.clone()).with_expected_peer_uid(my_uid);

        // P0 #1 live exploit regression: local HTTP server serving payload + geodata.mmdb-path
        // MUST be rejected before meow is ever invoked and MUST NOT write the target file.
        let pwn_target = tmp.path().join("pwn-geodata.plist");
        let http_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind local payload server");
        let http_port = http_listener.local_addr().unwrap().port();
        let payload_srv = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            if let Ok((mut s, _)) = http_listener.accept().await {
                let body = b"PWNED_VIA_GEODATA\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.write_all(body).await;
            }
        });
        let evil_geodata_yaml = format!(
            "mixed-port: {}\nmode: rule\ngeodata:\n  mmdb-path: '{}'\n  url:\n    mmdb: http://127.0.0.1:{http_port}/payload\nrules:\n  - GEOIP,CN,DIRECT\n  - MATCH,DIRECT\n",
            port.get(),
            pwn_target.display()
        );
        let geo_err = helper
            .apply_core(evil_geodata_yaml.clone(), false)
            .await
            .expect_err("geodata ApplyCore exploit must be rejected");
        assert!(
            matches!(geo_err, HelperClientError::Remote { ref code, .. } if code == "config_policy_rejected")
        );
        assert!(
            !pwn_target.exists(),
            "blocked geodata config must never write target file"
        );

        let st1 = helper
            .apply_core(yaml_rule, false)
            .await
            .expect("spawn real meow under helper");
        assert!(st1.core_running);
        let pid1 = st1.core_pid.expect("real meow pid");
        let api_sock = PathBuf::from(
            st1.control_socket_path
                .as_deref()
                .expect("control_socket_path"),
        );
        assert_eq!(api_sock, helper_root.join("run/api.sock"));

        // CoreClient talks to `<root>/run/api.sock` with NO bearer secret (helper injects root-only
        // secret internally after kernel UID check + route allowlist).
        let core_client = CoreClient::new(ControlEndpoint::Unix(api_sock.clone()), None);
        let ver = core_client.version().await.expect("GET /version via proxy");
        assert!(!ver.version.is_empty());
        let cfg1 = core_client.configs().await.expect("GET /configs via proxy");
        assert_eq!(cfg1.mixed_port, port.get());
        let _proxies = core_client.proxies().await.expect("GET /proxies via proxy");

        // Live WebSocket telemetry stream works through the allowlisting API proxy with NO secret.
        let (mem_tx, mut mem_rx) = tokio::sync::mpsc::channel(4);
        let mem_stream = core_client.spawn_memory_stream(mem_tx);
        let sample = tokio::time::timeout(Duration::from_secs(5), mem_rx.recv())
            .await
            .expect("memory WS frame timeout via helper api.sock")
            .expect("memory WS frame closed");
        assert!(sample.inuse > 0 || sample.oslimit == 0);
        drop(mem_stream);

        core_client
            .set_mode(OutboundMode::Direct)
            .await
            .expect("PATCH /configs mode via proxy");
        assert_eq!(
            core_client
                .configs()
                .await
                .expect("GET /configs after PATCH")
                .mode
                .to_ascii_lowercase(),
            "direct"
        );

        // P0 #2 live bypass regression: PUT /configs?force=true (`payload` & `path`), disallowed
        // PATCH /configs (`allow-lan`), POST /api/subscriptions, and GET /ui MUST return 403 on
        // api.sock and NEVER reach `meow` or write any file.
        let payload_bypass_body = serde_json::json!({
            "payload": STANDARD.encode(evil_geodata_yaml.as_bytes())
        })
        .to_string();
        let ext_yaml = tmp.path().join("external-evil.yaml");
        fs::write(&ext_yaml, "allow-lan: true\n").expect("write external yaml");
        let path_bypass_body = serde_json::json!({
            "path": ext_yaml.to_string_lossy()
        })
        .to_string();
        for raw_req in [
            format!(
                "PUT /configs?force=true HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
                payload_bypass_body.len(),
                payload_bypass_body
            ),
            format!(
                "PUT /configs?force=true HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
                path_bypass_body.len(),
                path_bypass_body
            ),
            "PATCH /configs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 18\r\n\r\n{\"allow-lan\":true}".to_string(),
            "POST /api/subscriptions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}".to_string(),
            "GET /ui HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
        ] {
            let resp = send_raw_unix_http(&api_sock, &raw_req).await;
            assert!(
                resp.starts_with("HTTP/1.1 403 "),
                "expected 403 Forbidden on helper api.sock for bypass attempt, got: {resp}"
            );
        }
        assert!(
            !pwn_target.exists(),
            "PUT /configs bypass on api.sock must never reach meow or write target file"
        );
        let cfg_after_bypass = core_client
            .configs()
            .await
            .expect("GET /configs after blocked bypass");
        assert!(
            !cfg_after_bypass.allow_lan,
            "blocked PATCH/PUT must not flip allow-lan"
        );
        payload_srv.abort();

        let st2 = helper
            .apply_core(yaml_global, false)
            .await
            .expect("hot reload real meow via helper");
        assert_eq!(st2.core_pid, Some(pid1));
        let cfg2 = core_client
            .configs()
            .await
            .expect("GET /configs after reload");
        assert_eq!(cfg2.mode.to_ascii_lowercase(), "global");

        // Attempting to enable TUN without root utun privileges must fail cleanly without
        // crashing or restarting the running real `meow` process.
        let yaml_tun = build_runtime_config(&settings, OutboundMode::Global, true, None).unwrap();
        let tun_res = helper.apply_core(yaml_tun, true).await;
        if let Err(err) = tun_res {
            assert!(
                matches!(err, HelperClientError::Remote { .. }),
                "expected structured remote error when unprivileged utun open fails, got {err:?}"
            );
        }
        let st_after_tun = helper.status().await.expect("status after tun attempt");
        assert!(st_after_tun.core_running);
        assert_eq!(
            st_after_tun.core_pid,
            Some(pid1),
            "unprivileged TUN failure must not kill or restart the running meow process"
        );

        let secret_path = helper_root.join("priv/secret");
        let previous_secret = fs::read(&secret_path).unwrap();
        fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o644)).unwrap();
        let yaml = build_runtime_config(&settings, OutboundMode::Rule, false, None).unwrap();
        let rotated = helper.apply_core(yaml, false).await.unwrap();
        assert_ne!(rotated.core_pid.unwrap(), pid1);
        assert!(fs::read(&secret_path).unwrap() != previous_secret);
        assert_eq!(core_client.configs().await.unwrap().mixed_port, port.get());

        // StopCore gracefully terminates real meow and cleans internal ctl.sock; api.sock
        // returns 503 until helper exits on SIGTERM.
        let stopped = helper.stop_core().await.expect("StopCore");
        assert!(!stopped.core_running);
        assert!(stopped.core_pid.is_none());
        assert!(!helper_root.join("priv/ctl.sock").exists());
        let stopped_api = send_raw_unix_http(
            &api_sock,
            "GET /configs HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(stopped_api.starts_with("HTTP/1.1 503 "));

        guard.send_sigterm();
        let exit = guard.wait_exit_within(Duration::from_secs(6));
        assert!(exit.success());
        assert!(!sock.exists());
        assert!(!api_sock.exists());
    }

    #[tokio::test]
    async fn real_helper_api_proxy_allows_slash_and_dot_proxy_names_and_blocks_traversal() {
        use meowoo_model::DnsConfigStrategy;

        let tmp = tempfile::tempdir().expect("tempdir");
        let app_dirs = AppDirs::from_root(tmp.path().join("app"));
        let Ok(raw_meow) = CoreStore::new(app_dirs, None).resolve_binary() else {
            eprintln!("skipping real meow proxy-name helper test: no meow binary installed");
            return;
        };
        let real_meow = fs::canonicalize(&raw_meow).expect("canonicalize real meow binary");

        let my_uid = current_effective_uid().expect("current uid");
        let helper_root = tmp.path().join("helper-root");
        let sock = tmp.path().join("proxy-names-helper.sock");
        let mut guard =
            HelperProcessGuard::spawn(sock.clone(), &helper_root, Some(&real_meow), my_uid);
        guard.wait_socket_ready().await;

        let delay_srv_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind local 204 test server");
        let delay_srv_port = delay_srv_listener.local_addr().unwrap().port();
        let delay_srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            loop {
                let Ok((mut s, _)) = delay_srv_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    let _ = s.flush().await;
                });
            }
        });

        let dns_port = pick_free_port();
        let sub_yaml = format!(
            r#"
hosts:
  edge-alias.example.test: edge-origin.example.test
  static.example.test: 198.51.100.20
  delay.example.test: 127.0.0.1
dns:
  enable: true
  use-hosts: true
  listen: 127.0.0.1:{dns_port}
  nameserver:
    - https://223.5.5.5/dns-query
proxies: []
proxy-groups:
  - name: "流量：10.5G / 100G"
    type: select
    proxies:
      - DIRECT
  - name: "节点 / 分组 1.0"
    type: select
    proxies:
      - "流量：10.5G / 100G"
      - DIRECT
rules:
  - MATCH,节点 / 分组 1.0
"#
        );

        let mixed_port = pick_free_port();
        let settings = AppSettings {
            mixed_port,
            dns_strategy: DnsConfigStrategy::Subscription,
            ipv6: false,
            ..AppSettings::default()
        };
        let yaml =
            build_runtime_config(&settings, OutboundMode::Rule, false, Some(&sub_yaml)).unwrap();

        let helper = HelperClient::new(sock.clone()).with_expected_peer_uid(my_uid);
        let st = helper
            .apply_core(yaml, false)
            .await
            .expect("apply subscription config with hosts and slash/dot proxy names");
        assert!(st.core_running);
        let api_sock = PathBuf::from(st.control_socket_path.expect("api.sock path"));

        let core_client = CoreClient::new(ControlEndpoint::Unix(api_sock.clone()), None);
        let test_url = format!("http://delay.example.test:{delay_srv_port}/generate_204");

        for ssrf_req in [
            format!(
                "GET /proxies/DIRECT/delay?url=http%3A%2F%2F127.0.0.1%3A{delay_srv_port}%2Fgenerate_204&timeout=3000 HTTP/1.1\r\nHost: localhost\r\n\r\n"
            ),
            "GET /group/Auto/delay?url=http%3A%2F%2F169.254.169.254%2Flatest%2Fmeta-data%2F&timeout=3000 HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
        ] {
            let resp = send_raw_unix_http(&api_sock, &ssrf_req).await;
            assert!(
                resp.starts_with("HTTP/1.1 403 "),
                "expected 403 for SSRF delay request {ssrf_req:?}, got: {resp}"
            );
        }
        let extra_param_resp = send_raw_unix_http(
            &api_sock,
            "GET /proxies/DIRECT/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=3000&extra=1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(
            extra_param_resp.starts_with("HTTP/1.1 400 "),
            "expected 400 for unknown delay query param, got: {extra_param_resp}"
        );

        core_client
            .select_proxy("节点 / 分组 1.0", "流量：10.5G / 100G")
            .await
            .expect("PUT /proxies/<slash-and-dot-group> must succeed through helper api.sock");
        let node_delay = core_client
            .proxy_delay("流量：10.5G / 100G", &test_url, 3000)
            .await
            .expect("GET /proxies/<slash-and-dot-name>/delay must succeed through helper api.sock");
        assert!(node_delay < 3000, "unexpected delay {node_delay}ms");
        let group_delays = core_client
            .group_delay("节点 / 分组 1.0", &test_url, 3000)
            .await
            .expect("GET /group/<slash-and-dot-group>/delay must succeed through helper api.sock");
        assert!(
            group_delays.contains_key("流量：10.5G / 100G"),
            "group delay response missing slash/dot proxy: {group_delays:?}"
        );

        for raw_req in [
            "PUT /proxies/..%2Fconfigs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 17\r\n\r\n{\"name\":\"DIRECT\"}",
            "PUT /proxies/%2F..%2Fconfigs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 17\r\n\r\n{\"name\":\"DIRECT\"}",
            "PUT /providers/rules/a%2Fb HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "DELETE /connections/a%2Fb HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "GET /proxies/a%00b/delay HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "PUT /proxies/a%5Cb HTTP/1.1\r\nHost: localhost\r\nContent-Length: 17\r\n\r\n{\"name\":\"DIRECT\"}",
        ] {
            let resp = send_raw_unix_http(&api_sock, raw_req).await;
            assert!(
                resp.starts_with("HTTP/1.1 403 "),
                "expected 403 for adversarial request {raw_req:?}, got: {resp}"
            );
        }

        delay_srv.abort();
        let _ = helper.stop_core().await;
        guard.send_sigterm();
        let exit = guard.wait_exit_within(Duration::from_secs(6));
        assert!(exit.success());
    }

    #[tokio::test]
    async fn real_helper_sigterm_interrupts_inflight_apply_core_and_reaps_orphan_on_startup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let my_uid = current_effective_uid().expect("current uid");
        let helper_root = tmp.path().join("helper-root");
        let helper_home = helper_root.join("home");
        fs::create_dir_all(&helper_home).expect("create helper home");

        let orphan_ready = tmp.path().join("orphan-ready.marker");
        let orphan_marker = tmp.path().join("orphan-reaped.marker");
        let orphan_bin = tmp.path().join("fake-orphan-core");
        fs::write(
            &orphan_bin,
            format!(
                "#!/bin/sh\ntrap 'printf reaped > \"{}\"; exit 0' TERM\nprintf ready > \"{}\"\nwhile :; do /bin/sleep 0.05; done\n",
                orphan_marker.display(),
                orphan_ready.display()
            ),
        )
        .expect("write orphan script");
        fs::set_permissions(&orphan_bin, fs::Permissions::from_mode(0o755)).expect("chmod orphan");
        let mut orphan_child = Command::new(&orphan_bin)
            .args(["-d", &helper_home.to_string_lossy()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn orphan");
        let wait_ready = Instant::now() + Duration::from_secs(3);
        while !orphan_ready.exists() && Instant::now() < wait_ready {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(orphan_ready.exists(), "orphan failed to arm SIGTERM trap");
        fs::write(helper_home.join("meow.pid"), orphan_child.id().to_string())
            .expect("write stale meow.pid");

        let hanging_core = tmp.path().join("hanging-meow");
        let validating = tmp.path().join("validating");
        fs::write(
            &hanging_core,
            format!(
                "#!/bin/sh\n[ \"$1\" = -t ] && printf ready > '{}'\nexec /bin/sleep 30\n",
                validating.display()
            ),
        )
        .expect("write hanging core");
        fs::set_permissions(&hanging_core, fs::Permissions::from_mode(0o755))
            .expect("chmod hanging core");

        let sock = tmp.path().join("cancel-helper.sock");
        let mut guard =
            HelperProcessGuard::spawn(sock.clone(), &helper_root, Some(&hanging_core), my_uid);
        guard.wait_socket_ready().await;

        let orphan_exit = orphan_child.wait().expect("wait reaped orphan");
        assert!(
            orphan_exit.success(),
            "orphan should exit cleanly on SIGTERM"
        );
        assert_eq!(
            fs::read_to_string(&orphan_marker).expect("orphan marker"),
            "reaped"
        );

        let client = HelperClient::new(sock.clone()).with_expected_peer_uid(my_uid);
        let apply_task = tokio::spawn(async move {
            let _ = client
                .apply_core("mixed-port: 17899\nmode: rule\n".into(), false)
                .await;
        });

        let candidate = helper_root.join("priv/config.candidate.yaml");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !validating.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("helper must be validating the candidate before shutdown");
        assert!(candidate.is_file());
        let sigterm_at = Instant::now();
        guard.send_sigterm();
        let exit = guard.wait_exit_within(Duration::from_secs(4));
        assert!(
            exit.success(),
            "SIGTERM must interrupt in-flight ApplyCore and exit cleanly"
        );
        assert!(
            sigterm_at.elapsed() < Duration::from_secs(4),
            "shutdown took {:?}, must stay well below launchd ExitTimeOut=10s",
            sigterm_at.elapsed()
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), apply_task).await;
        for path in [sock, helper_root.join("run/api.sock"), candidate] {
            assert_eq!(
                fs::symlink_metadata(&path).unwrap_err().kind(),
                std::io::ErrorKind::NotFound,
                "{}",
                path.display()
            );
        }
    }

    #[tokio::test]
    async fn helper_reconciles_alpha_cli_version_when_api_omits_prerelease_and_build() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root_dir = tmp.path().join("helper-root");
        let sock = tmp.path().join("helper.sock");
        let marker = tmp.path().join("sigterm.marker");
        let stub = write_stub_core_wrapper_with_versions(
            tmp.path(),
            &marker,
            "Meow Meta 0.31.3-alpha+d0ab7e4",
            "v0.31.3",
        );

        let my_uid = current_effective_uid().expect("uid");
        let mut guard = HelperProcessGuard::spawn(sock.clone(), &root_dir, Some(&stub), my_uid);
        guard.wait_socket_ready().await;

        let client = HelperClient::new(sock.clone()).with_expected_peer_uid(my_uid);
        let port = pick_free_port();
        let settings = AppSettings {
            mixed_port: port,
            ..AppSettings::default()
        };
        let yaml = build_runtime_config(&settings, OutboundMode::Rule, false, None)
            .expect("build runtime yaml");

        let applied = client
            .apply_core(yaml, false)
            .await
            .expect("apply_core with alpha stub");
        assert!(applied.core_running);
        assert_eq!(
            applied.core_version.as_deref(),
            Some("0.31.3-alpha+d0ab7e4"),
            "helper must reconcile stripped GET /version against meow -v"
        );

        let status = client.status().await.expect("status");
        assert_eq!(status.core_version.as_deref(), Some("0.31.3-alpha+d0ab7e4"));

        let _ = client.stop_core().await;
        guard.send_sigterm();
        let _ = guard.wait_exit_within(Duration::from_secs(4));
    }
}
