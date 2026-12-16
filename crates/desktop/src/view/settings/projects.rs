use super::*;
use crate::sidebar_model::project_display_name;
use std::collections::HashMap;

pub(super) fn projects_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let page = page("settings-projects", tr(lang, "プロジェクト"), None, t);
    let project_row = |id: &str, name: &str, root: &str, count: Option<usize>| {
        setting_row(
            &project_display_name(name, root),
            Some(root.to_owned()),
            count.map(|count| {
                value_text(
                    format!("settings-project-count-{id}"),
                    trf(lang, "ワークスペース {0}件", &[&count.to_string()]),
                    t,
                )
            }),
            t,
        )
    };
    let rows: Vec<_> = if state.managed_host.is_some() {
        match &state.remote_settings.data.projects {
            None => {
                return page.child(value_text(
                    "settings-projects-loading",
                    tr(lang, "読み込み中…"),
                    t,
                ));
            }
            Some(Err(error)) => {
                return page.child(
                    text(trf(lang, "プロジェクトを取得できません: {0}", &[error]))
                        .key("settings-projects-error")
                        .font(type_scale::sm())
                        .color(t.status_danger)
                        .w_full()
                        .wrap(),
                );
            }
            Some(Ok(projects)) => projects
                .iter()
                .map(|p| project_row(&p.id, &p.name, &p.root_path, p.workspace_count))
                .collect(),
        }
    } else {
        // Sidebar groups move pinned workspaces out of their project.
        let mut counts = HashMap::new();
        for workspace in state.visible_workspaces() {
            *counts
                .entry(workspace.project_id.as_str())
                .or_insert(0usize) += 1;
        }
        state
            .projects
            .iter()
            .map(|p| {
                let count = counts.get(p.id.as_str()).copied().unwrap_or_default();
                project_row(&p.id, &p.name, &p.root_path, Some(count))
            })
            .collect()
    };
    if rows.is_empty() {
        return page.child(value_text(
            "settings-projects-empty",
            tr(lang, "プロジェクトがまだありません"),
            t,
        ));
    }
    page.child(card("settings-projects-card", rows, t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar_model::ProjectInfo;
    use crate::state::Page;

    #[test]
    fn remote_projects_render_only_the_selected_directory() {
        use crate::state::host_remote_data::RemoteProject;
        let mut state = State::default();
        state.page = Page::Settings;
        state.settings_section = SettingsSection::Projects;
        state.connected_hosts = crate::state::sample_connected_hosts();
        state.managed_host = state.connected_hosts[0].server_id.0.clone();
        state.projects = vec![ProjectInfo {
            id: "local".into(),
            ..Default::default()
        }];
        let mut rt =
            rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        assert!(rt.find("settings-projects-loading").is_some());
        rt.update(|s, _| {
            s.remote_settings.data.usage = Some(Err("usage unavailable".into()));
            s.remote_settings.data.projects = Some(Ok(vec![RemoteProject {
                id: "remote".into(),
                name: "Remote".into(),
                root_path: "/remote".into(),
                workspace_count: Some(3),
            }]));
        });
        rt.frame(0.);
        assert!(rt.find("settings-project-count-local").is_none());
        assert!(rt.find("settings-project-count-remote").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some("ワークスペース 3件"))
        );
        assert_eq!(rt.state.projects[0].id, "local");
        rt.update(|s, _| s.remote_settings.data.projects = Some(Err("offline".into())));
        rt.frame(0.);
        assert!(rt.find("settings-projects-error").is_some());
        rt.update(|s, _| s.remote_settings.data.projects = Some(Ok(vec![])));
        rt.frame(0.);
        assert!(rt.find("settings-projects-empty").is_some());
    }

    #[test]
    fn settings_projects_include_pinned_workspaces_and_empty_projects() {
        let mut state = State::default();
        state.page = Page::Settings;
        state.settings_section = SettingsSection::Projects;
        state.projects = vec![
            ProjectInfo {
                id: "app".into(),
                name: "アプリ".into(),
                root_path: "/src/app".into(),
                ..Default::default()
            },
            ProjectInfo {
                id: "docs".into(),
                root_path: "/src/docs".into(),
                ..Default::default()
            },
        ];
        state.workspaces.truncate(1);
        state.workspaces[0].project_id = "app".into();
        state.workspaces[0].pinned_at = Some("2026-01-01T00:00:00Z".into());
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        for expected in [
            "アプリ",
            "/src/app",
            "ワークスペース 1件",
            "docs",
            "/src/docs",
            "ワークスペース 0件",
        ] {
            assert!(
                rt.elements()
                    .iter()
                    .any(|el| el.text.as_deref() == Some(expected)),
                "{expected}"
            );
        }

        rt.state.projects.clear();
        rt.state.workspaces.clear();
        rt.click("settings-nav-projects");
        assert!(rt.find("settings-projects-empty").is_some());
    }
}
