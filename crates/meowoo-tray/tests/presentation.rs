use meowoo_model::{AppState, OutboundMode, ProxyNode};
use meowoo_tray::{StatusBarPresentation, TrayMenuSnapshot, rasterize_status_bar_icon};

#[test]
fn template_pixels_match_across_rate_widths_and_units() {
    let hash = (0..1000u64)
        .map(|i| StatusBarPresentation::from_rates(true, i * 104857, i * 419840))
        .flat_map(|p| rasterize_status_bar_icon(&p).rgba)
        .fold(0xcbf29ce484222325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
    assert_eq!(hash, 5367710146267085271);
}

#[test]
fn menus_preserve_order_duplicates_and_missing_nodes_in_both_privacy_modes() {
    let mut app = AppState::default();
    app.mode = OutboundMode::Global;
    for i in 1..=512u16 {
        let name = format!("节点{i:04}");
        app.proxies.proxies.insert(
            name.clone(),
            ProxyNode {
                name,
                delay: Some(i),
                ..Default::default()
            },
        );
    }
    let mut names: Vec<_> = (0..=513).map(|i| format!("节点{i:04}")).collect();
    names.insert(23, "节点0022".into());
    names.remove(90);
    names.insert(120, "节点0119a".into());
    assert!(names.is_sorted());
    let mut mixed = names.clone();
    mixed.rotate_left(41);
    for candidates in [names, mixed, vec!["节点0010".into(), "节点0500".into()]] {
        app.proxies.proxies.insert(
            "GLOBAL".into(),
            ProxyNode {
                name: "GLOBAL".into(),
                proxy_type: "Selector".into(),
                now: Some("节点0022".into()),
                all: Some(candidates.clone()),
                ..Default::default()
            },
        );
        for private in [false, true] {
            app.settings.privacy_mode = private;
            let snapshot = TrayMenuSnapshot::from_app(&app);
            let nodes = &snapshot.groups.groups[0].nodes;
            assert_eq!(nodes.len(), candidates.len());
            for (i, (name, item)) in candidates.iter().zip(nodes).enumerate() {
                assert_eq!(&item.name, name);
                assert_eq!(item.selected, name == "节点0022");
                let label = if private {
                    format!("选项 {}", i + 1)
                } else {
                    name.clone()
                };
                let expected = match app
                    .proxies
                    .proxies
                    .get(name)
                    .and_then(ProxyNode::latest_delay_ms)
                {
                    Some(ms) => format!("{label}  ({ms} ms)"),
                    None => label,
                };
                assert_eq!(item.label, expected);
            }
        }
    }
}

#[test]
fn dense_menu_reads_current_samples_by_key_and_owns_its_labels() {
    use meowoo_model::DelayHistoryEntry;
    let mut app = AppState::default();
    let mut names = Vec::new();
    for i in (0..256).rev() {
        let key = format!("线路 {i:03}");
        names.push(key.clone());
        app.proxies.proxies.insert(
            key,
            ProxyNode {
                name: "alias".into(),
                delay: Some(u16::MAX),
                ..Default::default()
            },
        );
    }
    names.push("线路 255".into());
    app.proxies.proxies.insert(
        "PROXY".into(),
        ProxyNode {
            name: "PROXY".into(),
            proxy_type: "Selector".into(),
            now: Some("线路 255".into()),
            all: Some(names),
            ..Default::default()
        },
    );
    let before = TrayMenuSnapshot::from_app(&app);
    app.proxies
        .proxies
        .get_mut("线路 255")
        .unwrap()
        .history
        .push(DelayHistoryEntry::default());
    app.proxies.proxies.remove("线路 254");
    app.proxies.proxies.get_mut("线路 253").unwrap().delay = Some(0);
    let after = TrayMenuSnapshot::from_app(&app);
    let nodes = &after.groups.groups[0].nodes;
    for i in [0, 256] {
        assert_eq!(
            before.groups.groups[0].nodes[i].label,
            "线路 255  (65535 ms)"
        );
        assert!(nodes[i].selected);
        assert_eq!(nodes[i].label, "线路 255");
    }
    assert_eq!(nodes[1].label, "线路 254");
    assert_eq!(nodes[2].label, "线路 253");
    assert_eq!(nodes[3].label, "线路 252  (65535 ms)");
}

#[test]
fn dense_menu_preserves_distinct_targets_across_the_compact_index_limit() {
    let mut app = AppState::default();
    let key = |i| format!("https://example.invalid/line/{i}");
    for i in 1..=150 {
        app.proxies.proxies.insert(
            key(i),
            ProxyNode {
                delay: Some(i),
                ..Default::default()
            },
        );
    }
    let limit = usize::from(u16::MAX);
    for len in [limit, limit + 1] {
        let mut names = vec![String::new(); len];
        names[0] = key(99);
        names[len - 2] = key(1);
        names[len - 1] = key(99);
        app.proxies.proxies.insert(
            "PROXY".into(),
            ProxyNode {
                name: "PROXY".into(),
                proxy_type: "Selector".into(),
                now: Some(key(99)),
                all: Some(names),
                ..Default::default()
            },
        );
        let snapshot = TrayMenuSnapshot::from_app(&app);
        let nodes = &snapshot.groups.groups[0].nodes;
        assert_eq!(nodes.len(), len);
        assert_eq!(nodes[0], nodes[len - 1]);
        assert_eq!(nodes[0].name, key(99));
        assert!(nodes[0].selected);
        assert_eq!(nodes[0].label, "https://example.invalid  (99 ms)");
        assert_eq!(nodes[len - 2].name, key(1));
        assert!(!nodes[len - 2].selected);
        assert_eq!(nodes[len - 2].label, "https://example.invalid  (1 ms)");
        assert!(nodes[1].label.is_empty());
    }
}

#[test]
fn restoration_takes_precedence_over_core_upgrade_only_for_restart() {
    use meowoo_model::{AppUpdateStatus, CoreStatus, PreUpgradeCore, UpdateRestore, UpgradeStage};
    let mut app = AppState::default();
    app.core_status = CoreStatus::Upgrading {
        previous: PreUpgradeCore::Alive(Default::default()),
        from_version: "0.30.0".into(),
        to_version: "0.31.0".into(),
        stage: UpgradeStage::Downloading,
    };
    app.app_update = AppUpdateStatus::ReadyToRestart {
        version: "0.10.1".into(),
        release_url: String::new(),
        notes: None,
    };
    for (restore, title) in [
        (UpdateRestore::Idle, "内核更新完成后可重启应用"),
        (UpdateRestore::WaitingForPort, "代理恢复后可重启应用"),
    ] {
        app.update_restore = restore;
        let item = TrayMenuSnapshot::from_app(&app).update;
        assert_eq!(item.title, title);
        assert!(!item.enabled);
    }
    app.app_update = AppUpdateStatus::Idle;
    assert!(TrayMenuSnapshot::from_app(&app).update.enabled);
}

#[test]
fn returned_template_buffers_are_independent_even_when_dimensions_match() {
    for presentation in [
        StatusBarPresentation::Inactive,
        StatusBarPresentation::from_rates(true, u64::MAX, 0),
    ] {
        let mut first = rasterize_status_bar_icon(&presentation);
        let second = rasterize_status_bar_icon(&presentation);
        assert_ne!(first.rgba.as_ptr(), second.rgba.as_ptr());
        first.rgba.fill(255);
        assert_eq!(second, rasterize_status_bar_icon(&presentation));
    }
}

#[test]
fn first_presentation_change_never_masks_later_structure_changes() {
    use meowoo_tray::{
        ProxyMenuSyncAction::*, TrayProxyGroupItem, TrayProxyGroupsSnapshot, TrayProxyNodeItem,
    };
    let mut old = TrayProxyGroupsSnapshot::default();
    let mut other_scope = old.clone();
    other_scope.subscription_id = Some("other".into());
    assert!(!old.has_same_structure(&other_scope));
    assert_eq!(old.diff_action(&other_scope, true), Noop);
    for group in ["a", "b", "c"] {
        old.groups.push(TrayProxyGroupItem {
            name: group.to_owned(),
            title: "hidden".into(),
            nodes: (0..4)
                .map(|i| TrayProxyNodeItem {
                    name: format!("{group}{i}"),
                    label: "hidden".into(),
                    selected: i == 0,
                })
                .collect(),
        });
    }
    for group in 0..3 {
        for index in 0..4 {
            let mut new = old.clone();
            new.groups[group].nodes[index].label.push('!');
            assert!(old.has_same_structure(&new));
            assert_eq!(old.diff_action(&new, false), UpdateInPlace);
            for target_group in group..3 {
                let mut reordered = new.clone();
                reordered.groups[target_group].nodes.swap(2, 3);
                for force in [false, true] {
                    assert_eq!(old.diff_action(&reordered, force), Rebuild);
                }
                assert!(!old.has_same_structure(&reordered));
            }
        }
    }
}

#[test]
fn clipped_strokes_match_original_pixel_centers_in_both_rows() {
    fn mix(hash: u64, n: u64) -> u64 {
        (hash ^ n).wrapping_mul(0x100000001b3)
    }
    let seed = 0xcbf29ce484222325;
    let mut fingerprint = seed;
    for idle in [true, false] {
        for x in [0, 1, 2, 7, 10, 11, 23, 50, 83, 137, 192, 199] {
            for glyph in "0123456789.BKMG↑↓".chars() {
                let text = format!("{glyph}{}", ".".repeat(x % 11));
                let gap = " ".repeat(6 + x / 11);
                for (up, down) in [(text.clone(), gap.clone()), (gap, text)] {
                    let bitmap = rasterize_status_bar_icon(&StatusBarPresentation::Active {
                        up,
                        down,
                        idle,
                    });
                    let pixels = bitmap
                        .rgba
                        .into_iter()
                        .fold(seed, |h, b| mix(h, u64::from(b)));
                    fingerprint = mix(fingerprint, pixels);
                }
            }
        }
    }
    // 548a3715, 816 full RGBA bitmaps.
    assert_eq!(fingerprint, 17617864546837038661);
}
