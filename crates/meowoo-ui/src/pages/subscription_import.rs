use std::path::Path;

use meowoo_model::{
    OutboundMode, Page, RegionFilter, SubscriptionSourceInputKind, SystemProxyState, ToastLevel,
    UiCommand,
};
use rune::{Cursor, El, FileDialogOptions, Icon, TextEdit, Tx, col, el, icon, row, text};

use crate::icons;
use crate::state::UiState;
use crate::theme::{Palette, mono, sans};
use crate::widgets::{
    button_ghost, button_primary, button_primary_busy, button_tonal, shimmer_bar, themed_text_input,
};

pub(super) fn reveal_button(edit: &TextEdit, editing: bool, p: &Palette) -> El {
    button_ghost(
        if editing {
            "sub-edit-reveal"
        } else {
            "sub-reveal"
        },
        None,
        if edit.is_revealed() {
            "隐藏"
        } else {
            "显示"
        },
        false,
        false,
        p,
        move |st| {
            let editor = if editing {
                &mut st.subscriptions.edit_source
            } else {
                &mut st.subscriptions.source_edit
            };
            editor.set_revealed(!editor.is_revealed());
        },
    )
}

pub(crate) fn import_file(st: &mut UiState, path: &Path) {
    if st.saving_subscription() {
        return;
    }
    let Some(source) = path.to_str() else {
        st.subscriptions.import_error = Some("文件路径编码无效，请重新选择文件。".into());
        return;
    };
    st.set_import_source(source);
    st.preview_subscription();
}

fn choose_file(_: &mut UiState, tx: &mut Tx) {
    let options = FileDialogOptions {
        title: "选择订阅配置文件".into(),
        ..Default::default()
    }
    .filter("YAML 配置或节点列表", &["yaml", "yml", "txt", "conf"]);
    tx.open_file(options, |st: &mut UiState, result, _| match result {
        Ok(Some(path)) => import_file(st, &path),
        Ok(None) => {}
        Err(_) => {
            st.subscriptions.import_error = Some("无法打开文件选择器，请检查文件访问权限。".into())
        }
    });
}

fn source_button(
    key: &'static str,
    glyph: &'static Icon,
    label: &'static str,
    p: &Palette,
    action: impl Fn(&mut UiState, &mut Tx) + 'static,
) -> El {
    row()
        .key(key)
        .h(28.0)
        .px(8.0)
        .gap(5.0)
        .items_center()
        .radius(7.0)
        .hover(p.nav_hover)
        .cursor(Cursor::Pointer)
        .on_press_tx(action)
        .child(icon(glyph, 14.0).color(p.ink2))
        .child(text(label).font(sans(12.0, 500.0)).color(p.ink2))
}

pub(super) fn form(s: &UiState, p: &Palette, empty: bool) -> El {
    let input_key = if empty { "pe-url-in" } else { "sub-url-in" };
    let preview_key = if empty { "pe-add-btn" } else { "sub-save" };
    let error_key = if empty { "pe-msg" } else { "sub-add-error" };
    let mut body = col()
        .key(if empty { "pe-form" } else { "sub-add-form" })
        .w_full()
        .gap(8.0);
    if !empty {
        body = body
            .px(18.0)
            .py(14.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], p.line);
    }
    if s.saving_subscription() {
        return body
            .child(text("正在保存订阅…").font(sans(12.0, 500.0)).color(p.ink2))
            .child(shimmer_bar("sub-save-progress", p));
    }

    let error = s.subscriptions.import_error.as_deref();
    let mut source = themed_text_input(&s.subscriptions.source_edit, mono(12.0, 400.0), p)
        .key(input_key)
        .grow(1.0)
        .min_w(0.0)
        .placeholder("订阅链接、节点链接、YAML 或路径", p.ink3)
        .on_edit(|st: &mut UiState| &mut st.subscriptions.source_edit)
        .on_input_paste(|st: &mut UiState, clip, _| {
            if clip.text().contains('\n') {
                st.set_import_source(clip.text());
                true
            } else {
                false
            }
        })
        .on_input_change(|st: &mut UiState, _| st.invalidate_subscription_preview())
        .on_submit(|st: &mut UiState, _| st.preview_subscription());
    let multiline = s.subscriptions.source_edit.text.contains('\n');
    if !multiline {
        source = source.single_line();
    } else {
        source = source.max_h(if s.subscriptions.source_edit.is_revealed() {
            64.0
        } else {
            24.0
        });
    }
    let field = row()
        .key(if empty {
            "pe-field"
        } else {
            "sub-source-field"
        })
        .h(if multiline && s.subscriptions.source_edit.is_revealed() {
            72.0
        } else {
            34.0
        })
        .grow(1.0)
        .min_w(0.0)
        .pl(10.0)
        .pr(3.0)
        .gap(4.0)
        .items_center()
        .radius(8.0)
        .clip_rounded(8.0)
        .fill(p.field_bg)
        .border(1.0, if error.is_some() { p.bad } else { p.field_line })
        .focus_within_ring(2.5, 1.0, p.focus_ring_color())
        .child(source)
        .child(reveal_button(&s.subscriptions.source_edit, false, p));
    let mut inputs = row().w_full().gap(8.0).items_center();
    if !empty || s.subscriptions.preview.is_some() {
        inputs = inputs.child(
            el().w(140.0)
                .h(34.0)
                .px(10.0)
                .radius(8.0)
                .fill(p.field_bg)
                .border(1.0, p.field_line)
                .focus_within_ring(2.5, 1.0, p.focus_ring_color())
                .items_center()
                .child(
                    themed_text_input(&s.subscriptions.name_edit, sans(12.0, 400.0), p)
                        .key("sub-name-in")
                        .single_line()
                        .w_full()
                        .min_w(0.0)
                        .placeholder("名称（自动命名）", p.ink3)
                        .on_edit(|st: &mut UiState| &mut st.subscriptions.name_edit)
                        .on_input_paste(move |st: &mut UiState, clip, tx| {
                            if meowoo_model::settings::subscription_name_contains_source(
                                clip.text(),
                            ) {
                                st.set_import_source(clip.text());
                                tx.focus(input_key, false);
                                return true;
                            }
                            false
                        })
                        .on_input_change(|st: &mut UiState, _| st.subscriptions.import_error = None)
                        .on_submit(|st: &mut UiState, _| st.preview_subscription()),
                ),
        );
    }
    inputs = inputs.child(field);
    if s.subscriptions.preview.is_none() {
        inputs = inputs.child(
            if s.subscriptions.importing {
                button_primary_busy(
                    preview_key,
                    &icons::REFRESH,
                    "校验中…",
                    true,
                    false,
                    p,
                    |_| {},
                )
            } else {
                button_primary(preview_key, None, "预览", p, UiState::preview_subscription)
            }
            .h(34.0),
        );
    }
    body = body.child(inputs);
    if let Some(error) = error {
        body = body.child(
            text(error)
                .key(error_key)
                .w_full()
                .wrap()
                .font(sans(11.5, 500.0).lh(16.0))
                .color(p.bad_ink),
        );
    } else if s.subscriptions.importing {
        body = body.child(shimmer_bar(
            if empty {
                "pe-import-shimmer"
            } else {
                "sub-import-shimmer"
            },
            p,
        ));
    }

    let mut actions = row().w_full().items_center().gap(4.0);
    if let Some(preview) = &s.subscriptions.preview {
        let name = s.subscriptions.name_edit.text.trim();
        let label = if meowoo_model::settings::subscription_name_contains_source(name) {
            "请修改名称".to_owned()
        } else {
            s.app.settings.unique_subscription_name(if name.is_empty() {
                &preview.suggested_name
            } else {
                name
            })
        };
        let origin = match preview.kind {
            SubscriptionSourceInputKind::RemoteUrl => {
                format!("远程订阅 · {}", preview.source_label)
            }
            SubscriptionSourceInputKind::LocalPath => {
                format!("本地文件 · {}", preview.source_label)
            }
            _ => preview.source_label.clone(),
        };
        let current = current_name(s);
        body = body.child(
            col()
                .key("sub-preview")
                .w_full()
                .padding(12.0)
                .gap(5.0)
                .radius(9.0)
                .fill(p.accent_soft)
                .border(1.0, p.step_line)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .items_center()
                        .child(
                            text(label)
                                .key("sub-preview-name")
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate_middle()
                                .font(sans(13.0, 600.0))
                                .color(p.ink),
                        )
                        .child(
                            text(format!("{} 个节点", preview.node_count))
                                .key("sub-preview-count")
                                .font(sans(12.0, 500.0))
                                .color(p.accent_text),
                        ),
                )
                .child(
                    text(origin)
                        .key("sub-preview-source")
                        .w_full()
                        .truncate_middle()
                        .font(sans(12.0, 400.0))
                        .color(p.ink2),
                )
                .child(
                    text(format!(
                        "仅导入会保留「{current}」。启用会切换配置，系统代理和 TUN 开关保持不变。"
                    ))
                    .w_full()
                    .wrap()
                    .font(sans(11.5, 400.0).lh(17.0))
                    .color(p.ink2),
                ),
        );
        actions = actions.child(button_ghost(
            "sub-retry-preview",
            None,
            "重新预览",
            false,
            false,
            p,
            |st| {
                st.invalidate_subscription_preview();
                st.preview_subscription();
            },
        ));
    } else {
        actions = actions
            .child(source_button(
                if empty {
                    "pe-import-file"
                } else {
                    "sub-import-file"
                },
                &icons::FILE,
                "选择文件",
                p,
                choose_file,
            ))
            .child(source_button(
                if empty { "pe-paste" } else { "sub-paste" },
                &icons::CLIPBOARD,
                "从剪贴板粘贴",
                p,
                move |_, tx| {
                    tx.read_clipboard(move |st: &mut UiState, clip, tx| {
                        if clip.text().trim().is_empty() {
                            st.subscriptions.import_error = Some("剪贴板里没有内容".into());
                        } else {
                            st.set_import_source(clip.text());
                        }
                        tx.focus(input_key, false);
                    });
                },
            ))
            .child(text("也可拖入文件").font(sans(11.5, 400.0)).color(p.ink3));
    }
    actions = actions.child(el().grow(1.0));
    if !empty || !s.subscriptions.source_edit.text.is_empty() {
        actions = actions.child(button_ghost(
            "sub-cancel",
            None,
            "取消",
            false,
            false,
            p,
            UiState::cancel_subscription_import,
        ));
    }
    if s.subscriptions.preview.is_some() {
        actions = actions
            .child(button_tonal("sub-import-only", None, "仅导入", p, |st| {
                st.confirm_subscription(false)
            }))
            .child(button_primary(
                "sub-import-activate",
                None,
                "导入并启用",
                p,
                |st| st.confirm_subscription(true),
            ));
    }
    body.child(actions)
}

pub(super) fn current_name(s: &UiState) -> String {
    s.app.active_subscription().map_or_else(
        || "默认配置".into(),
        |sub| s.app.settings.subscription_label(sub),
    )
}

fn takeover_status(s: &UiState) -> &'static str {
    if s.app.update_restore.is_active() || s.subscriptions.proxy_pending {
        return "正在确认系统代理状态…";
    }
    if !s.app.core_status.is_running() {
        return "内核尚未就绪，暂时无法通过 Meowoo 转发流量。";
    }
    let tun = s.app.tun_status.is_active();
    match (&s.app.system_proxy, tun) {
        (SystemProxyState::Ours { .. }, true) => "系统代理和 TUN 已开启",
        (SystemProxyState::Ours { .. }, false) => "已接管系统代理 · TUN 未开启",
        (SystemProxyState::OtherApp { .. }, true) => "TUN 已开启 · 系统代理由其他应用管理",
        (SystemProxyState::Off, true) => "TUN 已开启 · 系统代理未开启",
        (SystemProxyState::OtherApp { .. }, false) => "系统代理由其他应用管理 · TUN 未开启",
        (SystemProxyState::Off, false) => "尚未接管系统流量 · 系统代理和 TUN 均未开启",
    }
}

pub(super) fn success(s: &UiState, p: &Palette) -> Option<El> {
    let id = s.subscriptions.imported_id.as_ref()?;
    let sub = s
        .app
        .settings
        .subscriptions
        .iter()
        .find(|sub| &sub.id == id)?;
    let active = s.app.settings.active_subscription_id.as_ref() == Some(id);
    let label = s.app.settings.subscription_label(sub);
    let title = if s.subscriptions.switch_pending {
        format!("已导入「{label}」 · 正在切换配置…")
    } else if active {
        format!("已导入并启用「{label}」")
    } else {
        format!("已导入「{label}」 · 正在使用「{}」", current_name(s))
    };
    let mut actions = row().w_full().gap(8.0).items_center();
    let mut explanation = None;
    if s.subscriptions.switch_pending {
        actions = actions.child(shimmer_bar("sub-switch-progress", p));
    } else if active {
        if s.app.proxies.leaf_node_count() > 0 {
            actions = actions.child(source_button(
                "sub-pick-node",
                &icons::PROXIES_LG,
                "选节点",
                p,
                |st, tx| {
                    st.proxy.region = RegionFilter::All;
                    st.proxy.search.clear();
                    st.go(Page::Proxies);
                    tx.scroll_center_in("content-scroll", "px-groups-card");
                },
            ));
        }
        if s.app.core_status.is_running()
            && !s.app.update_restore.is_active()
            && !s.subscriptions.proxy_pending
        {
            explanation = Some(match s.app.mode {
                OutboundMode::Direct => {
                    "当前为直连模式，开启系统代理后流量仍将直连。可在首页更换模式。"
                }
                _ if s.app.tun_status.is_active() => {
                    "TUN 已接管匹配的网络流量，无需额外开启系统代理。"
                }
                _ if s.app.system_proxy.is_ours() => {
                    "遵循系统代理的应用已将流量交给 Meowoo 按当前模式处理。"
                }
                _ => "开启后，遵循系统代理的应用会将流量交给 Meowoo，按当前模式分流。",
            });
        }
        if explanation.is_some()
            && !s.app.system_proxy.is_ours()
            && !s.app.tun_status.is_active()
            && s.app.sysproxy_takeover.is_none()
        {
            actions = actions.child(button_primary(
                "sub-enable-proxy",
                None,
                "开启系统代理",
                p,
                |st| {
                    if !st.app.system_proxy.is_ours() && !st.dispatch(UiCommand::ToggleSystemProxy)
                    {
                        st.show_toast(ToastLevel::Error, "无法连接后台，请重试。", None);
                    }
                },
            ));
        }
    } else {
        let id = id.clone();
        actions = actions.child(button_tonal(
            "sub-enable",
            None,
            "启用此订阅",
            p,
            move |st| {
                if !st.dispatch(UiCommand::SwitchSubscription(id.clone())) {
                    st.show_toast(ToastLevel::Error, "无法连接后台，请重试。", None);
                }
            },
        ));
    }
    actions = actions.child(el().grow(1.0)).child(button_ghost(
        "sub-done",
        None,
        "完成",
        false,
        false,
        p,
        |st| st.subscriptions.imported_id = None,
    ));
    let mut card = col()
        .key("sub-success")
        .w_full()
        .padding(14.0)
        .gap(7.0)
        .radius(10.0)
        .fill(p.good_soft)
        .child(
            text(title)
                .key("sub-success-title")
                .w_full()
                .truncate_middle()
                .font(sans(13.0, 600.0))
                .color(p.good_ink),
        )
        .child(
            text(takeover_status(s))
                .key("sub-takeover-status")
                .w_full()
                .wrap()
                .font(sans(12.0, 400.0))
                .color(p.ink2),
        );
    if let Some(hint) = explanation {
        card = card.child(
            text(hint)
                .key("sub-takeover-hint")
                .w_full()
                .wrap()
                .font(sans(12.0, 400.0))
                .color(p.ink2),
        );
    }
    Some(card.child(actions))
}
