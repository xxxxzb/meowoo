use super::*;
use meowoo_model::{SubscriptionPreview, SubscriptionSourceInputKind as Kind};
use meowoo_platform::{InMemoryCredentialStore, InMemorySystemProxy};
use std::os::unix::fs::PermissionsExt;

type Runtime = BackendRuntime<InMemorySystemProxy, MacHelperInstaller, InMemoryCredentialStore>;

fn fixture() -> (tempfile::TempDir, Runtime, mpsc::Receiver<BackendEvent>) {
    let temp = tempfile::tempdir().unwrap();
    let dirs = AppDirs::from_root(temp.path().join("app"));
    dirs.ensure_layout().unwrap();
    let validator = temp.path().join("validate");
    std::fs::write(
        &validator,
        "#!/bin/sh\ntest \"$1\" = -t && test -s \"$6\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&validator, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (emit, events) = test_emitter();
    let mut rt = isolated_runtime(&dirs, &AppSettings::default(), &Default::default(), &emit);
    rt.store = CoreStore::new(dirs, Some(validator));
    (temp, rt, events)
}

async fn preview(
    rt: &mut Runtime,
    events: &mpsc::Receiver<BackendEvent>,
    request_id: u64,
    source: &str,
) -> Result<SubscriptionPreview, String> {
    rt.handle_command(UiCommand::PreviewSubscription {
        request_id,
        source: source.into(),
    })
    .await;
    while let Some(result) = rt.subscriptions.tasks.join_next_with_id().await {
        if let Some(download) = rt.subscriptions.complete(result, &rt.emit) {
            rt.finish_subscription(download).await;
        }
    }
    drain_events(events)
        .into_iter()
        .find_map(|event| match event {
            BackendEvent::SubscriptionPreview {
                request_id: id,
                result,
            } if id == request_id => Some(result),
            _ => None,
        })
        .expect("preview result")
}

async fn confirm(
    rt: &mut Runtime,
    events: &mpsc::Receiver<BackendEvent>,
    request_id: u64,
    activate: bool,
) -> Result<String, String> {
    rt.handle_command(UiCommand::ConfirmSubscription {
        request_id,
        name: String::new(),
        activate,
    })
    .await;
    drain_events(events)
        .into_iter()
        .find_map(|event| match event {
            BackendEvent::SubscriptionImportResult {
                request_id: id,
                result,
            } if id == request_id => Some(result),
            _ => None,
        })
        .expect("import result")
}

const NODE: &str = "trojan://demo-password@node.invalid:443#Tokyo%2001";
const YAML: &str =
    "proxies:\n  - {name: Tokyo 01, type: socks5, server: node.invalid, port: 1234}\n";

#[tokio::test]
async fn preview_cancellation_retry_and_import_only_leave_current_profile_intact() {
    let (_temp, mut rt, events) = fixture();
    let summary = preview(&mut rt, &events, 1, NODE).await.unwrap();
    assert_eq!(summary.kind, Kind::ProxyLinks);
    assert_eq!(summary.node_count, 1);
    assert_eq!(summary.suggested_name, "Tokyo 01");
    assert!(
        !serde_json::to_string(&summary)
            .unwrap()
            .contains("demo-password")
    );
    assert!(rt.settings.subscriptions.is_empty());
    assert!(!rt.dirs.settings_json.exists());
    assert!(!rt.dirs.config_yaml.exists());
    assert_eq!(rt.dirs.profiles_dir.read_dir().unwrap().count(), 0);
    rt.handle_command(UiCommand::DiscardSubscriptionPreview(1))
        .await;
    assert!(confirm(&mut rt, &events, 1, true).await.is_err());
    let yaml = preview(&mut rt, &events, 2, YAML).await.unwrap();
    assert_eq!(yaml.kind, Kind::Yaml);
    assert_eq!(yaml.suggested_name, summary.suggested_name);
    assert!(confirm(&mut rt, &events, 1, true).await.is_err());
    let saved = confirm(&mut rt, &events, 2, false).await.unwrap();
    assert_eq!(rt.settings.active_subscription_id, None);
    assert!(!rt.dirs.config_yaml.exists());
    assert!(rt.dirs.profile_path(&saved).is_file());
    assert!(confirm(&mut rt, &events, 2, false).await.is_err());

    preview(&mut rt, &events, 3, NODE).await.unwrap();
    let active = confirm(&mut rt, &events, 3, true).await.unwrap();
    assert_eq!(rt.settings.subscriptions[1].name, "Tokyo 01 (2)");
    assert_eq!(rt.settings.active_subscription_id.as_ref(), Some(&active));
    let settings = rt.settings.clone();
    let config = std::fs::read(&rt.dirs.config_yaml).unwrap();
    assert!(
        preview(&mut rt, &events, 4, "./missing-test-file.yaml")
            .await
            .is_err()
    );
    assert!(preview(&mut rt, &events, 5, "trojan://").await.is_err());
    assert_eq!(rt.settings, settings);
    preview(&mut rt, &events, 6, NODE).await.unwrap();
    confirm(&mut rt, &events, 6, false).await.unwrap();
    assert_eq!(rt.settings.active_subscription_id.as_ref(), Some(&active));
    assert_eq!(std::fs::read(&rt.dirs.config_yaml).unwrap(), config);
    assert!(
        !std::fs::read_to_string(&rt.dirs.settings_json)
            .unwrap()
            .contains("demo-password")
    );
}

#[tokio::test]
async fn a_credential_repeated_in_a_node_alias_or_pasted_as_a_name_stays_out_of_public_metadata() {
    let (_temp, mut rt, events) = fixture();
    let node = "trojan://demo-password@node.invalid:443#Tokyo-demo-password";
    let info = preview(&mut rt, &events, 7, node).await.unwrap();
    assert!(!info.suggested_name.contains("demo-password"));
    rt.handle_command(UiCommand::ConfirmSubscription {
        request_id: 7,
        name: "proxies: [{password: demo-password}]".into(),
        activate: false,
    })
    .await;
    assert!(drain_events(&events).iter().any(|ev| matches!(
        ev,
        BackendEvent::SubscriptionImportResult {
            request_id: 7,
            result: Err(_)
        }
    )));
    assert!(rt.settings.subscriptions.is_empty());
    let id = confirm(&mut rt, &events, 7, false).await.unwrap();
    rt.handle_command(UiCommand::EditSubscription {
        id,
        name: node.into(),
        source: None,
    })
    .await;
    assert!(
        drain_events(&events)
            .iter()
            .any(|ev| matches!(ev, BackendEvent::SubscriptionEditFinished { ok: false, .. }))
    );
    assert!(
        !std::fs::read_to_string(&rt.dirs.settings_json)
            .unwrap()
            .contains("demo-password")
    );
}

#[tokio::test]
async fn linked_file_uses_previewed_bytes_and_delete_reports_actual_fallback() {
    let (temp, mut rt, events) = fixture();
    let file = temp.path().join("Office Profile.yml");
    std::fs::write(&file, YAML).unwrap();
    let summary = preview(&mut rt, &events, 11, file.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(summary.kind, Kind::LocalPath);
    assert_eq!(summary.source_label, "Office Profile.yml");
    assert_eq!(summary.suggested_name, "Office Profile");
    std::fs::write(&file, "modified after preview").unwrap();
    let local = confirm(&mut rt, &events, 11, true).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(rt.dirs.profile_path(&local)).unwrap(),
        YAML
    );
    assert_eq!(
        read_local_profile_source(&rt.dirs, &local),
        Some(file.clone())
    );
    assert!(
        !std::fs::read_to_string(&rt.dirs.settings_json)
            .unwrap()
            .contains(temp.path().to_str().unwrap())
    );
    preview(&mut rt, &events, 12, NODE).await.unwrap();
    let backup = confirm(&mut rt, &events, 12, false).await.unwrap();
    rt.handle_command(UiCommand::DeleteSubscription(local.clone()))
        .await;
    assert_eq!(rt.settings.active_subscription_id.as_ref(), Some(&backup));
    assert!(!rt.dirs.profile_path(&local).exists());
    assert!(!rt.dirs.profile_source_path(&local).exists());
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "modified after preview"
    );
    assert!(drain_events(&events).iter().any(|ev| matches!(ev, BackendEvent::Toast(t) if t.summary.as_deref() == Some("正在使用「Tokyo 01」"))));
    rt.handle_command(UiCommand::DeleteSubscription(backup))
        .await;
    assert!(rt.settings.active_subscription_id.is_none());
    assert!(drain_events(&events).iter().any(|ev| matches!(ev, BackendEvent::Toast(t) if t.summary.as_deref() == Some("正在使用「默认配置」"))));
}

#[tokio::test]
async fn one_time_remote_preview_is_redacted_and_survives_failed_save_without_refetching() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (_temp, mut rt, events) = fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut input = [0; 1024];
        assert!(socket.read(&mut input).await.unwrap() > 0);
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{YAML}",
                    YAML.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let url = format!("http://u:pw@{endpoint}/one-time?key=private-value");
    let summary = preview(&mut rt, &events, 20, &url).await.unwrap();
    server.await.unwrap();
    assert_eq!(summary.kind, Kind::RemoteUrl);
    assert_eq!(summary.source_label, format!("http://{endpoint}"));
    assert_eq!(summary.suggested_name, endpoint.to_string());
    assert_eq!(summary.node_count, 1);
    assert!(!rt.dirs.settings_json.exists());
    std::fs::create_dir(&rt.dirs.settings_json).unwrap();
    assert!(confirm(&mut rt, &events, 20, false).await.is_err());
    assert!(rt.settings.subscriptions.is_empty());
    assert_eq!(rt.dirs.profiles_dir.read_dir().unwrap().count(), 0);
    std::fs::remove_dir(&rt.dirs.settings_json).unwrap();
    let saved = confirm(&mut rt, &events, 20, false).await.unwrap();
    assert_eq!(
        rt.keychain.load(&format!("subscription:{saved}")).unwrap(),
        Some(url)
    );
    let settings = std::fs::read_to_string(&rt.dirs.settings_json).unwrap();
    for fragment in ["private-value", "one-time", "u:pw"] {
        assert!(!settings.contains(fragment));
    }
    assert!(rt.settings.active_subscription_id.is_none());
}
