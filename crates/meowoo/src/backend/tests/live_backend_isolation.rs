use super::*;

fn pick_two_free_ports() -> (Port, Port) {
    let sock_a = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind port a");
    let sock_b = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind port b");
    let port_a = sock_a.local_addr().expect("addr a").port();
    let port_b = sock_b.local_addr().expect("addr b").port();
    drop(sock_a);
    drop(sock_b);
    assert_ne!(port_a, port_b, "two ephemeral ports must be distinct");
    (
        Port::try_new(port_a).expect("ephemeral port a >= 1024"),
        Port::try_new(port_b).expect("ephemeral port b >= 1024"),
    )
}

#[cfg(unix)]
fn write_executable_script(path: &std::path::Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, content).expect("write sentinel script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod sentinel script");
}

#[cfg(unix)]
#[test]
fn live_backend_sysproxy_isolation_never_invokes_host_os_commands() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sentinel_bin = tmp.path().join("sentinel-bin");
    std::fs::create_dir_all(&sentinel_bin).expect("create sentinel bin dir");

    write_executable_script(
        &sentinel_bin.join("scutil"),
        r#"#!/bin/sh
printf 'scutil %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
if grep -q 'networksetup -setwebproxystate Wi-Fi off' "$MEOWOO_SENTINEL_LOG"; then
  printf 'HTTPEnable : 0\n'
  exit 0
fi
cat <<EOF
<dictionary> {
  HTTPEnable : 1
  HTTPPort : ${MEOWOO_SENTINEL_HOST_PORT}
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : ${MEOWOO_SENTINEL_HOST_PORT}
  HTTPSProxy : 127.0.0.1
  SOCKSEnable : 1
  SOCKSPort : ${MEOWOO_SENTINEL_HOST_PORT}
  SOCKSProxy : 127.0.0.1
}
EOF
"#,
    );
    write_executable_script(
        &sentinel_bin.join("networksetup"),
        r#"#!/bin/sh
printf 'networksetup %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
if [ "$1" = "-listallnetworkservices" ]; then
  printf 'An asterisk (*) denotes that a network service is disabled.\nWi-Fi\nEthernet\n'
elif [ "$1" = "-getautoproxyurl" ]; then
  printf 'Enabled: No\n'
elif [ "$1" = "-getproxybypassdomains" ]; then
  printf 'localhost\n'
elif [ "$2" = "Ethernet" ] || [ "$1" = "-getsecurewebproxy" ]; then
  printf 'Enabled: Yes\nServer: corp.example\nPort: 8080\n'
else
  printf 'Enabled: Yes\nServer: 127.0.0.1\nPort: %s\n' "$MEOWOO_SENTINEL_HOST_PORT"
fi
exit 0
"#,
    );
    write_executable_script(
        &sentinel_bin.join("plutil"),
        r#"#!/bin/sh
printf 'plutil %s\n' "$*" >> "$MEOWOO_SENTINEL_LOG"
exit 1
"#,
    );

    let mut path_entries = vec![sentinel_bin];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let poisoned_path = std::env::join_paths(path_entries).expect("join poisoned PATH");
    let current_exe = std::env::current_exe().expect("current test binary");

    let run_child = |mode: &str,
                     log_path: &std::path::Path,
                     host_port: u16,
                     extra_envs: &[(&str, String)]| {
        let mut cmd = std::process::Command::new(&current_exe);
        cmd.args([
            "--exact",
            "backend::tests::sysproxy_isolation_sentinel_child",
            "--ignored",
            "--nocapture",
        ])
        .env("PATH", &poisoned_path)
        .env("MEOWOO_SENTINEL_MODE", mode)
        .env("MEOWOO_SENTINEL_LOG", log_path)
        .env("MEOWOO_SENTINEL_HOST_PORT", host_port.to_string())
        .env_remove("MEOWOO_LIVE_HEADLESS")
        .env_remove("MEOWOO_NO_SYSPROXY")
        .env_remove("MEOWOO_DEV")
        .env_remove("MEOWOO_DATA_DIR");
        for (k, v) in extra_envs {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("spawn sentinel child test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "sentinel child '{mode}' failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status,
        );
        assert!(
            stdout.contains("test backend::tests::sysproxy_isolation_sentinel_child ... ok"),
            "sentinel child '{mode}' did not execute expected test (possible filter mismatch):\nstdout:\n{stdout}"
        );
        std::fs::read_to_string(log_path).unwrap_or_default()
    };

    // 1. Production PATH-hijack resistance (macOS): proves `SystemProxyPolicy::Production`
    // uses the real host backend via absolute `/usr/sbin/scutil` and never runs poisoned `$PATH` shims.
    #[cfg(target_os = "macos")]
    {
        let (ctrl_port, _) = pick_two_free_ports();
        let ctrl_log = tmp.path().join("control.log");
        let calls = run_child("production_control", &ctrl_log, ctrl_port.get(), &[]);
        assert!(
            calls.is_empty(),
            "production backend must invoke absolute macOS paths, never poisoned PATH shims: {calls:?}"
        );
    }

    // 2. Live-headless isolation: startup inspect, toggle, mixed-port rebind, 4s periodic
    // inspect, and shutdown cleanup (`disable_sysproxy_if_ours`) must make zero OS calls even
    // when the simulated host system proxy points at the exact same port (and even if
    // MEOWOO_NO_SYSPROXY=0 is explicitly set).
    let (port_a, port_b) = pick_two_free_ports();
    let data_dir_1 = tempfile::Builder::new()
        .prefix("mw1-")
        .tempdir()
        .expect("create live-headless data dir");
    let log_1 = tmp.path().join("live-headless.log");
    let calls_1 = run_child(
        "live_headless",
        &log_1,
        port_b.get(),
        &[
            ("MEOWOO_LIVE_HEADLESS", "1".into()),
            ("MEOWOO_NO_SYSPROXY", "0".into()),
            (
                "MEOWOO_DATA_DIR",
                data_dir_1.path().to_string_lossy().into_owned(),
            ),
            ("MEOWOO_SENTINEL_PORT_A", port_a.get().to_string()),
            ("MEOWOO_SENTINEL_PORT_B", port_b.get().to_string()),
        ],
    );
    assert!(
        calls_1.is_empty(),
        "MEOWOO_LIVE_HEADLESS=1 invoked host OS proxy commands:\n{calls_1}"
    );

    // 3. Explicit MEOWOO_NO_SYSPROXY=1 isolation (with MEOWOO_DEV=1 + custom MEOWOO_DATA_DIR):
    // host proxy points at the exact startup & final port; startup, port switch, and quit
    // teardown must never inspect or disable the host proxy.
    let (port_c, port_d) = pick_two_free_ports();
    let data_dir_2 = tempfile::Builder::new()
        .prefix("mw2-")
        .tempdir()
        .expect("create dev data dir");
    let log_2 = tmp.path().join("dev-no-sysproxy.log");
    let calls_2 = run_child(
        "no_sysproxy_dev",
        &log_2,
        port_c.get(),
        &[
            ("MEOWOO_DEV", "1".into()),
            (
                "MEOWOO_DATA_DIR",
                data_dir_2.path().to_string_lossy().into_owned(),
            ),
            ("MEOWOO_NO_SYSPROXY", "1".into()),
            ("MEOWOO_SENTINEL_PORT_A", port_c.get().to_string()),
            ("MEOWOO_SENTINEL_PORT_B", port_d.get().to_string()),
        ],
    );
    assert!(
        calls_2.is_empty(),
        "MEOWOO_NO_SYSPROXY=1 invoked host OS proxy commands:\n{calls_2}"
    );
}
