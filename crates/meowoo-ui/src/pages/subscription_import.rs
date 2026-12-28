use std::path::Path;

use crate::layout::{ElementExt, full_row, inline_row, stack, styled_text};
use meowoo_model::settings::{subscription_name_contains_source, validate_subscription_name};
use meowoo_model::{
    OutboundMode, Page, RegionFilter, SubscriptionKind, SubscriptionMeta,
    SubscriptionSourceInputKind::{LocalPath, RemoteUrl},
    SystemProxyState, UiCommand,
};
use rune::{Cursor, El, FileDialogOptions, Icon, TextEdit, Tx, el, icon};

use crate::icons;
use crate::state::{
    SubscriptionFormErrorField::{Name, Source},
    UiState,
};
use crate::theme::{Palette, mono, sans};
use crate::widgets::{shimmer_bar, themed_text_input};

fn name_input(edit: &TextEdit, key: &str, placeholder: &str, p: &Palette) -> El {
    themed_text_input(edit, sans(12.0, 400.0), p)
        .key(key)
        .single_line()
        .w_full()
        .min_w(0.0)
        .placeholder(placeholder, p.ink3)
}

fn source_input(
    edit: &TextEdit,
    (input_key, reveal_key): (&str, &str),
    hint: impl Into<String>,
    p: &Palette,
    bind: impl Fn(&mut UiState) -> &mut TextEdit + Copy + 'static,
    replace: impl Fn(&mut UiState, &str) + 'static,
) -> (El, El) {
    let input = themed_text_input(edit, mono(12.0, 400.0), p)
        .key(input_key)
        .flexible()
        .placeholder(hint, p.ink3)
        .on_edit(bind)
        .on_input_paste(move |st: &mut UiState, clip, _| {
            let text = clip.text();
            if !text.contains('\n') {
                return false;
            }
            replace(st, text.trim());
            true
        });
    let label = if edit.is_revealed() {
        "隐藏"
    } else {
        "显示"
    };
    let reveal = p.ghost(reveal_key, label, false, move |st| {
        let editor = bind(st);
        editor.set_revealed(!editor.is_revealed());
    });
    (input, reveal)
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

impl Palette {
    fn source_button(&self, key: &str, glyph: &'static Icon, label: &str) -> El {
        inline_row(5.0)
            .key(key)
            .h(28.0)
            .px(8.0)
            .radius(7.0)
            .hover(self.nav_hover)
            .cursor(Cursor::Pointer)
            .child(icon(glyph, 14.0).color(self.ink2))
            .child(self.label(label))
    }

    fn import_field(&self, base: El, failed: bool) -> El {
        base.radius(8.0)
            .fill(self.field_bg)
            .border(1.0, if failed { self.bad } else { self.field_line })
            .focus_within_ring(2.5, 1.0, self.focus_ring_color())
            .items_center()
    }
}

fn name_field(edit: &TextEdit, input_key: &'static str, p: &Palette) -> El {
    p.import_field(el(), false).w(140.0).h(34.0).px(10.0).child(
        name_input(edit, "sub-name-in", "名称（自动命名）", p)
            .on_edit(|st: &mut UiState| &mut st.subscriptions.name_edit)
            .on_input_paste(move |st: &mut UiState, clip, tx| {
                if subscription_name_contains_source(clip.text()) {
                    st.set_import_source(clip.text());
                    tx.focus(input_key, false);
                    return true;
                }
                false
            })
            .on_input_change(|st: &mut UiState, _| st.subscriptions.import_error = None)
            .on_submit(|st: &mut UiState, _| st.preview_subscription()),
    )
}

pub(super) fn form(s: &UiState, p: &Palette, empty: bool) -> El {
    let form = &s.subscriptions;
    let key = |onboarding, settings| if empty { onboarding } else { settings };
    let input_key = key("pe-url-in", "sub-url-in");
    let mut body = stack(8.0).key(key("pe-form", "sub-add-form"));
    if !empty {
        body = body.insets(18.0, 14.0).bottom_divider(p);
    }
    if s.saving_subscription() {
        return body
            .child(p.label("正在保存订阅…"))
            .child(shimmer_bar("sub-save-progress", p));
    }

    let error = form.import_error.as_deref();
    let (source, reveal) = source_input(
        &form.source_edit,
        (input_key, "sub-reveal"),
        "订阅链接、节点链接、YAML 或路径",
        p,
        |st| &mut st.subscriptions.source_edit,
        UiState::set_import_source,
    );
    let source = source
        .on_input_change(|st: &mut UiState, _| st.invalidate_subscription_preview())
        .on_submit(|st: &mut UiState, _| st.preview_subscription());
    let multiline = form.source_edit.text.contains('\n');
    let revealed = form.source_edit.is_revealed();
    let source = if multiline {
        source.max_h(if revealed { 64.0 } else { 24.0 })
    } else {
        source.single_line()
    };
    let field = p
        .import_field(inline_row(4.0), error.is_some())
        .key(key("pe-field", "sub-source-field"))
        .h(if multiline && revealed { 72.0 } else { 34.0 })
        .flexible()
        .pl(10.0)
        .pr(3.0)
        .clip_rounded(8.0)
        .children([source, reveal]);
    let mut inputs = full_row(8.0);
    if !empty || form.preview.is_some() {
        inputs.push_child(name_field(&form.name_edit, input_key, p));
    }
    inputs.push_child(field);

    if form.preview.is_none() {
        inputs.push_child(
            p.submit(
                key("pe-add-btn", "sub-save"),
                "预览",
                "校验中…",
                form.importing,
                UiState::preview_subscription,
            )
            .h(34.0),
        );
    }
    body.push_child(inputs);
    if let Some(error) = error {
        body.push_child(
            styled_text(error, sans(11.5, 500.0).lh(16.0), p.bad_ink)
                .key(key("pe-msg", "sub-add-error"))
                .w_full()
                .wrap(),
        );
    } else if form.importing {
        body.push_child(shimmer_bar(
            key("pe-import-shimmer", "sub-import-shimmer"),
            p,
        ));
    }

    let mut actions = full_row(4.0);
    if let Some(preview) = &form.preview {
        let name = form.name_edit.text.trim();
        let label = if subscription_name_contains_source(name) {
            "请修改名称".to_owned()
        } else {
            s.app.settings.unique_subscription_name(if name.is_empty() {
                &preview.suggested_name
            } else {
                name
            })
        };
        let source = &preview.source_label;
        let origin = match preview.kind {
            RemoteUrl => format!("远程订阅 · {source}"),
            LocalPath => format!("本地文件 · {source}"),
            _ => source.clone(),
        };
        let current = current_name(s);
        let help =
            format!("仅导入会保留「{current}」。启用会切换配置，系统代理和 TUN 开关保持不变。");
        let title = full_row(8.0).children([
            styled_text(label, sans(13.0, 600.0), p.ink)
                .key("sub-preview-name")
                .flexible()
                .truncate_middle(),
            p.label(format!("{} 个节点", preview.node_count))
                .color(p.accent_text)
                .key("sub-preview-count"),
        ]);
        body.push_child(
            stack(5.0)
                .key("sub-preview")
                .padding(12.0)
                .radius(9.0)
                .fill(p.accent_soft)
                .border(1.0, p.step_line)
                .children([
                    title,
                    p.detail(origin)
                        .key("sub-preview-source")
                        .w_full()
                        .truncate_middle(),
                    styled_text(help, sans(11.5, 400.0).lh(17.0), p.ink2)
                        .w_full()
                        .wrap(),
                ]),
        );
        actions.push_child(p.ghost("sub-retry-preview", "重新预览", false, |st| {
            st.invalidate_subscription_preview();
            st.preview_subscription();
        }));
    } else {
        let file = key("pe-import-file", "sub-import-file");
        let paste = key("pe-paste", "sub-paste");
        actions.extend_children([
            p.source_button(file, &icons::FILE, "选择文件")
                .on_press_tx(choose_file),
            p.source_button(paste, &icons::CLIPBOARD, "从剪贴板粘贴")
                .on_press_tx(move |_: &mut UiState, tx| {
                    tx.read_clipboard(move |st: &mut UiState, clip, tx| {
                        if clip.text().trim().is_empty() {
                            st.subscriptions.import_error = Some("剪贴板里没有内容".into());
                        } else {
                            st.set_import_source(clip.text());
                        }
                        tx.focus(input_key, false);
                    });
                }),
            p.hint("也可拖入文件"),
        ]);
    }
    actions.push_child(el().grow(1.0));
    if !empty || !form.source_edit.text.is_empty() {
        actions.push_child(p.ghost(
            "sub-cancel",
            "取消",
            false,
            UiState::cancel_subscription_import,
        ));
    }
    if form.preview.is_some() {
        actions.extend_children([
            p.tonal("sub-import-only", "仅导入", |st| {
                st.confirm_subscription(false)
            }),
            p.primary("sub-import-activate", "导入并启用", |st| {
                st.confirm_subscription(true)
            }),
        ]);
    }
    body.child(actions)
}

pub(super) fn edit_form(
    s: &UiState,
    sub: &SubscriptionMeta,
    bottom_divider: bool,
    p: &Palette,
) -> El {
    let edit = &s.subscriptions;
    let error = edit.edit_error.as_ref();
    let field = |target| {
        let failed = error.is_some_and(|(field, _)| *field == target);
        p.input_frame(el(), failed.then_some(3.0))
            .h(32.0)
            .items_center()
    };
    let name_box = field(Name).w(160.0).px(10.0).clip_rounded(7.0).child(
        name_input(&edit.edit_name, "sub-edit-name-in", "订阅名称", p)
            .on_edit(|st: &mut UiState| &mut st.subscriptions.edit_name)
            .on_input_paste(|st: &mut UiState, clip, _| {
                if let Err(message) = validate_subscription_name(clip.text()) {
                    st.subscriptions.edit_error = Some((Name, message.into()));
                    return true;
                }
                false
            })
            .on_input_change(|st: &mut UiState, _| st.subscriptions.edit_error = None)
            .on_submit(|st: &mut UiState, _| st.submit_subscription_edit()),
    );
    let (source, reveal) = source_input(
        &edit.edit_source,
        ("sub-edit-url-in", "sub-edit-reveal"),
        edit_source_placeholder(sub),
        p,
        |st| &mut st.subscriptions.edit_source,
        |st, content| {
            let form = &mut st.subscriptions;
            form.edit_source.set_revealed(false);
            form.edit_source.replace_text(content);
            form.mark_source_edited();
        },
    );
    let source = source
        .single_line()
        .on_input_change(|st: &mut UiState, _| st.subscriptions.mark_source_edited())
        .on_submit(|st: &mut UiState, _| st.submit_subscription_edit());
    let sub_url_box = field(Source).grow(1.0).shrink().child(
        full_row(0.0)
            .h_full()
            .pl(10.0)
            .pr(2.0)
            .clip_rounded(6.0)
            .children([source, reveal]),
    );
    let save_btn = p.submit(
        "sub-edit-save",
        "保存",
        "保存中…",
        edit.edit_saving,
        UiState::submit_subscription_edit,
    );
    let cancel = p.tonal("sub-edit-cancel", "取消", |st| {
        st.subscriptions.close_edit()
    });
    let fields = full_row(10.0).children([name_box, sub_url_box, save_btn, cancel]);
    p.editor_panel(
        ("sub-edit-form", "sub-edit-error"),
        8.0,
        bottom_divider,
        [fields],
        error.map(|(_, message)| message.as_str()),
    )
}

fn edit_source_placeholder(sub: &SubscriptionMeta) -> String {
    use SubscriptionKind::*;
    let label = &sub.source_label;
    match sub.kind {
        Remote if label.is_empty() => "新订阅链接 https://…（留空保持原链接）".into(),
        Remote => format!("新链接，留空保持 {label}"),
        LocalFile if !sub.has_local_source => {
            "留空仅改名，或输入订阅链接 / 节点链接 / 本地 YAML 路径".into()
        }
        LocalFile if label.is_empty() => "新链接或路径（留空保持原文件）".into(),
        LocalFile => format!("新链接或路径，留空保持 {label}"),
    }
}

pub(super) fn current_name(s: &UiState) -> String {
    s.app.active_subscription().map_or_else(
        || "默认配置".into(),
        |sub| s.app.settings.subscription_label(sub),
    )
}

fn takeover_status(s: &UiState) -> (&'static str, Option<&'static str>) {
    use SystemProxyState::{Off, OtherApp, Ours};
    if s.app.update_restore.is_active() || s.subscriptions.proxy_pending {
        return ("正在确认系统代理状态…", None);
    }
    if !s.app.core_status.is_running() {
        return ("内核尚未就绪，暂时无法通过 Meowoo 转发流量。", None);
    }
    let tun = s.app.tun_status.is_active();
    let status = match (&s.app.system_proxy, tun) {
        (Ours { .. }, true) => "系统代理和 TUN 已开启",
        (Ours { .. }, false) => "已接管系统代理 · TUN 未开启",
        (OtherApp { .. }, true) => "TUN 已开启 · 系统代理由其他应用管理",
        (Off, true) => "TUN 已开启 · 系统代理未开启",
        (OtherApp { .. }, false) => "系统代理由其他应用管理 · TUN 未开启",
        (Off, false) => "尚未接管系统流量 · 系统代理和 TUN 均未开启",
    };
    let hint = match s.app.mode {
        OutboundMode::Direct => "当前为直连模式，开启系统代理后流量仍将直连。可在首页更换模式。",
        _ if tun => "TUN 已接管匹配的网络流量，无需额外开启系统代理。",
        _ if s.app.system_proxy.is_ours() => {
            "遵循系统代理的应用已将流量交给 Meowoo 按当前模式处理。"
        }
        _ => "开启后，遵循系统代理的应用会将流量交给 Meowoo，按当前模式分流。",
    };
    (status, Some(hint))
}

pub(super) fn success(s: &UiState, p: &Palette) -> Option<El> {
    let settings = &s.app.settings;
    let id = s.subscriptions.imported_id.as_ref()?;
    let sub = s.subscription(id)?;
    let active = settings.active_subscription_id.as_ref() == Some(id);
    let label = settings.subscription_label(sub);
    let mut actions = full_row(8.0);
    let (status, hint) = takeover_status(s);
    let explanation = hint.filter(|_| active && !s.subscriptions.switch_pending);
    let title = if s.subscriptions.switch_pending {
        actions.push_child(shimmer_bar("sub-switch-progress", p));
        format!("已导入「{label}」 · 正在切换配置…")
    } else if active {
        if crate::state::has_leaf_nodes(&s.app) {
            let pick = p.source_button("sub-pick-node", &icons::PROXIES_LG, "选节点");
            actions.push_child(pick.on_press_tx(|st: &mut UiState, tx| {
                st.proxy.region = RegionFilter::All;
                st.proxy.search.clear();
                st.go(Page::Proxies);
                tx.scroll_center_in("content-scroll", "px-groups-card");
            }));
        }
        if explanation.is_some()
            && !s.app.system_proxy.is_ours()
            && !s.app.tun_status.is_active()
            && s.app.sysproxy_takeover.is_none()
        {
            actions.push_child(p.primary("sub-enable-proxy", "开启系统代理", |st| {
                if !st.app.system_proxy.is_ours() && !st.dispatch(UiCommand::ToggleSystemProxy) {
                    st.submission_failed("无法连接后台，请重试。");
                }
            }));
        }
        format!("已导入并启用「{label}」")
    } else {
        let id = id.clone();
        actions.push_child(p.tonal("sub-enable", "启用此订阅", move |st| {
            if !st.dispatch(UiCommand::SwitchSubscription(id.clone())) {
                st.submission_failed("无法连接后台，请重试。");
            }
        }));
        format!("已导入「{label}」 · 正在使用「{}」", current_name(s))
    };
    actions.extend_children([
        el().grow(1.0),
        p.ghost("sub-done", "完成", false, |st| {
            st.subscriptions.imported_id = None
        }),
    ]);
    let mut card = stack(7.0)
        .key("sub-success")
        .padding(14.0)
        .radius(10.0)
        .fill(p.good_soft)
        .children([
            styled_text(title, sans(13.0, 600.0), p.good_ink)
                .key("sub-success-title")
                .w_full()
                .truncate_middle(),
            p.detail(status).key("sub-takeover-status").w_full().wrap(),
        ]);
    if let Some(hint) = explanation {
        card.push_child(p.detail(hint).key("sub-takeover-hint").w_full().wrap());
    }
    Some(card.child(actions))
}
