use super::{Chrome, State, Theme, action_button, icon_button, sidebar, workspace::provider_icon};
use crate::{
    icons,
    schedules::{
        Badge, CadencePreset, Details, DetailsTab, Fields, FormMenu, FormMode, ScheduleForm,
        ScheduleList, Segment, cadence_label, inspect_fields, log_fields, relative_time, row_target,
        row_title, status_badge,
    },
    theme::{kit, type_scale},
};
use paseo_protocol::{ScheduleIsolation, ScheduleSummary, ScheduleTarget};
use rune::{El, ScrollSpec, col, icon, row, spacer, text};
use rune_kit::{Dialog, Menu, MenuItem, SegmentedControl, TextArea, TextInput};

pub(crate) fn schedules_pane(s: &State, t: &Theme, chrome: Chrome) -> El {
    let mut layer = Vec::new();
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
        .pr(20.)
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
    let body = match &model.list {
        ScheduleList::NotLoaded | ScheduleList::Loading => center.child(heading("Loading...")),
        ScheduleList::Failed(reason) => center
            .child(heading("Unable to load schedules"))
            .child(text(reason.clone()).color(t.foreground_muted))
            .child(action_button(
                "schedules-retry",
                "Try again",
                "Try again",
                true,
                t.surface3,
                t.foreground,
                |s, _| s.schedules_refresh(),
            )),
        ScheduleList::Loaded(_) => {
            let rows = model.rows(now);
            if rows.is_empty() {
                let empty =
                    center.child(icon(&icons::CALENDAR_CLOCK, 36.).color(t.foreground_muted));
                if active {
                    empty
                        .child(heading("No active schedules"))
                        .child(
                            text("Schedules run agents on a cadence.")
                                .font(type_scale::base())
                                .color(t.foreground_muted),
                        )
                        .child(new_button("schedules-empty-new", "New schedule", t))
                } else {
                    empty.child(heading("No ended schedules"))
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
            }
        }
    };
    if let Some(r) = model.pending_delete.as_deref().and_then(|id| model.get(id)) {
        Dialog::new("schedule-delete", format!("Delete {}", product(r)))
            .open(true)
            .fit()
            .width(440.)
            .child(
                text(format!(
                    "Delete \"{}\"? This cannot be undone.",
                    row_title(r)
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
                        "Cancel",
                        "Cancel",
                        true,
                        t.surface3,
                        t.foreground,
                        |s, _| s.schedules_cancel_delete(),
                    ))
                    .child(action_button(
                        "schedule-confirm-delete",
                        "Delete",
                        "Delete",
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
        details_dialog(details, now, t, &mut layer);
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
        .children(model.error.as_ref().map(|e| error(e, t)))
        .child(body)
        .children(layer)
}

fn error(message: &str, t: &Theme) -> El {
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
fn product(r: &ScheduleSummary) -> &'static str {
    if matches!(r.target, ScheduleTarget::Agent { .. }) {
        "heartbeat"
    } else {
        "schedule"
    }
}
fn schedule_row(s: &State, r: &ScheduleSummary, now: i64, t: &Theme, layer: &mut Vec<El>) -> El {
    let busy = s.schedules.busy.contains(&r.id);
    let badge = status_badge(r, now, s.schedules.agents.as_ref());
    let (status, ink, fill) = match badge {
        Badge::Active => ("Active", t.status_success, t.status_success_tint),
        Badge::Paused => ("Paused", t.status_warning, t.status_warning_tint),
        Badge::Finished => ("Finished", t.foreground_muted, t.surface3),
        Badge::Expired => ("Expired", t.status_danger, t.status_danger_tint),
        Badge::TargetGone => ("Target gone", t.status_danger, t.status_danger_tint),
    };
    let mut details = vec![
        row_target(s, r),
        cadence_label(&r.cadence),
        format!("Created {}", relative_time(&r.created_at, now)),
        r.last_run_at.0.as_deref().map_or_else(
            || "Never run".into(),
            |at| format!("Last run {}", relative_time(at, now)),
        ),
    ];
    if badge == Badge::Active
        && let Some(at) = &r.next_run_at.0
    {
        details.push(format!("Next run {}", relative_time(at, now)));
    }
    let id = r.id.clone();
    let open = s.schedules.open_row_menu.as_ref() == Some(&id);
    let trigger = icon_button(
        format!("schedule-kebab-{id}"),
        &icons::ELLIPSIS,
        "Schedule actions",
        30.,
        16.,
        t.foreground_muted,
        t,
    )
    .disabled(busy)
    .focusable(!busy)
    .on_press(move |s: &mut State| s.schedules.open_row_menu = (!open).then(|| id.clone()));
    let item = |key: &str, label: String, action: fn(&mut State, &str)| {
        let id = r.id.clone();
        MenuItem::new(label)
            .key(format!("schedule-menu-{key}-{id}"))
            .on_select(move |s: &mut State| {
                s.schedules.open_row_menu = None;
                action(s, &id)
            })
    };
    let mut menu = Menu::new(format!("schedule-menu-{}", r.id))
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
            format!("Edit {}", product(r)),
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
                .disabled(ended || s.schedules.running_now.contains(&r.id)),
        );
    }
    let kebab = menu
        .item(
            item(
                "delete",
                format!("Delete {}", product(r)),
                State::schedules_request_delete,
            )
            .danger(true),
        )
        .on_close(|s: &mut State| s.schedules.open_row_menu = None)
        .build(&kit(t.dark), layer);
    let id = r.id.clone();
    let edit = row()
        .key(format!("schedule-row-{id}"))
        .role("button")
        .label(row_title(r).to_owned())
        .focusable(!busy)
        .disabled(busy)
        .grow(1.)
        .shrink()
        .min_w(0.)
        .center_y()
        .gap(12.)
        .py(14.)
        .child(icon(provider_icon("claude"), 20.).color(t.foreground_muted))
        .child(
            col()
                .grow(1.)
                .shrink()
                .min_w(0.)
                .gap(5.)
                .child(
                    text(row_title(r).to_owned())
                        .font(type_scale::base_medium())
                        .color(t.foreground)
                        .w_full()
                        .truncate(),
                )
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
                .color(if header { t.foreground_muted } else { t.foreground })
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

fn details_dialog(details: &Details, now: i64, t: &Theme, layer: &mut Vec<El>) {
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
        col().w_full().gap(9.).children(entries.into_iter().map(|(key, value)| {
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
        .key(if logs { "schedule-logs" } else { "schedule-inspect" })
        .w_full()
        .shrink()
        .min_h(0.)
        .px(16.)
        .py(16.)
        .gap(16.)
        .scroll(ScrollSpec::default());
    let message = |label| text(label).font(type_scale::base()).color(t.foreground_muted);
    let body = match &details.record {
        None => body.child(message("Loading…")),
        Some(Err(reason)) => body.child(error(reason, t)),
        Some(Ok(record)) if !logs => body.child(fields(inspect_fields(record, now))),
        Some(Ok(record)) if record.runs.is_empty() => body.child(message("No runs yet")),
        Some(Ok(record)) => {
            let mut table = body.gap(0.);
            for (index, run) in record.runs.iter().enumerate() {
                let cells = log_fields(run, now);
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
                .child(body),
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
    let create = matches!(f.mode, FormMode::Create);
    let title = if create {
        "New schedule"
    } else if f.existing_agent {
        "Edit heartbeat"
    } else {
        "Edit schedule"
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
            .child(field("Project", project))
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
        && let Some(r) = s.schedules.get(id)
    {
        body = body.child(field("Target", label(&row_target(s, r))));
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
        .child(body)
        .footer(
            col()
                .w_full()
                .gap(8.)
                .children(f.error.as_ref().map(|e| error(e, t)))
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
