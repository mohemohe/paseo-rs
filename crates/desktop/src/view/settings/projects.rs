use super::*;
use crate::sidebar_model::project_display_name;
use std::collections::HashMap;

pub(super) fn projects_page(state: &State, t: &Theme) -> El {
    let page = page("settings-projects", "プロジェクト", None, t);
    if state.projects.is_empty() {
        return page.child(value_text(
            "settings-projects-empty",
            "プロジェクトがまだありません",
            t,
        ));
    }

    // Sidebar groups move pinned workspaces out of their project. Count by host ID instead.
    let mut counts = HashMap::new();
    for workspace in state.visible_workspaces() {
        *counts
            .entry(workspace.project_id.as_str())
            .or_insert(0usize) += 1;
    }
    let rows = state
        .projects
        .iter()
        .map(|project| {
            let count = counts.get(project.id.as_str()).copied().unwrap_or_default();
            setting_row(
                &project_display_name(&project.name, &project.root_path),
                Some(project.root_path.clone()),
                Some(value_text(
                    format!("settings-project-count-{}", project.id),
                    format!("ワークスペース {count}件"),
                    t,
                )),
                t,
            )
        })
        .collect();
    page.child(card("settings-projects-card", rows, t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar_model::ProjectInfo;
    use crate::state::Page;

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
