use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use paseo_core::paths::resolve_path_string;
use paseo_protocol::PluginId;
use serde_json::json;

use crate::output::{CliError, QuietId, output_options, print_output};

// Generated from @getpaseo/cli v0.20.3 commands/plugin/scaffold.ts.
macro_rules! templates {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("plugin_templates/", $name)))),*]
    };
}

const FILES: &[(&str, &str)] = templates![
    "paseo-plugin.json",
    "OVERVIEW.md",
    "package.json",
    "tsconfig.json",
    "index.client.tsx",
    "index.server.ts",
    "shared/greeting.ts",
    "server/greeting.ts",
    "client/greeting.tsx",
    "client/web.ts",
];

const SERVER_ONLY_FILES: &[(&str, &str)] = &[
    FILES[0],
    FILES[1],
    (
        "package.json",
        include_str!("plugin_templates/server-only/package.json"),
    ),
    (
        "tsconfig.json",
        include_str!("plugin_templates/server-only/tsconfig.json"),
    ),
    (
        "index.server.ts",
        include_str!("plugin_templates/server-only/index.server.ts"),
    ),
    (
        "server/greeting.ts",
        include_str!("plugin_templates/server-only/server/greeting.ts"),
    ),
];

pub(super) fn init(
    target: &str,
    requested_id: Option<&str>,
    server_only: bool,
) -> Result<(), CliError> {
    let directory = resolve_path_string(target);
    let path = Path::new(&directory);
    let id = PluginId::new(requested_id.unwrap_or_else(|| {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
    }))
    .map_err(|error| CliError::new("INVALID_OPTIONS", error))?;
    scaffold(path, &id, server_only).map_err(|error| CliError::unknown(error.to_string()))?;
    let id = id.as_str();
    print_output(
        &json!({"id":id,"directory":directory}),
        QuietId::Values(vec![id.to_owned()]),
        || {
            let width = id.len().max(20);
            let dir_width = directory.encode_utf16().count().max(60);
            if !output_options().no_headers {
                println!("{:<width$}  {:<dir_width$}", "PLUGIN", "DIRECTORY");
            }
            println!(
                "{id:<width$}  {directory}{}",
                " ".repeat(dir_width - directory.encode_utf16().count())
            );
        },
    )
}

fn scaffold(directory: &Path, id: &PluginId, server_only: bool) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    if fs::read_dir(directory)?.next().transpose()?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("Plugin directory must be empty: {}", directory.display()),
        ));
    }
    let (directories, files): (&[&str], _) = if server_only {
        (&["server"], SERVER_ONLY_FILES)
    } else {
        (&["shared", "server", "client"], FILES)
    };
    for name in directories {
        fs::create_dir(directory.join(name))?;
    }
    for (name, template) in files {
        File::create_new(directory.join(name))?
            .write_all(template.replace("{{id}}", id.as_str()).as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_scaffold_requires_valid_id_before_creation() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("Bad");
        for id in [
            None,
            Some(""),
            Some("1foo"),
            Some("a_b"),
            Some("a.b"),
            Some("a/b"),
        ] {
            assert!(init(target.to_str().unwrap(), id, false).is_err());
            assert!(!target.exists());
        }
    }

    #[test]
    fn plugin_scaffold_writes_ten_files_without_overwriting() {
        let temp = tempfile::tempdir().unwrap();
        let id = PluginId::new("example-1").unwrap();
        scaffold(temp.path(), &id, false).unwrap();
        assert_eq!(FILES.len(), 10);
        for (name, template) in FILES {
            assert_eq!(
                fs::read_to_string(temp.path().join(name)).unwrap(),
                template.replace("{{id}}", "example-1")
            );
        }
        let manifest = temp.path().join("paseo-plugin.json");
        fs::write(&manifest, "keep").unwrap();
        assert_eq!(
            scaffold(temp.path(), &id, false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(manifest).unwrap(), "keep");
    }

    #[test]
    fn a_server_only_plugin_has_no_client_files() {
        let temp = tempfile::tempdir().unwrap();
        let id = PluginId::new("example-1").unwrap();
        scaffold(temp.path(), &id, true).unwrap();
        assert!(!temp.path().join("client").exists());
        assert!(!temp.path().join("shared").exists());
        let package = fs::read_to_string(temp.path().join("package.json")).unwrap();
        assert!(package.contains("\"example-1\"") && !package.contains("react"));
        for (name, _) in SERVER_ONLY_FILES {
            assert!(temp.path().join(name).is_file(), "{name}");
        }
    }
}
