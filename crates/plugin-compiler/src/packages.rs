//! Resolution of npm packages, following the esbuild settings Paseo compiles
//! plugins with.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use oxc_resolver::{ResolveError, ResolveOptions, Resolver};

use crate::types::{LINKED_DEPENDENCY_PREFIX, ModuleLocation};

/// How a module asks for another. Packages can answer each differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestKind {
    Import,
    Require,
}

pub(crate) enum Resolved {
    File(PathBuf),
    /// A package's `imports` field can name a Node module.
    Builtin(String),
}

/// A dependency installed outside the plugin and linked into it.
struct LinkedRoot {
    directory: PathBuf,
    /// What stands for `directory` in module keys.
    key: String,
}

pub(crate) struct Packages {
    import: Resolver,
    require: Resolver,
    linked: Vec<LinkedRoot>,
    node_esm: HashMap<PathBuf, bool>,
}

impl Packages {
    pub(crate) fn new(target: ModuleLocation) -> Self {
        let server = target == ModuleLocation::Server;
        let strings = |values: &[&str]| -> Vec<String> {
            values.iter().map(|value| (*value).to_owned()).collect()
        };
        let options = |kind: &str| {
            let mut conditions = strings(&[kind, "module", "default"]);
            if server {
                conditions.push("node".to_owned());
            }
            ResolveOptions {
                condition_names: conditions,
                main_fields: strings(if server {
                    &["main", "module"]
                } else {
                    &["module", "main"]
                }),
                extensions: strings(&[".js", ".jsx", ".ts", ".tsx", ".json"]),
                // TypeScript sources name the JavaScript they compile to.
                extension_alias: vec![
                    (".js".to_owned(), strings(&[".js", ".ts", ".tsx"])),
                    (".jsx".to_owned(), strings(&[".jsx", ".tsx"])),
                    (".mjs".to_owned(), strings(&[".mjs", ".mts"])),
                    (".cjs".to_owned(), strings(&[".cjs", ".cts"])),
                ],
                builtin_modules: true,
                // The daemon's own NODE_PATH says nothing about the plugin.
                node_path: false,
                ..ResolveOptions::default()
            }
        };
        let import = Resolver::new(options("import"));
        let require = import.clone_with_options(options("require"));
        Self {
            import,
            require,
            linked: Vec::new(),
            node_esm: HashMap::new(),
        }
    }

    /// The canonical file that `specifier` names in a module at `importer`.
    pub(crate) fn resolve(
        &self,
        importer: &Path,
        specifier: &str,
        kind: RequestKind,
    ) -> Result<Resolved, String> {
        let directory = importer.parent().unwrap_or(importer);
        let resolver = match kind {
            RequestKind::Import => &self.import,
            RequestKind::Require => &self.require,
        };
        match resolver.resolve(plain_windows_path(directory), specifier) {
            Ok(resolution) => fs::canonicalize(resolution.path())
                .map(Resolved::File)
                .map_err(|error| error.to_string()),
            Err(ResolveError::Builtin { resolved, .. }) => Ok(Resolved::Builtin(resolved)),
            Err(error) => Err(error.to_string()),
        }
    }

    /// The key of a file in a linked dependency already in use.
    pub(crate) fn linked_key(&self, path: &Path) -> Option<String> {
        self.linked
            .iter()
            .find_map(|root| key_below(&root.directory, &root.key, path))
    }

    /// Whether one linked dependency holds both files.
    pub(crate) fn share_linked_root(&self, importer: &Path, path: &Path) -> bool {
        self.linked
            .iter()
            .any(|root| importer.starts_with(&root.directory) && path.starts_with(&root.directory))
    }

    /// Accept the package that `specifier` names even though it is installed
    /// outside the plugin, as a link or in a parent's `node_modules`.
    pub(crate) fn link(&mut self, plugin: &Path, specifier: &str, path: &Path) -> bool {
        let name = package_name(specifier);
        let Some(directory) = path
            .ancestors()
            .skip(1)
            .find(|directory| manifest_field(directory, "name").as_deref() == Some(name.as_str()))
        else {
            return false;
        };
        if directory.starts_with(plugin) || plugin.starts_with(directory) {
            return false;
        }
        if self.linked.iter().any(|root| root.directory == directory) {
            return true;
        }
        let base = format!("{LINKED_DEPENDENCY_PREFIX}{name}");
        let mut key = base.clone();
        let mut copy = 1;
        while self.linked.iter().any(|root| root.key == key) {
            copy += 1;
            key = format!("{base}~{copy}");
        }
        self.linked.push(LinkedRoot {
            directory: directory.to_path_buf(),
            key,
        });
        true
    }

    /// Whether Node treats the file as an ES module by name or package type.
    /// Its default import of a CommonJS module is then `module.exports` itself.
    pub(crate) fn is_node_esm(&mut self, path: &Path) -> bool {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("mjs" | "mts") => return true,
            Some("cjs" | "cts") => return false,
            _ => {}
        }
        let Some(directory) = path.parent() else {
            return false;
        };
        if let Some(known) = self.node_esm.get(directory) {
            return *known;
        }
        let node_esm = directory
            .ancestors()
            .find(|directory| directory.join("package.json").is_file())
            .and_then(|directory| manifest_field(directory, "type"))
            .is_some_and(|kind| kind == "module");
        self.node_esm.insert(directory.to_path_buf(), node_esm);
        node_esm
    }
}

fn manifest_field(directory: &Path, field: &str) -> Option<String> {
    let manifest = fs::read_to_string(directory.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    Some(manifest.get(field)?.as_str()?.to_owned())
}

fn package_name(specifier: &str) -> String {
    let segments = if specifier.starts_with('@') { 2 } else { 1 };
    specifier
        .split('/')
        .take(segments)
        .collect::<Vec<_>>()
        .join("/")
}

fn key_below(directory: &Path, key: &str, path: &Path) -> Option<String> {
    let mut joined = key.to_owned();
    for component in path.strip_prefix(directory).ok()?.components() {
        joined.push('/');
        joined.push_str(component.as_os_str().to_str()?);
    }
    Some(joined)
}

/// `fs::canonicalize` returns `\\?\C:\…` on Windows, which the resolver refuses.
fn plain_windows_path(path: &Path) -> &Path {
    path.to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .filter(|text| text.as_bytes().get(1) == Some(&b':'))
        .map_or(path, Path::new)
}
