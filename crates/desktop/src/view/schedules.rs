use super::{Chrome, ScrollBarExt, State, Theme, action_button, icon_button, sidebar};
use crate::{
    i18n::{Lang, tr, trf},
    icons,
    schedules::{
        Badge, CadencePreset, Details, DetailsTab, Fields, FormMenu, FormMode, HostedSchedule,
        ScheduleForm, ScheduleKey, ScheduleList, Segment, cadence_label, inspect_fields,
        log_fields, relative_time, resolve_target, row_title_in,
    },
    theme::{kit, type_scale},
};
use paseo_protocol::{ScheduleIsolation, ScheduleTarget};
use rune::{El, ScrollSpec, col, icon, row, spacer, text};
use rune_kit::{Dialog, Menu, MenuItem, SegmentedControl, TextArea, TextInput};

pub(crate) fn schedules_pane(s: &State, t: &Theme, chrome: Chrome) -> El {
    let mut layer = Vec::new();
    let lang = s.settings.lang();
    let model = &s.schedules;
    let active = model.segment == Segment::Active;
    let tabs = SegmentedControl::new(&["Active", "Ended"], Some(usize::from(!active)))
        .fit()
        .label("Schedules")
        .on_pick(|s: &mut State, i, _| {
            s.schedules_set_segment(if i == 0 {
                Segment::Active
            } else {
                Segment::Ended
            })
        })
        .build(&kit(t.dark))
        .key("schedules-tabs");
    let mut header = row()
        .w_full()
        .h(56.)
        .center_y()
        .gap(12.)
        .pr(chrome.content_end(20.))
        .pl(if s.sidebar_visible() {
            20.
        } else {
            chrome.content_start()
        })
        .window_drag()
        .border_sides([0., 0., 1., 0.], t.border);
    if !s.sidebar_visible() {
        header.push_child(sidebar::sidebar_toggle(s, t));
        header.push_child(sidebar::connection_status(s, t));
    }
    let header = header
        .child(
            text("Schedules")
                .role("heading")
                .font(type_scale::base_medium())
                .color(t.foreground),
        )
        .children((model.hosts.len() > 1).then(|| host_filter(s, t, &mut layer)))
        .child(tabs)
        .child(spacer())
        .child(new_button("schedules-new", "+ New schedule", t));
    let now = model.scene_now_ms.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64
    });
    let center = col().grow(1.).w_full().center().gap(12.);
    let heading = |label: &str| {
        text(label.to_owned())
            .font(type_scale::base_medium())
            .color(t.foreground)
    };
    let mut loaded = false;
    let mut loading = false;
    let mut warnings = Vec::new();
    for host in model.hosts.values() {
        match &host.list {
            ScheduleList::Loaded(_) => loaded = true,
            ScheduleList::Failed(_) => warnings.push(trf(
                lang,
                "{0}: スケジュールを読み込めませんでした",
                &[&host.name],
            )),
            ScheduleList::Offline => {}
            ScheduleList::Connecting | ScheduleList::NotLoaded | ScheduleList::Loading => {
                loading = true;
                warnings.push(trf(lang, "{0}: 接続中", &[&host.name]));
            }
        }
    }
    let body = if !loaded && (loading || model.hosts.is_empty()) {
        center.child(heading(tr(lang, "読み込み中...")))
    } else if !loaded {
        center
            .child(heading(tr(lang, "スケジュールを読み込めません")))
            .child(action_button(
                "schedules-retry",
                tr(lang, "もう一度試す"),
                tr(lang, "もう一度試す"),
                true,
                t.surface3,
                t.foreground,
                |s, _| s.schedules_refresh(),
            ))
    } else {
        let rows = model.rows(now);
        if rows.is_empty() {
            let empty = center.child(icon(&icons::CALENDAR_CLOCK, 36.).color(t.foreground_muted));
            if active {
                empty
                    .child(heading(tr(lang, "アクティブなスケジュールはありません")))
                    .child(
                        text(tr(
                            lang,
                            "スケジュールを設定すると、エージェントを定期的に実行できます。",
                        ))
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                    )
                    .child(new_button(
                        "schedules-empty-new",
                        tr(lang, "新しいスケジュール"),
                        t,
                    ))
            } else {
                empty.child(heading(tr(lang, "終了したスケジュールはありません")))
            }
        } else {
            col()
                .key("schedules-list")
                .w_full()
                .grow(1.)
                .shrink()
                .min_h(0.)
                .px(16.)
                .py(10.)
                .scroll(ScrollSpec::default())
                .children(
                    rows.into_iter()
                        .map(|r| schedule_row(s, r, now, t, &mut layer)),
                )
                .with_scroll_bar(t)
        }
    };
    if let Some(r) = model.pending_delete.as_ref().and_then(|id| model.get(id)) {
        Dialog::new("schedule-delete", delete_label(lang, &r.target))
            .open(true)
            .fit()
            .width(440.)
            .child(
                text(trf(
                    lang,
                    "「{0}」を削除しますか？この操作は取り消せません。",
                    &[row_title_in(lang, r)],
                ))
                .wrap()
                .w_full()
                .color(t.foreground),
            )
            .footer(
                row()
                    .gap(8.)
                    .child(action_button(
                        "schedule-cancel-delete",
                        tr(lang, "キャンセル"),
                        tr(lang, "キャンセル"),
                        true,
                        t.surface3,
                        t.foreground,
                        |s, _| s.schedules_cancel_delete(),
                    ))
                    .child(action_button(
                        "schedule-confirm-delete",
                        tr(lang, "削除する"),
                        tr(lang, "削除する"),
                        true,
                        t.destructive,
                        rune::Color::WHITE,
                        |s, _| s.schedules_confirm_delete(),
                    )),
            )
            .on_close(State::schedules_cancel_delete)
            .build(&kit(t.dark), &mut layer);
    }
    if let Some(details) = &model.details {
        details_dialog(lang, details, now, t, &mut layer);
    }
    if let Some(f) = &model.form {
        form_dialog(s, f, t, &mut layer);
    }
    col()
        .key("schedules-pane")
        .role("region")
        .label("Schedules")
        .grow(1.)
        .shrink()
        .min_w(0.)
        .h_full()
        .fill(t.surface0)
        .child(header)
        .children(model.error.as_ref().map(|e| error(lang, e, t)))
        .children((loaded && !warnings.is_empty()).then(|| {
            text(warnings.join("\n"))
                .key("schedules-host-errors")
                .wrap()
                .w_full()
                .padding(10.)
                .color(t.status_warning)
                .fill(t.status_warning_tint)
        }))
        .child(body)
        .children(layer)
}

fn delete_label(lang: Lang, target: &ScheduleTarget) -> &'static str {
    if matches!(target, ScheduleTarget::Agent { .. }) {
        tr(lang, "ハートビートを削除")
    } else {
        tr(lang, "スケジュールを削除")
    }
}

fn error(lang: Lang, message: &str, t: &Theme) -> El {
    let message = match message {
        "Daemon disconnected" => tr(lang, "デーモンとの接続が切れました"),
        _ => message,
    };
    text(message.to_owned())
        .wrap()
        .w_full()
        .padding(10.)
        .color(t.status_danger)
        .fill(t.status_danger_tint)
}
fn new_button(key: &str, label: &str, t: &Theme) -> El {
    action_button(
        key,
        label,
        label,
        true,
        t.accent,
        t.accent_foreground,
        |s, _| s.schedules_open_create(),
    )
}
fn host_filter(s: &State, t: &Theme, layer: &mut Vec<El>) -> El {
    let lang = s.settings.lang();
    let model = &s.schedules;
    let selected = model.filter.as_ref().and_then(|id| model.hosts.get(id));
    let trigger = row()
        .key("schedules-host-filter-trigger")
        .role("button")
        .label(tr(lang, "ホストで絞り込む"))
        .focusable(true)
        .h(32.)
        .px(10.)
        .center_y()
        .gap(6.)
        .radius(6.)
        .fill(t.surface1)
        .hover_fill(t.surface_hover)
        .child(
            text(
                selected.map_or_else(|| tr(lang, "すべてのホスト").to_owned(), |h| h.name.clone()),
            )
            .font(type_scale::base())
            .color(t.foreground)
            .max_w(150.)
            .truncate(),
        )
        .child(icon(&icons::CHEVRON_DOWN, 14.).color(t.foreground_muted))
        .on_press(|s: &mut State| {
            s.schedules.host_filter_open = !s.schedules.host_filter_open;
            s.schedules.open_row_menu = None;
        });
    let mut menu = Menu::new("schedules-host-filter")
        .trigger(trigger)
        .open(model.host_filter_open)
        .min_width(190.);
    let options = std::iter::once((None, tr(lang, "すべてのホスト"))).chain(
        model
            .hosts
            .iter()
            .map(|(id, h)| (Some(id.clone()), h.name.as_str())),
    );
    for (i, (id, name)) in options.enumerate() {
        menu = menu.item(
            MenuItem::new(name.to_owned())
                .key(format!("schedules-host-filter-{i}"))
                .checked(model.filter == id)
                .on_select(move |s: &mut State| {
                    s.schedules.filter = id.clone();
                    s.schedules.host_filter_open = false;
                }),
        );
    }
    menu.on_close(|s: &mut State| s.schedules.host_filter_open = false)
        .build(&kit(t.dark), layer)
}

fn schedule_row(
    s: &State,
    hosted: HostedSchedule<'_>,
    now: i64,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let lang = s.settings.lang();
    let r = hosted.summary;
    let heartbeat = matches!(r.target, ScheduleTarget::Agent { .. });
    let busy = s.schedules.busy.contains(&hosted.key);
    let badge = hosted.badge;
    let multi = s.schedules.hosts.len() > 1;
    let (target, provider) = resolve_target(s, &hosted.key.server_id, r);
    let row_key = if multi {
        format!("{}:{}", hosted.key.server_id, r.id)
    } else {
        r.id.clone()
    };
    let (status, ink, fill) = match badge {
        Badge::Active => (
            tr(lang, "アクティブ"),
            t.status_success,
            t.status_success_tint,
        ),
        Badge::Paused => (
            tr(lang, "一時停止"),
            t.status_warning,
            t.status_warning_tint,
        ),
        Badge::Finished => (tr(lang, "完了しました"), t.foreground_muted, t.surface3),
        Badge::Expired => (tr(lang, "期限切れ"), t.status_danger, t.status_danger_tint),
        Badge::TargetGone => (tr(lang, "対象なし"), t.status_danger, t.status_danger_tint),
    };
    let mut details = vec![
        if multi {
            hosted.server_name.to_owned()
        } else {
            target.clone()
        },
        cadence_label(&r.cadence),
        trf(
            lang,
            "作成: {0}",
            &[&relative_time(lang, &r.created_at, now)],
        ),
        r.last_run_at.0.as_deref().map_or_else(
            || tr(lang, "未実行").into(),
            |at| trf(lang, "前回の実行: {0}", &[&relative_time(lang, at, now)]),
        ),
    ];
    if badge == Badge::Active
        && let Some(at) = &r.next_run_at.0
    {
        details.push(trf(
            lang,
            "次回の実行: {0}",
            &[&relative_time(lang, at, now)],
        ));
    }
    let id = hosted.key.clone();
    let open = s.schedules.open_row_menu.as_ref() == Some(&id);
    let trigger = icon_button(
        format!("schedule-kebab-{row_key}"),
        &icons::ELLIPSIS,
        tr(
            lang,
            if heartbeat {
                "ハートビートの操作"
            } else {
                "スケジュールの操作"
            },
        ),
        30.,
        16.,
        t.foreground_muted,
        t,
    )
    .disabled(busy)
    .focusable(!busy)
    .on_press(move |s: &mut State| s.schedules.open_row_menu = (!open).then(|| id.clone()));
    let item = |key: &str, label: String, action: fn(&mut State, &ScheduleKey)| {
        let id = hosted.key.clone();
        MenuItem::new(label)
            .key(format!("schedule-menu-{key}-{row_key}"))
            .on_select(move |s: &mut State| {
                s.schedules.open_row_menu = None;
                action(s, &id)
            })
    };
    let mut menu = Menu::new(format!("schedule-menu-{row_key}"))
        .trigger(trigger)
        .open(open && !busy)
        .min_width(190.)
        .item(item("inspect", "Inspect".into(), |s, id| {
            s.schedules_details(id, DetailsTab::Inspect)
        }))
        .item(item("logs", "Logs".into(), |s, id| {
            s.schedules_details(id, DetailsTab::Logs)
        }))
        .item(item(
            "edit",
            tr(
                lang,
                if heartbeat {
                    "ハートビートを編集"
                } else {
                    "スケジュールを編集"
                },
            )
            .into(),
            State::schedules_open_edit,
        ));
    if matches!(r.target, ScheduleTarget::NewAgent { .. }) {
        let paused = badge == Badge::Paused;
        let ended = !matches!(badge, Badge::Paused | Badge::Active);
        let toggle = if paused {
            item("resume", "Resume schedule".into(), State::schedules_resume)
        } else {
            item("pause", "Pause schedule".into(), State::schedules_pause)
        };
        menu = menu.item(toggle.disabled(ended)).item(
            item("run", "Run now".into(), State::schedules_run_now)
                .disabled(ended || s.schedules.running_now.contains(&hosted.key)),
        );
    }
    let kebab = menu
        .item(
            item(
                "delete",
                delete_label(lang, &r.target).into(),
                State::schedules_request_delete,
            )
            .danger(true),
        )
        .on_close(|s: &mut State| s.schedules.open_row_menu = None)
        .build(&kit(t.dark), layer);
    let id = hosted.key.clone();
    let edit = row()
        .key(format!("schedule-row-{row_key}"))
        .role("button")
        .label(trf(
            lang,
            if heartbeat {
                "ハートビート「{0}」を編集"
            } else {
                "スケジュール「{0}」を編集"
            },
            &[row_title_in(lang, r)],
        ))
        .focusable(!busy)
        .disabled(busy)
        .grow(1.)
        .shrink()
        .min_w(0.)
        .center_y()
        .gap(12.)
        .py(14.)
        .children(provider.as_deref().filter(|p| !p.is_empty()).map(|p| {
            crate::plugin_icons::agent_provider_glyph(
                p,
                Some(&hosted.key.server_id),
                16.,
                t.foreground_muted,
            )
        }))
        .child(
            col()
                .grow(1.)
                .shrink()
                .min_w(0.)
                .gap(5.)
                .child(
                    text(row_title_in(lang, r).to_owned())
                        .font(type_scale::base_medium())
                        .color(t.foreground)
                        .w_full()
                        .truncate(),
                )
                .children(multi.then(|| {
                    text(target)
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .w_full()
                        .truncate()
                }))
                .child(
                    text(details.join(" · "))
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .w_full()
                        .truncate(),
                ),
        )
        .child(
            text(status)
                .font(type_scale::sm())
                .color(ink)
                .px(8.)
                .py(4.)
                .radius(10.)
                .fill(fill),
        )
        .on_press(move |s: &mut State| s.schedules_open_edit(&id));
    row()
        .w_full()
        .center_y()
        .gap(10.)
        .px(10.)
        .radius(8.)
        .hover_fill(t.surface_hover)
        .opacity(if busy { 0.5 } else { 1. })
        .child(edit)
        .child(kebab)
}

fn log_row(fields: &Fields, header: bool, t: &Theme) -> El {
    row()
        .w_full()
        .gap(10.)
        .py(8.)
        .border_sides([0., 0., 1., 0.], t.border)
        .children(fields.iter().map(|(name, value)| {
            let label = if header {
                (*name).to_owned()
            } else {
                value.replace(['\r', '\n'], " ")
            };
            let cell = text(label)
                .font(type_scale::sm())
                .color(if header {
                    t.foreground_muted
                } else {
                    t.foreground
                })
                .min_w(0.)
                .shrink()
                .truncate();
            match *name {
                "Run ID" => cell.w(108.),
                "Status" | "Started" => cell.w(82.),
                "Agent" => cell.w(68.),
                _ => cell.w(0.).grow(1.),
            }
        }))
}

fn details_dialog(lang: Lang, details: &Details, now: i64, t: &Theme, layer: &mut Vec<El>) {
    let k = kit(t.dark);
    let logs = details.tab == DetailsTab::Logs;
    let tabs = SegmentedControl::new(&["Inspect", "Logs"], Some(usize::from(logs)))
        .fit()
        .label("Schedule details")
        .on_pick(|s: &mut State, i, _| {
            if let Some(details) = &mut s.schedules.details {
                details.tab = if i == 0 {
                    DetailsTab::Inspect
                } else {
                    DetailsTab::Logs
                };
            }
        })
        .build(&k)
        .key("schedule-details-tabs");
    let fields = |entries: Fields| {
        col()
            .w_full()
            .gap(9.)
            .children(entries.into_iter().map(|(key, value)| {
                row()
                    .w_full()
                    .gap(12.)
                    .child(
                        text(key)
                            .w(144.)
                            .font(type_scale::sm())
                            .color(t.foreground_muted),
                    )
                    .child(
                        text(value)
                            .selectable(logs)
                            .grow(1.)
                            .shrink()
                            .min_w(0.)
                            .wrap()
                            .font(type_scale::sm())
                            .color(t.foreground),
                    )
            }))
    };
    let body = col()
        .key(if logs {
            "schedule-logs"
        } else {
            "schedule-inspect"
        })
        .w_full()
        .shrink()
        .min_h(0.)
        .px(16.)
        .py(16.)
        .gap(16.)
        .scroll(ScrollSpec::default());
    let message = |label| {
        text(label)
            .font(type_scale::base())
            .color(t.foreground_muted)
    };
    let body = match &details.record {
        None => body.child(message(tr(lang, "読み込み中…"))),
        Some(Err(reason)) => body.child(error(lang, reason, t)),
        Some(Ok(record)) if !logs => body.child(fields(inspect_fields(lang, record, now))),
        Some(Ok(record)) if record.runs.is_empty() => {
            body.child(message(tr(lang, "まだ実行されていません")))
        }
        Some(Ok(record)) => {
            let mut table = body.gap(0.);
            for (index, run) in record.runs.iter().enumerate() {
                let cells = log_fields(lang, run, now);
                if index == 0 {
                    table.push_child(log_row(&cells, true, t));
                }
                let id = run.id.clone();
                table.push_child(
                    log_row(&cells, false, t)
                        .key(format!("schedule-run-{id}"))
                        .role("button")
                        .label(format!("Toggle run {id}"))
                        .focusable(true)
                        .hover_fill(t.surface_hover)
                        .on_press(move |s: &mut State| {
                            if let Some(details) = &mut s.schedules.details {
                                details.toggle_run(&id);
                            }
                        }),
                );
                if details.expanded_run.as_ref() == Some(&run.id) {
                    let full = |value: &Option<String>| value.clone().unwrap_or_else(|| "—".into());
                    table.push_child(
                        fields(vec![
                            ("Run ID", run.id.clone()),
                            ("Agent ID", full(&run.agent_id.0)),
                            ("Output", full(&run.output.0)),
                            ("Error", full(&run.error.0)),
                        ])
                        .py(12.)
                        .border_sides([0., 0., 1., 0.], t.border),
                    );
                }
            }
            table
        }
    };
    Dialog::new("schedule-details", "Schedule details")
        .open(true)
        .width(if logs { 800. } else { 560. })
        .fit()
        .child(
            col()
                .w_full()
                .shrink()
                .min_h(0.)
                .child(row().px(16.).child(tabs))
                .child(body.with_scroll_bar(t)),
        )
        .footer(action_button(
            "schedule-details-close",
            "Close",
            "Close",
            true,
            t.surface3,
            t.foreground,
            |s, _| s.schedules.details = None,
        ))
        .on_close(|s: &mut State| s.schedules.details = None)
        .build(&k, layer);
}

fn form_dialog(s: &State, f: &ScheduleForm, t: &Theme, layer: &mut Vec<El>) {
    let k = kit(t.dark);
    let lang = s.settings.lang();
    let create = matches!(f.mode, FormMode::Create);
    let title = if create {
        "New schedule"
    } else if f.existing_agent {
        tr(lang, "ハートビートを編集")
    } else {
        tr(lang, "スケジュールを編集")
    };
    let submit = if create { "Create schedule" } else { "Save" };
    let mut menus = Vec::new();
    let mut body = col()
        .key("schedule-fields")
        .px(16.)
        .pb(16.)
        .w_full()
        .gap(12.)
        .shrink()
        .min_h(0.)
        .scroll(ScrollSpec::default());
    let label = |name: &str| {
        text(name.to_owned())
            .font(type_scale::base_medium())
            .color(t.foreground)
    };
    let field = |name: &str, control: El| {
        col()
            .grow(1.)
            .shrink()
            .min_w(0.)
            .gap(5.)
            .child(label(name))
            .child(control)
    };
    let input = |key: &str,
                 name: &str,
                 placeholder: &str,
                 edit: fn(&mut State) -> &mut rune::TextEdit,
                 value: &rune::TextEdit,
                 set: fn(&mut State, String)| {
        TextInput::new(value)
            .label(name)
            .placeholder(placeholder)
            .width(None)
            .read_only(f.submitting)
            .on_edit(edit)
            .on_change(move |s: &mut State, _| {
                let value = edit(s).text.clone();
                set(s, value)
            })
            .build(&k)
            .key(key)
            .w_full()
    };
    let mut select = |kind: FormMenu, name: &str, current: &str, options: Vec<(String, String)>| {
        let open = f.open_menu == Some(kind);
        let display = options
            .iter()
            .find(|(v, _)| v == current)
            .map_or(current, |(_, l)| l.as_str());
        let trigger = row()
            .key(format!("schedule-{kind:?}"))
            .role("button")
            .label(name.to_owned())
            .focusable(!f.submitting)
            .disabled(f.submitting)
            .w_full()
            .h(32.)
            .center_y()
            .px(10.)
            .gap(6.)
            .radius(6.)
            .fill(t.surface1)
            .hover_fill(t.surface_hover)
            .child(
                text(display.to_owned())
                    .font(type_scale::base())
                    .color(t.foreground)
                    .grow(1.)
                    .shrink()
                    .min_w(0.)
                    .truncate(),
            )
            .child(icon(&icons::CHEVRON_DOWN, 14.).color(t.foreground_muted))
            .on_press(move |s: &mut State| {
                if let Some(f) = &mut s.schedules.form {
                    f.open_menu = (!open).then_some(kind)
                }
            });
        let mut menu = Menu::new(format!("schedule-options-{kind:?}"))
            .label(name.to_owned())
            .trigger(trigger)
            .open(open)
            .min_width(190.);
        for (i, (value, caption)) in options.into_iter().enumerate() {
            menu = menu.item(
                MenuItem::new(caption)
                    .key(format!("schedule-{kind:?}-{i}"))
                    .checked(value == current)
                    .on_select(move |s: &mut State| match kind {
                        FormMenu::Host => s.schedules_set_host(value.clone()),
                        FormMenu::Provider => s.schedules_set_provider(value.clone()),
                        FormMenu::Project => s.schedules_set_cwd(value.clone()),
                        FormMenu::Model => {
                            s.schedules_set_model((!value.is_empty()).then(|| value.clone()))
                        }
                        FormMenu::Mode => {
                            s.schedules_set_mode_id((!value.is_empty()).then(|| value.clone()))
                        }
                        FormMenu::Isolation => s.schedules_set_isolation(if i == 0 {
                            ScheduleIsolation::Local
                        } else {
                            ScheduleIsolation::Worktree
                        }),
                        FormMenu::Cadence => s.schedules_set_cadence_preset(CadencePreset::ALL[i]),
                    }),
            );
        }
        menu.on_close(|s: &mut State| {
            if let Some(f) = &mut s.schedules.form {
                f.open_menu = None
            }
        })
        .build(&k, &mut menus)
    };
    if !f.existing_agent {
        let name = input(
            "schedule-name",
            "Name",
            "Optional",
            |s| &mut s.schedules.name_edit,
            &s.schedules.name_edit,
            State::schedules_set_name,
        );
        let prompt = TextArea::new(&s.schedules.prompt_edit)
            .label("Prompt")
            .placeholder("What should the agent do each run?")
            .width(None)
            .auto_grow(3, 5)
            .return_inserts_newline(true)
            .read_only(f.submitting)
            .on_edit(|s: &mut State| &mut s.schedules.prompt_edit)
            .on_change(|s: &mut State, _| {
                s.schedules_set_prompt(s.schedules.prompt_edit.text.clone())
            })
            .build(&k)
            .key("schedule-prompt")
            .w_full();
        let host = (create && s.schedules.hosts.len() > 1).then(|| {
            let options = s
                .schedules
                .hosts
                .iter()
                .map(|(id, h)| (id.clone(), h.name.clone()))
                .collect();
            field(
                tr(lang, "ホスト"),
                select(
                    FormMenu::Host,
                    tr(lang, "ホスト"),
                    if f.server_id.is_empty() {
                        tr(lang, "ホストを選択")
                    } else {
                        &f.server_id
                    },
                    options,
                ),
            )
        });
        let providers = s.schedules_provider_options();
        let provider = (providers.len() > 1).then(|| {
            let options = providers.into_iter().map(|p| (p.clone(), p)).collect();
            let name = tr(lang, "プロバイダー名");
            field(name, select(FormMenu::Provider, name, &f.provider, options))
        });
        let projects = s
            .schedules_cwd_options()
            .into_iter()
            .map(|p| (p.to_owned(), p.to_owned()))
            .collect();
        let project = select(
            FormMenu::Project,
            "Project",
            if f.cwd.is_empty() {
                "Select project"
            } else {
                &f.cwd
            },
            projects,
        );
        let mut models = vec![(String::new(), "Default".into())];
        let mut modes = models.clone();
        if let Some(c) = s.schedules_catalog() {
            models.extend(c.models.iter().map(|m| (m.id.clone(), m.label.clone())));
            modes.extend(c.modes.iter().map(|m| (m.id.clone(), m.label.clone())));
        }
        let model = select(
            FormMenu::Model,
            "Model",
            f.model.as_deref().unwrap_or_default(),
            models,
        );
        let mode = select(
            FormMenu::Mode,
            "Mode",
            f.mode_id.as_deref().unwrap_or_default(),
            modes,
        );
        let isolation = select(
            FormMenu::Isolation,
            "Isolation",
            if f.isolation == ScheduleIsolation::Local {
                "local"
            } else {
                "worktree"
            },
            vec![
                ("local".into(), "Project directory".into()),
                ("worktree".into(), "New worktree".into()),
            ],
        );
        let archive = f.archive_on_finish;
        let switch = super::settings::switch(
            "schedule-archive",
            "Archive on finish",
            archive,
            f.submitting,
            t,
            move |s| s.schedules_set_archive_on_finish(!archive),
        );
        body = body
            .child(field("Name", name))
            .child(field("Prompt", prompt))
            .children(host)
            .child(field("Project", project))
            .children(provider)
            .child(
                row()
                    .w_full()
                    .gap(12.)
                    .child(field("Model", model))
                    .child(field("Mode", mode)),
            )
            .child(
                row()
                    .w_full()
                    .gap(12.)
                    .child(field("Isolation", isolation))
                    .child(field(
                        "Archive on finish",
                        row().center_y().h(32.).child(switch),
                    )),
            );
    } else if let FormMode::Edit(id) = &f.mode
        && let Some(r) = s.schedules.get(&crate::schedules::ScheduleKey {
            server_id: f.server_id.clone(),
            id: id.clone(),
        })
    {
        body = body.child(field(
            "Target",
            label(&resolve_target(s, &f.server_id, r).0),
        ));
    }
    let presets = CadencePreset::ALL
        .into_iter()
        .map(|p| {
            (
                p.label().into(),
                if p == CadencePreset::Custom {
                    "Custom"
                } else {
                    p.label()
                }
                .into(),
            )
        })
        .collect();
    let cadence = select(
        FormMenu::Cadence,
        "Cadence",
        f.cadence_preset.label(),
        presets,
    );
    let cron = input(
        "schedule-cron",
        "Cron expression",
        "0 9 * * *",
        |s| &mut s.schedules.cron_edit,
        &s.schedules.cron_edit,
        State::schedules_set_cron_expression,
    );
    body = body.child(field(
        "Cadence",
        row()
            .w_full()
            .gap(12.)
            .child(cadence.min_w(200.).shrink())
            .child(cron.min_w(0.).shrink()),
    ));
    if !f.existing_agent {
        body = body.child(field(
            "Max runs",
            input(
                "schedule-max",
                "Max runs",
                "Unlimited",
                |s| &mut s.schedules.max_edit,
                &s.schedules.max_edit,
                State::schedules_set_max_runs,
            ),
        ));
    }
    Dialog::new("schedule-form", title)
        .open(true)
        .width(560.)
        .fit()
        .child(body.with_scroll_bar(t))
        .footer(
            col()
                .w_full()
                .gap(8.)
                .children(f.error.as_ref().map(|e| error(lang, e, t)))
                .child(
                    row()
                        .w_full()
                        .gap(8.)
                        .child(spacer())
                        .child(action_button(
                            "schedule-cancel",
                            "Cancel",
                            "Cancel",
                            !f.submitting,
                            t.surface3,
                            t.foreground,
                            |s, _| s.schedules_form_cancel(),
                        ))
                        .child(action_button(
                            "schedule-submit",
                            submit,
                            submit,
                            !f.submitting,
                            t.accent,
                            t.accent_foreground,
                            |s, _| s.schedules_form_submit(),
                        )),
                ),
        )
        .on_close(State::schedules_form_cancel)
        .build(&k, layer);
    layer.extend(menus);
}
