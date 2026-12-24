//! What a project keeps for its Hub under `.paseo`, and the commands that send and fetch it
//! (upstream `deploy.ts`, `deploy-bundle.ts`, `deploy-triggers.ts` and `export.ts`).
use std::collections::BTreeSet;
use std::fs::{self, FileType, Metadata};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use futures_util::future::try_join_all;
use serde_json::{Value, json};
use yaml_serde::Value as Yaml;

use super::api::{BundleFile, Organization};
use super::{Authority, print_rows, progress};
use crate::home::GlobalOptions;
use crate::output::CliError;

pub const TRIGGERS: &str = ".paseo/triggers";
const RESOURCE: &str = ".paseo/hub.yml";
const LEGACY_RESOURCE: &str = ".paseo/hub.toml";
const WORKFLOWS: &str = ".paseo/workflows";

pub fn current_dir() -> Result<PathBuf, CliError> {
    std::env::current_dir().map_err(|error| CliError::unknown(error.to_string()))
}

pub async fn deploy(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let root = current_dir()?;
    let dry_run = args.get_flag("dry-run");
    let (action, to) = if dry_run {
        ("Validating", "against")
    } else {
        ("Deploying", "to")
    };
    let Some(project) = args.get_one::<String>("project") else {
        let triggers = find_triggers(&root)?;
        let authority = Authority::resolve(args, global)?;
        let origin = &authority.origin;
        let (count, plural) = counted(triggers.len());
        let message = format!("{action} {count} trigger{plural} {to} {origin}");
        progress(global, &message);
        let api_key = authority.credential()?;
        let organization = authority.organization(&api_key);
        return if dry_run {
            validate_triggers(organization, &triggers).await
        } else {
            install_triggers(organization, &triggers).await
        };
    };
    let bundle = Bundle::find(&root, project)?;
    let authority = Authority::resolve(args, global)?;
    let origin = &authority.origin;
    progress(global, &format!("{action} {project} {to} {origin}"));
    let api_key = authority.credential()?;
    let organization = authority.organization(&api_key);
    let workflows = bundle.workflows;
    if dry_run {
        let checked = organization.validate_configuration(project, &bundle.files);
        let row = json!({"projectSlug": checked.await?, "valid": true, "workflows": workflows,
            "origin": origin});
        let columns = [
            ("PROJECT", "projectSlug"),
            ("VALID", "valid"),
            ("WORKFLOWS", "workflows"),
            ("HUB", "origin"),
        ];
        return print_rows(&row, "projectSlug", &columns);
    }
    let installed = organization
        .install_configuration(project, &bundle.files)
        .await?;
    let row = json!({"projectSlug": installed.project_slug, "version": installed.version,
        "versionId": installed.version_id, "active": installed.active, "workflows": workflows,
        "origin": origin});
    let columns = [
        ("PROJECT", "projectSlug"),
        ("VERSION", "version"),
        ("VERSION ID", "versionId"),
        ("ACTIVE", "active"),
        ("WORKFLOWS", "workflows"),
        ("HUB", "origin"),
    ];
    print_rows(&row, "versionId", &columns)
}

fn counted(count: usize) -> (usize, &'static str) {
    (count, if count == 1 { "" } else { "s" })
}

async fn validate_triggers(
    organization: Organization<'_>,
    triggers: &[BundleFile],
) -> Result<(), CliError> {
    let checks = triggers
        .iter()
        .map(|trigger| organization.validate_trigger(&trigger.content));
    let names = try_join_all(checks).await?;
    let rows = names.iter().zip(triggers).map(|(name, trigger)| {
        json!({"name": name, "valid": true, "origin": organization.origin, "path": trigger.path})
    });
    let columns = [
        ("TRIGGER", "name"),
        ("VALID", "valid"),
        ("PATH", "path"),
        ("HUB", "origin"),
    ];
    print_rows(&Value::Array(rows.collect()), "name", &columns)
}

async fn install_triggers(
    organization: Organization<'_>,
    triggers: &[BundleFile],
) -> Result<(), CliError> {
    // Nothing is installed unless everything can be.
    let checks = triggers
        .iter()
        .map(|trigger| organization.validate_trigger(&trigger.content));
    try_join_all(checks).await?;
    let mut rows: Vec<Value> = Vec::new();
    for (done, trigger) in triggers.iter().enumerate() {
        match organization.install_trigger(&trigger.content).await {
            Ok(installed) => rows.push(json!({"triggerId": installed.trigger_id,
                "name": installed.name, "revisionId": installed.revision_id,
                "version": installed.version, "active": installed.active,
                "origin": organization.origin, "path": trigger.path})),
            Err(error) if done == 0 => return Err(error.into()),
            Err(error) => {
                let error = CliError::from(error);
                let mut details = vec![error.message];
                details.extend(error.details);
                details.push("Installed before the failure:".to_owned());
                details.extend(triggers[..done].iter().map(|own| format!("- {}", own.path)));
                let (count, plural) = counted(done);
                return Err(CliError::new(
                    "HUB_TRIGGER_DEPLOY_PARTIAL",
                    format!(
                        "Could not deploy {} after {count} trigger{plural} had been installed.",
                        trigger.path
                    ),
                )
                .with_details(details.join("\n")));
            }
        }
    }
    let columns = [
        ("TRIGGER", "name"),
        ("VERSION", "version"),
        ("REVISION ID", "revisionId"),
        ("ACTIVE", "active"),
        ("PATH", "path"),
        ("HUB", "origin"),
    ];
    print_rows(&Value::Array(rows), "triggerId", &columns)
}

pub async fn export(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let authority = Authority::resolve(args, global)?;
    let api_key = authority.credential()?;
    let origin = &authority.origin;
    let directory = args.get_one::<String>("directory");
    let directory = current_dir()?.join(directory.map_or(TRIGGERS, String::as_str));
    progress(global, &format!("Exporting triggers from {origin}"));
    let triggers = authority.organization(&api_key).triggers().await?;
    let failed = |path: &Path, error: std::io::Error| {
        CliError::unknown(format!("{}: {error}", path.display()))
    };
    fs::create_dir_all(&directory).map_err(|error| failed(&directory, error))?;
    let mut changed = Vec::new();
    for trigger in &triggers {
        let path = directory.join(format!("{}.yml", trigger.name));
        let exists = match fs::read(&path) {
            Ok(own) if own == trigger.yaml.as_bytes() => continue,
            Ok(_) if !args.get_flag("force") => {
                return Err(CliError::new(
                    "HUB_EXPORT_CONFLICT",
                    format!(
                        "{} already exists with different contents. Pass --force to replace it.",
                        path.display()
                    ),
                ));
            }
            Ok(_) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => return Err(failed(&path, error)),
        };
        changed.push((path, exists, &trigger.yaml));
    }
    for (path, exists, yaml) in &changed {
        let mut options = fs::OpenOptions::new();
        options.write(true).truncate(*exists).create_new(!exists);
        options
            .open(path)
            .and_then(|mut file| file.write_all(yaml.as_bytes()))
            .map_err(|error| failed(path, error))?;
    }
    let row = json!({"origin": origin, "directory": directory, "exported": changed.len(),
        "unchanged": triggers.len() - changed.len()});
    let columns = [
        ("DIRECTORY", "directory"),
        ("EXPORTED", "exported"),
        ("UNCHANGED", "unchanged"),
        ("HUB", "origin"),
    ];
    print_rows(&row, "directory", &columns)
}

/// How to say that a path cannot be used.
struct Terms {
    symlink: &'static str,
    unreadable: &'static str,
}

const TRIGGER_TERMS: Terms = Terms {
    symlink: "HUB_TRIGGER_UNSAFE_PATH",
    unreadable: "HUB_TRIGGER_UNREADABLE",
};
const BUNDLE_TERMS: Terms = Terms {
    symlink: "HUB_BUNDLE_UNSAFE_PATH",
    unreadable: "HUB_BUNDLE_UNREADABLE",
};

impl Terms {
    fn symlink(&self, path: &str) -> CliError {
        CliError::new(self.symlink, format!("{path} must not use a symlink."))
    }

    fn unreadable(&self, path: &str) -> CliError {
        let message = format!("Could not read {path}. Check the file and permissions.");
        CliError::new(self.unreadable, message)
    }

    /// What is at `path` below `root`, where nothing may be a symlink. `None` if nothing is.
    fn look(&self, root: &Path, path: &str) -> Result<Option<Metadata>, CliError> {
        let mut current = root.to_owned();
        let mut found = None;
        for segment in path.split('/') {
            current.push(segment);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.is_symlink() => return Err(self.symlink(path)),
                Ok(metadata) => found = Some(metadata),
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(self.unreadable(path)),
            }
        }
        Ok(found)
    }

    /// The names in the directory at `path`, sorted.
    fn list(&self, root: &Path, path: &str) -> Result<Vec<(String, FileType)>, CliError> {
        let entries = fs::read_dir(root.join(path)).and_then(|entries| {
            let entries = entries.map(|entry| {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                Ok((name, entry.file_type()?))
            });
            entries.collect::<Result<Vec<_>, std::io::Error>>()
        });
        let mut entries = entries.map_err(|_| self.unreadable(path))?;
        entries.sort_by(|(left, _), (right, _)| left.cmp(right));
        Ok(entries)
    }

    fn read(&self, root: &Path, path: String) -> Result<BundleFile, CliError> {
        let content = fs::read(root.join(&path)).map_err(|_| self.unreadable(&path))?;
        let content = String::from_utf8_lossy(&content).into_owned();
        Ok(BundleFile { path, content })
    }
}

fn find_triggers(root: &Path) -> Result<Vec<BundleFile>, CliError> {
    let terms = &TRIGGER_TERMS;
    let Some(directory) = terms.look(root, TRIGGERS)? else {
        if terms.look(root, RESOURCE)?.is_some() {
            return Err(CliError::new(
                "HUB_PROJECT_REQUIRED",
                "This directory contains a legacy .paseo/hub.yml bundle. \
                 Pass --project <slug> to deploy it.",
            ));
        }
        return Err(CliError::new(
            "HUB_TRIGGER_DIRECTORY_MISSING",
            format!("{TRIGGERS} does not exist. Run this command from the project root."),
        ));
    };
    if !directory.is_dir() {
        return Err(CliError::new(
            "HUB_TRIGGER_DIRECTORY_INVALID",
            format!("{TRIGGERS} must be a directory."),
        ));
    }
    let mut triggers = Vec::new();
    for (name, kind) in terms.list(root, TRIGGERS)? {
        let path = format!("{TRIGGERS}/{name}");
        if kind.is_symlink() {
            return Err(terms.symlink(&path));
        }
        if !kind.is_file() || !name.ends_with(".yml") {
            return Err(CliError::new(
                "HUB_TRIGGER_PATH_UNSUPPORTED",
                format!("{path} must be a direct-child .yml trigger."),
            ));
        }
        triggers.push(terms.read(root, path)?);
    }
    if triggers.is_empty() {
        return Err(CliError::new(
            "HUB_TRIGGER_MISSING",
            format!("{TRIGGERS} must contain at least one direct-child .yml trigger."),
        ));
    }
    Ok(triggers)
}

/// The older form, which belongs to a project of the Hub.
#[derive(Debug)]
struct Bundle {
    files: Vec<BundleFile>,
    workflows: usize,
}

impl Bundle {
    fn find(root: &Path, project: &str) -> Result<Self, CliError> {
        let word = |word: &str| {
            !word.is_empty() && word.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9'))
        };
        if !project.split('-').all(word) {
            return Err(CliError::new(
                "HUB_INVALID_PROJECT",
                "Project must be a bare slug such as my-project.",
            ));
        }
        if BUNDLE_TERMS.look(root, LEGACY_RESOURCE)?.is_some() {
            return Err(CliError::new(
                "HUB_CONFIGURATION_EXTENSION_UNSUPPORTED",
                format!("{LEGACY_RESOURCE} is not supported. Use {RESOURCE}."),
            ));
        }
        let missing = format!("{RESOURCE} does not exist. Run this command from the project root.");
        let missing = CliError::new("HUB_RESOURCE_MISSING", missing);
        let resource = read_bundled(root, RESOURCE.to_owned(), missing)?;
        let workflows = find_workflows(root)?;
        let mut partials = BTreeSet::new();
        for workflow in &workflows {
            collect_partials(workflow, &mut partials)?;
        }
        let count = workflows.len();
        let mut files = vec![resource];
        files.extend(workflows);
        for path in partials {
            let missing = format!("{path} does not exist.");
            let missing = CliError::new("HUB_BUNDLE_FILE_MISSING", missing);
            files.push(read_bundled(root, path, missing)?);
        }
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(Self {
            files,
            workflows: count,
        })
    }
}

fn read_bundled(root: &Path, path: String, missing: CliError) -> Result<BundleFile, CliError> {
    let Some(found) = BUNDLE_TERMS.look(root, &path)? else {
        return Err(missing);
    };
    if !found.is_file() {
        return Err(not_a_file(&path));
    }
    BUNDLE_TERMS.read(root, path)
}

fn not_a_file(path: &str) -> CliError {
    let message = format!("{path} must be a regular file.");
    CliError::new("HUB_BUNDLE_NOT_FILE", message)
}

fn find_workflows(root: &Path) -> Result<Vec<BundleFile>, CliError> {
    let Some(directory) = BUNDLE_TERMS.look(root, WORKFLOWS)? else {
        return Err(CliError::new(
            "HUB_WORKFLOW_DIRECTORY_MISSING",
            format!("{WORKFLOWS} does not exist."),
        ));
    };
    if !directory.is_dir() {
        return Err(CliError::new(
            "HUB_WORKFLOW_DIRECTORY_INVALID",
            format!("{WORKFLOWS} must be a directory."),
        ));
    }
    let mut workflows = Vec::new();
    for (name, kind) in BUNDLE_TERMS.list(root, WORKFLOWS)? {
        let path = format!("{WORKFLOWS}/{name}");
        if kind.is_symlink() {
            return Err(BUNDLE_TERMS.symlink(&path));
        }
        if kind.is_dir() {
            if name == "partials" {
                continue;
            }
            return Err(CliError::new(
                "HUB_WORKFLOW_PATH_UNSUPPORTED",
                format!("{path} is not a direct-child .yml workflow."),
            ));
        }
        if !kind.is_file() {
            return Err(not_a_file(&path));
        }
        if !name.ends_with(".yml") {
            return Err(CliError::new(
                "HUB_WORKFLOW_EXTENSION_UNSUPPORTED",
                format!("{path} must use the .yml extension."),
            ));
        }
        workflows.push(BUNDLE_TERMS.read(root, path)?);
    }
    if workflows.is_empty() {
        return Err(CliError::new(
            "HUB_WORKFLOW_MISSING",
            format!("{WORKFLOWS} must contain at least one direct-child .yml workflow."),
        ));
    }
    Ok(workflows)
}

/// Adds the files that the prompts of `workflow` include.
fn collect_partials(
    workflow: &BundleFile,
    partials: &mut BTreeSet<String>,
) -> Result<(), CliError> {
    let document: Yaml = yaml_serde::from_str(&workflow.content).map_err(|_| {
        let message = format!("{} is not valid YAML.", workflow.path);
        CliError::new("HUB_WORKFLOW_INVALID_YAML", message)
    })?;
    let steps = document.get("steps").and_then(Yaml::as_sequence);
    let prompts = steps.into_iter().flatten().filter_map(|step| {
        let prompt = step.get("prompt")?;
        prompt.as_sequence()
    });
    for include in prompts.flatten().filter_map(|block| block.get("include")) {
        let path = include.as_str().and_then(partial_path).ok_or_else(|| {
            let include = match include.as_str() {
                Some(include) => include.to_owned(),
                None => yaml_serde::to_string(include).unwrap_or_default(),
            };
            CliError::new(
                "HUB_PARTIAL_PATH_INVALID",
                format!(
                    "{} includes an unsafe path outside {WORKFLOWS}/partials: {}",
                    workflow.path,
                    include.trim_end()
                ),
            )
        })?;
        partials.insert(path);
    }
    Ok(())
}

/// `None` if `include` could name something outside of the partials, however often it is
/// percent-encoded.
fn partial_path(include: &str) -> Option<String> {
    let mut decoded = include.to_owned();
    for _ in 0..8 {
        let next = percent_decode(&decoded)?;
        if next == decoded {
            break;
        }
        decoded = next;
    }
    if decoded.contains('\0') || percent_decode(&decoded)? != decoded {
        return None;
    }
    let path = decoded.replace('\\', "/");
    let mut segments = path.split('/');
    let safe = segments
        .clone()
        .all(|segment| !matches!(segment, "" | "." | ".."));
    (safe && segments.next() == Some("partials")).then(|| format!("{WORKFLOWS}/{path}"))
}

/// `decodeURIComponent` of JavaScript. `None` where that throws.
fn percent_decode(text: &str) -> Option<String> {
    let mut decoded = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((byte, after)) = rest.split_first() {
        rest = after;
        if *byte != b'%' {
            decoded.push(*byte);
            continue;
        }
        let hex = rest.get(..2)?;
        if !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let hex = std::str::from_utf8(hex).ok()?;
        decoded.push(u8::from_str_radix(hex, 16).ok()?);
        rest = &rest[2..];
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Outcome = Result<(), Box<dyn std::error::Error>>;

    fn write(root: &Path, path: &str, content: &str) -> std::io::Result<()> {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap_or(root))?;
        fs::write(path, content)
    }

    fn code<T: std::fmt::Debug>(result: Result<T, CliError>) -> String {
        result.expect_err("an error").code
    }

    #[test]
    fn triggers_are_the_files_of_their_directory() -> Outcome {
        let root = tempfile::tempdir()?;
        let root = root.path();
        assert_eq!(code(find_triggers(root)), "HUB_TRIGGER_DIRECTORY_MISSING");
        write(root, RESOURCE, "")?;
        assert_eq!(code(find_triggers(root)), "HUB_PROJECT_REQUIRED");
        fs::create_dir(root.join(TRIGGERS))?;
        assert_eq!(code(find_triggers(root)), "HUB_TRIGGER_MISSING");
        write(root, ".paseo/triggers/b.yml", "b")?;
        write(root, ".paseo/triggers/a.yml", "a")?;
        let found = find_triggers(root)?;
        let found = found.iter().map(|own| (own.path.as_str(), &*own.content));
        let both = [
            (".paseo/triggers/a.yml", "a"),
            (".paseo/triggers/b.yml", "b"),
        ];
        assert!(found.eq(both));
        #[cfg(unix)]
        {
            let link = root.join(".paseo/triggers/c.yml");
            std::os::unix::fs::symlink("a.yml", &link)?;
            assert_eq!(code(find_triggers(root)), "HUB_TRIGGER_UNSAFE_PATH");
            fs::remove_file(link)?;
        }
        write(root, ".paseo/triggers/readme.md", "")?;
        assert_eq!(code(find_triggers(root)), "HUB_TRIGGER_PATH_UNSUPPORTED");
        Ok(())
    }

    #[test]
    fn a_bundle_has_the_partials_its_workflows_include() -> Outcome {
        let root = tempfile::tempdir()?;
        let root = root.path();
        assert_eq!(
            code(Bundle::find(root, "My Project")),
            "HUB_INVALID_PROJECT"
        );
        assert_eq!(code(Bundle::find(root, "it")), "HUB_RESOURCE_MISSING");
        write(root, RESOURCE, "hub")?;
        assert_eq!(
            code(Bundle::find(root, "it")),
            "HUB_WORKFLOW_DIRECTORY_MISSING"
        );
        let workflow = |include: &str| {
            format!("steps:\n  - prompt:\n      - text: hi\n      - include: {include}\n")
        };
        write(root, ".paseo/workflows/a.yml", &workflow("partials/x.md"))?;
        write(root, ".paseo/workflows/partials/unused.md", "")?;
        assert_eq!(code(Bundle::find(root, "it")), "HUB_BUNDLE_FILE_MISSING");
        write(root, ".paseo/workflows/partials/x.md", "x")?;
        let bundle = Bundle::find(root, "it")?;
        assert_eq!(bundle.workflows, 1);
        let paths = bundle.files.iter().map(|file| file.path.as_str());
        let expected = [
            ".paseo/hub.yml",
            ".paseo/workflows/a.yml",
            ".paseo/workflows/partials/x.md",
        ];
        assert!(paths.eq(expected));
        for include in [
            "../x.md",
            "/etc/hosts",
            "partials/%252e%252e/x",
            "x.md",
            "7",
        ] {
            write(root, ".paseo/workflows/a.yml", &workflow(include))?;
            assert_eq!(code(Bundle::find(root, "it")), "HUB_PARTIAL_PATH_INVALID");
        }
        write(root, LEGACY_RESOURCE, "")?;
        let legacy = "HUB_CONFIGURATION_EXTENSION_UNSUPPORTED";
        assert_eq!(code(Bundle::find(root, "it")), legacy);
        Ok(())
    }
}
