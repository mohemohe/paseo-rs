use std::{collections::BTreeMap, fmt, path::PathBuf};

use semver::{BuildMetadata, Prerelease, VersionReq};

/// Import source passed to Oxc's automatic JSX transform. Oxc appends
/// `/jsx-runtime` to this value in generated module imports.
pub const JSX_IMPORT_SOURCE: &str = "@paseo/plugin-jsx";
/// Exact module specifier generated for production automatic JSX.
pub const JSX_RUNTIME_SPECIFIER: &str = "@paseo/plugin-jsx/jsx-runtime";

/// A validated Paseo plugin identifier (`^[a-z][a-z0-9-]*$`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginId(String);

impl PluginId {
    pub fn parse(value: &str) -> Result<Self, InvalidPluginId> {
        if Self::is_valid(value) {
            Ok(Self(value.to_owned()))
        } else {
            Err(InvalidPluginId(value.to_owned()))
        }
    }

    pub fn is_valid(value: &str) -> bool {
        let mut bytes = value.bytes();
        matches!(bytes.next(), Some(b'a'..=b'z'))
            && bytes.all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for PluginId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl TryFrom<&str> for PluginId {
    type Error = InvalidPluginId;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidPluginId(pub String);

impl fmt::Display for InvalidPluginId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid plugin id {:?}; expected ^[a-z][a-z0-9-]*$",
            self.0
        )
    }
}

impl std::error::Error for InvalidPluginId {}

/// A validated semver requirement as written in `paseo-plugin.json`.
///
/// npm permits whitespace-separated comparator sets, hyphen ranges, and `||`
/// alternatives. Parsing stores the original range text plus the comparator
/// sets representable by the `semver` crate. The compiler only validates the
/// requirement; version compatibility evaluation is a runtime responsibility.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemverRequirement {
    source: String,
    alternatives: Vec<VersionReq>,
}

impl SemverRequirement {
    /// Parse a nonempty npm semver range.
    pub fn parse_npm(value: &str) -> Result<Self, String> {
        let source = value.trim();
        if source.is_empty() {
            return Err("requirement is empty".to_owned());
        }
        if source.contains(',') {
            return Err("commas are not valid npm semver range separators".to_owned());
        }

        let mut alternatives = Vec::new();
        for alternative in source.split("||") {
            let alternative = alternative.trim();
            if alternative.is_empty() {
                alternatives.push(VersionReq::STAR);
                continue;
            }
            let normalized = normalize_npm_comparator_set(alternative)
                .map_err(|error| format!("invalid comparator set {alternative:?}: {error}"))?;
            let parsed = normalized
                .parse::<VersionReq>()
                .map_err(|error| format!("invalid npm semver range {alternative:?}: {error}"))?;
            alternatives.push(parsed);
        }

        Ok(Self {
            source: source.to_owned(),
            alternatives,
        })
    }

    /// Paseo also accepts prerelease builds whose stable core satisfies the range.
    pub fn matches_app_version(&self, version: &semver::Version) -> bool {
        let core = semver::Version::new(version.major, version.minor, version.patch);
        self.alternatives
            .iter()
            .any(|range| range.matches(version) || range.matches(&core))
    }

    /// Original requirement text with leading and trailing whitespace removed.
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Parsed comparator alternatives separated by `||` in the source range.
    pub fn alternatives(&self) -> &[VersionReq] {
        &self.alternatives
    }
}

impl fmt::Display for SemverRequirement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.source)
    }
}

fn normalize_npm_comparator_set(input: &str) -> Result<String, String> {
    if let Some((lower, upper)) = split_hyphen_range(input) {
        let lower = parse_partial_version(lower.trim())?;
        let upper = parse_partial_version(upper.trim())?;
        return Ok(join_comparators(expand_hyphen_range(&lower, &upper)?));
    }

    let mut normalized = Vec::new();
    for (operator, version) in parse_comparator_tokens(input)? {
        normalized.extend(expand_comparator(operator, &version)?);
    }
    Ok(join_comparators(normalized))
}

fn join_comparators(comparators: Vec<String>) -> String {
    if comparators.is_empty() {
        "*".to_owned()
    } else {
        comparators.join(",")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RangeOperator {
    Exact,
    Greater,
    GreaterEq,
    Less,
    LessEq,
    Tilde,
    Caret,
}

fn parse_comparator_tokens(input: &str) -> Result<Vec<(RangeOperator, PartialVersion)>, String> {
    let mut tokens = input.split_whitespace().peekable();
    let mut comparators = Vec::new();
    while let Some(token) = tokens.next() {
        let (operator, version_text) = if let Some(operator) = operator_token(token) {
            let Some(version) = tokens.next() else {
                return Err(format!("operator {token:?} has no version"));
            };
            (operator, version)
        } else {
            split_operator_prefix(token)
        };
        if version_text.is_empty() {
            return Err(format!("operator in {token:?} has no version"));
        }
        comparators.push((operator, parse_partial_version(version_text)?));
    }
    if comparators.is_empty() {
        return Err("empty comparator set".to_owned());
    }
    Ok(comparators)
}

fn operator_token(token: &str) -> Option<RangeOperator> {
    match token {
        "=" => Some(RangeOperator::Exact),
        ">" => Some(RangeOperator::Greater),
        ">=" => Some(RangeOperator::GreaterEq),
        "<" => Some(RangeOperator::Less),
        "<=" => Some(RangeOperator::LessEq),
        "~" | "~>" => Some(RangeOperator::Tilde),
        "^" => Some(RangeOperator::Caret),
        _ => None,
    }
}

fn split_operator_prefix(token: &str) -> (RangeOperator, &str) {
    if let Some(version) = token.strip_prefix("<=") {
        (RangeOperator::LessEq, version)
    } else if let Some(version) = token.strip_prefix(">=") {
        (RangeOperator::GreaterEq, version)
    } else if let Some(version) = token.strip_prefix('=') {
        (RangeOperator::Exact, version)
    } else if let Some(version) = token.strip_prefix('<') {
        (RangeOperator::Less, version)
    } else if let Some(version) = token.strip_prefix('>') {
        (RangeOperator::Greater, version)
    } else if let Some(version) = token.strip_prefix("~>") {
        (RangeOperator::Tilde, version)
    } else if let Some(version) = token.strip_prefix('~') {
        (RangeOperator::Tilde, version)
    } else if let Some(version) = token.strip_prefix('^') {
        (RangeOperator::Caret, version)
    } else {
        (RangeOperator::Exact, token)
    }
}

fn expand_comparator(
    operator: RangeOperator,
    version: &PartialVersion,
) -> Result<Vec<String>, String> {
    match operator {
        RangeOperator::Exact => expand_exact(version),
        RangeOperator::Caret => expand_caret(version),
        RangeOperator::Tilde => expand_tilde(version),
        RangeOperator::Greater
        | RangeOperator::GreaterEq
        | RangeOperator::Less
        | RangeOperator::LessEq => expand_comparison(operator, version),
    }
}

fn expand_exact(version: &PartialVersion) -> Result<Vec<String>, String> {
    if version.major.is_open() {
        return Ok(Vec::new());
    }
    let major = required_number(version.major, "major")?;
    if version.minor.is_open() {
        return Ok(vec![
            format!(">={major}.0.0"),
            upper_bound(increment_component(major)?, 0, 0),
        ]);
    }
    let minor = required_number(version.minor, "minor")?;
    if version.patch.is_open() {
        return Ok(vec![
            format!(">={major}.{minor}.0"),
            upper_bound(major, increment_component(minor)?, 0),
        ]);
    }
    let patch = required_number(version.patch, "patch")?;
    Ok(vec![format!(
        "={}",
        full_version(major, minor, patch, &version.prerelease)
    )])
}

fn expand_caret(version: &PartialVersion) -> Result<Vec<String>, String> {
    if version.major.is_open() {
        return Ok(Vec::new());
    }
    let major = required_number(version.major, "major")?;
    let lower_minor = version.minor.number().unwrap_or(0);
    let lower_patch = version.patch.number().unwrap_or(0);
    let lower = full_version(major, lower_minor, lower_patch, &version.prerelease);
    let upper = if version.minor.is_open() {
        (increment_component(major)?, 0, 0)
    } else if version.patch.is_open() {
        if major == 0 {
            (major, increment_component(lower_minor)?, 0)
        } else {
            (increment_component(major)?, 0, 0)
        }
    } else if major == 0 {
        if lower_minor == 0 {
            (0, 0, increment_component(lower_patch)?)
        } else {
            (0, increment_component(lower_minor)?, 0)
        }
    } else {
        (increment_component(major)?, 0, 0)
    };
    Ok(vec![
        format!(">={lower}"),
        upper_bound(upper.0, upper.1, upper.2),
    ])
}

fn expand_tilde(version: &PartialVersion) -> Result<Vec<String>, String> {
    if version.major.is_open() {
        return Ok(Vec::new());
    }
    let major = required_number(version.major, "major")?;
    let lower_minor = version.minor.number().unwrap_or(0);
    let lower_patch = version.patch.number().unwrap_or(0);
    let lower = full_version(major, lower_minor, lower_patch, &version.prerelease);
    let upper = if version.minor.is_open() {
        (increment_component(major)?, 0, 0)
    } else {
        (major, increment_component(lower_minor)?, 0)
    };
    Ok(vec![
        format!(">={lower}"),
        upper_bound(upper.0, upper.1, upper.2),
    ])
}

fn expand_comparison(
    operator: RangeOperator,
    version: &PartialVersion,
) -> Result<Vec<String>, String> {
    if version.major.is_open() {
        return Ok(match operator {
            RangeOperator::Greater | RangeOperator::Less => vec!["<0.0.0-0".to_owned()],
            RangeOperator::GreaterEq | RangeOperator::LessEq => Vec::new(),
            _ => unreachable!(),
        });
    }

    let major = required_number(version.major, "major")?;
    let lower_minor = version.minor.number().unwrap_or(0);
    let lower_patch = version.patch.number().unwrap_or(0);
    let lower = full_version(major, lower_minor, lower_patch, &version.prerelease);
    match operator {
        RangeOperator::GreaterEq => Ok(vec![format!(">={lower}")]),
        RangeOperator::Less => {
            if version.minor.is_open() {
                Ok(vec![upper_bound(major, 0, 0)])
            } else if version.patch.is_open() {
                Ok(vec![upper_bound(major, lower_minor, 0)])
            } else {
                Ok(vec![format!("<{lower}")])
            }
        }
        RangeOperator::Greater => {
            if version.minor.is_open() {
                Ok(vec![format!(">={}.0.0", increment_component(major)?)])
            } else if version.patch.is_open() {
                Ok(vec![format!(
                    ">={}.{}.0",
                    major,
                    increment_component(lower_minor)?
                )])
            } else {
                Ok(vec![format!(">{lower}")])
            }
        }
        RangeOperator::LessEq => {
            if version.minor.is_open() {
                Ok(vec![upper_bound(increment_component(major)?, 0, 0)])
            } else if version.patch.is_open() {
                Ok(vec![upper_bound(
                    major,
                    increment_component(lower_minor)?,
                    0,
                )])
            } else {
                Ok(vec![format!("<={lower}")])
            }
        }
        RangeOperator::Exact | RangeOperator::Tilde | RangeOperator::Caret => unreachable!(),
    }
}

fn expand_hyphen_range(
    lower: &PartialVersion,
    upper: &PartialVersion,
) -> Result<Vec<String>, String> {
    let lower_text = if lower.major.is_open() {
        None
    } else {
        let major = required_number(lower.major, "major")?;
        if lower.minor.is_open() {
            Some(format!(">={major}.0.0"))
        } else if lower.patch.is_open() {
            let minor = required_number(lower.minor, "minor")?;
            Some(format!(">={major}.{minor}.0"))
        } else {
            let minor = required_number(lower.minor, "minor")?;
            let patch = required_number(lower.patch, "patch")?;
            Some(format!(
                ">={}",
                full_version(major, minor, patch, &lower.prerelease)
            ))
        }
    };

    let upper_text = if upper.major.is_open() {
        None
    } else {
        let major = required_number(upper.major, "major")?;
        if let Some(patch) = upper.patch.number() {
            let minor = upper.minor.number().unwrap_or(0);
            Some(format!(
                "<={}",
                full_version(major, minor, patch, &upper.prerelease)
            ))
        } else if let Some(minor) = upper.minor.number() {
            Some(upper_bound(major, increment_component(minor)?, 0))
        } else {
            Some(upper_bound(increment_component(major)?, 0, 0))
        }
    };
    Ok([lower_text, upper_text].into_iter().flatten().collect())
}

fn required_number(component: PartialComponent, name: &str) -> Result<u64, String> {
    component
        .number()
        .ok_or_else(|| format!("missing numeric {name} version component"))
}

const NPM_MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn increment_component(value: u64) -> Result<u64, String> {
    let incremented = value
        .checked_add(1)
        .ok_or_else(|| "version component overflow".to_owned())?;
    if incremented > NPM_MAX_SAFE_INTEGER {
        return Err("version component exceeds npm's maximum safe integer".to_owned());
    }
    Ok(incremented)
}

fn full_version(major: u64, minor: u64, patch: u64, prerelease: &str) -> String {
    let mut version = format!("{major}.{minor}.{patch}");
    if !prerelease.is_empty() {
        version.push('-');
        version.push_str(prerelease);
    }
    version
}

fn upper_bound(major: u64, minor: u64, patch: u64) -> String {
    format!("<{}-0", full_version(major, minor, patch, ""))
}

fn split_hyphen_range(input: &str) -> Option<(&str, &str)> {
    let bytes = input.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'-' {
            continue;
        }
        let before = index.checked_sub(1).and_then(|index| bytes.get(index));
        let after = bytes.get(index + 1);
        if before.is_some_and(|byte| byte.is_ascii_whitespace())
            && after.is_some_and(|byte| byte.is_ascii_whitespace())
        {
            return Some((&input[..index], &input[index + 1..]));
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PartialComponent {
    Missing,
    Wildcard,
    Number(u64),
}

impl PartialComponent {
    fn is_open(self) -> bool {
        matches!(self, Self::Missing | Self::Wildcard)
    }

    fn is_wildcard(self) -> bool {
        matches!(self, Self::Wildcard)
    }

    fn number(self) -> Option<u64> {
        match self {
            Self::Number(value) => Some(value),
            Self::Missing | Self::Wildcard => None,
        }
    }
}

struct PartialVersion {
    major: PartialComponent,
    minor: PartialComponent,
    patch: PartialComponent,
    prerelease: String,
}

fn parse_partial_version(input: &str) -> Result<PartialVersion, String> {
    let input = input.strip_prefix('v').unwrap_or(input);
    if input.is_empty() {
        return Err("missing version".to_owned());
    }

    let without_build = if let Some((version, build)) = input.split_once('+') {
        if build.is_empty() {
            return Err("build metadata is empty".to_owned());
        }
        BuildMetadata::new(build).map_err(|error| format!("invalid build metadata: {error}"))?;
        version
    } else {
        input
    };
    let (core, prerelease) = if let Some((version, prerelease)) = without_build.split_once('-') {
        if prerelease.is_empty() {
            return Err("prerelease is empty".to_owned());
        }
        Prerelease::new(prerelease).map_err(|error| format!("invalid prerelease: {error}"))?;
        (version, prerelease.to_owned())
    } else {
        (without_build, String::new())
    };

    let mut parts = core.split('.');
    let major = parse_version_component(parts.next().unwrap_or_default())?;
    let minor = parts
        .next()
        .map_or(Ok(PartialComponent::Missing), parse_version_component)?;
    let patch = parts
        .next()
        .map_or(Ok(PartialComponent::Missing), parse_version_component)?;
    if parts.next().is_some() {
        return Err("too many version components".to_owned());
    }
    if major.is_wildcard() && (minor.number().is_some() || patch.number().is_some()) {
        return Err("numeric components cannot follow a wildcard major version".to_owned());
    }
    if minor == PartialComponent::Missing && patch != PartialComponent::Missing {
        return Err("patch version without minor version".to_owned());
    }
    if minor.is_wildcard() && patch.number().is_some() {
        return Err("numeric patch cannot follow a wildcard minor version".to_owned());
    }
    let full = major.number().is_some() && minor.number().is_some() && patch.number().is_some();
    if !prerelease.is_empty() && !full {
        return Err("prerelease requires a full version".to_owned());
    }
    Ok(PartialVersion {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn parse_version_component(input: &str) -> Result<PartialComponent, String> {
    if input == "*" || input.eq_ignore_ascii_case("x") {
        return Ok(PartialComponent::Wildcard);
    }
    if input.is_empty() || !input.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid numeric version component {input:?}"));
    }
    if input.len() > 1 && input.starts_with('0') {
        return Err(format!("leading zero in version component {input:?}"));
    }
    let value = input.parse::<u64>().map_err(|error| error.to_string())?;
    if value > NPM_MAX_SAFE_INTEGER {
        return Err("version component exceeds npm's maximum safe integer".to_owned());
    }
    Ok(PartialComponent::Number(value))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRequirements {
    pub paseo: Option<SemverRequirement>,
    pub app: Option<SemverRequirement>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginMedia {
    PackagePath(String),
    HttpsUrl(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginManifest {
    pub id: PluginId,
    pub name: Option<String>,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub media: Option<Vec<PluginMedia>>,
    /// Strict upstream requirements object. Legacy manifests without an
    /// explicit `paseo` requirement are accepted and keep `requirements` as
    /// parsed so callers can treat them as pre-0.8-compatible plugins.
    pub requirements: Option<PluginRequirements>,
    /// Validated build argv arrays. They are metadata for acquisition systems;
    /// this compiler never executes them.
    pub build: Option<Vec<Vec<String>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModuleSpecifier {
    /// Canonical plugin-relative module path using `/` separators.
    Local(String),
    /// Exact host module specifier. Host modules are not compiled by this crate.
    Host(String),
}

impl ModuleSpecifier {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Local(path) | Self::Host(path) => path,
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }
}

impl fmt::Display for ModuleSpecifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(path) => write!(formatter, "local:{path}"),
            Self::Host(specifier) => write!(formatter, "host:{specifier}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentHash(String);

impl ContentHash {
    pub fn sha256(bytes: &[u8]) -> Self {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(bytes);
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        Self(hex)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// What `CompiledModule::source` contains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleFormat {
    Esm,
    CommonJs,
    /// JSON or text, as an ES module with only a default export.
    Data,
}

/// Starts the keys of modules in packages that live outside the plugin.
pub(crate) const LINKED_DEPENDENCY_PREFIX: &str = "@linked/";

/// Whether a module key belongs to an npm package.
pub(crate) fn is_dependency_key(key: &str) -> bool {
    key.starts_with(LINKED_DEPENDENCY_PREFIX)
        || key.split('/').any(|segment| segment == "node_modules")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledModule {
    /// Transformed modern JavaScript. No TypeScript syntax remains.
    pub source: String,
    /// Runtime imports present in transformed output, deduplicated and sorted.
    /// Relative specifiers are resolved to canonical plugin-local keys.
    pub imports: Vec<ModuleSpecifier>,
    /// Type-only and other validation-only relative dependencies that were
    /// inspected but do not necessarily remain in executable output.
    pub validation_imports: Vec<ModuleSpecifier>,
    /// Resolution target for each import specifier exactly as it appears in
    /// transformed output. Boa loaders need this mapping when symlinks or
    /// aliases make the emitted specifier differ from the canonical graph key.
    pub resolved_imports: BTreeMap<String, ModuleSpecifier>,
    /// The same for `require()`, which a package can answer with another file.
    /// An optional dependency that is not installed is absent.
    pub resolved_requires: BTreeMap<String, ModuleSpecifier>,
    pub format: ModuleFormat,
    /// Whether the source uses `require`, `module` or `exports`, which no ES
    /// module loader provides.
    pub uses_commonjs: bool,
    /// Whether Node loads the file as an ES module. The default import of a
    /// CommonJS module is then always its `module.exports`.
    pub node_esm: bool,
    /// SHA-256 of `source`, lowercase hex.
    pub hash: ContentHash,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleGraph {
    pub entry: ModuleSpecifier,
    /// Keys are always `ModuleSpecifier::Local`; the enum is shared with import
    /// lists so runtime resolution does not depend on Oxc types.
    pub modules: BTreeMap<ModuleSpecifier, CompiledModule>,
}

impl ModuleGraph {
    pub fn entry_module(&self) -> Option<&CompiledModule> {
        self.modules.get(&self.entry)
    }

    /// Whether an ES module loader cannot run the graph as it is.
    pub fn uses_commonjs(&self) -> bool {
        self.modules
            .values()
            .any(|module| module.uses_commonjs || module.format == ModuleFormat::CommonJs)
    }

    /// Whether the graph contains code of npm packages.
    pub fn has_dependencies(&self) -> bool {
        self.modules
            .keys()
            .any(|key| is_dependency_key(key.as_str()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledPlugin {
    pub manifest: PluginManifest,
    pub server: Option<ModuleGraph>,
    pub client: Option<ModuleGraph>,
    /// Non-fatal parser/semantic/transform diagnostics retained in deterministic order.
    pub diagnostics: Vec<CompileDiagnostic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceSpan {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Advice,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticPhase {
    Parse,
    Semantic,
    Transform,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileDiagnostic {
    /// Canonical plugin-relative path using `/` separators.
    pub path: String,
    pub span: Option<SourceSpan>,
    pub message: String,
    pub severity: DiagnosticSeverity,
    pub phase: DiagnosticPhase,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError {
    pub path: PathBuf,
    pub kind: ManifestErrorKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestErrorKind {
    Missing,
    NotRegularFile,
    InvalidJson {
        message: String,
        line: usize,
        column: usize,
    },
    MissingField {
        field: String,
    },
    InvalidField {
        field: String,
        message: String,
    },
    InvalidId {
        value: String,
    },
    UnknownRequirement {
        field: String,
    },
    InvalidRequirement {
        field: String,
        value: String,
        message: String,
    },
    /// Missing `requirements.paseo` is upstream's legacy pre-0.8 signal.
    LegacyRequirements,
    ExpectedIdMismatch {
        expected: PluginId,
        actual: PluginId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingEntryError {
    pub directory: PathBuf,
    pub expected_client: &'static str,
    pub expected_server: &'static str,
    pub legacy_entry: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidEntryError {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleLocation {
    Client,
    Server,
    Shared,
    /// Code of an npm package, which runs wherever its importer does.
    Dependency,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundaryViolation {
    pub importer: String,
    pub imported: String,
    pub importer_location: ModuleLocation,
    pub imported_location: ModuleLocation,
    pub span: Option<SourceSpan>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsupportedModuleKind {
    DynamicImport,
    NodeBuiltin,
    UnknownNpm,
    UnknownSdk,
    HostPrivate,
    ClientOnly,
    ServerOnly,
    MissingRelative,
    UnsupportedExtension,
    AbsolutePath,
    GeneratedHelper,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedModule {
    pub importer: String,
    pub specifier: String,
    pub span: Option<SourceSpan>,
    pub kind: UnsupportedModuleKind,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IoError {
    pub path: PathBuf,
    pub operation: &'static str,
    pub kind: std::io::ErrorKind,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompileError {
    Manifest(ManifestError),
    MissingEntry(MissingEntryError),
    InvalidEntry(InvalidEntryError),
    BoundaryViolation(BoundaryViolation),
    UnsupportedModule(UnsupportedModule),
    TransformDiagnostics(Vec<CompileDiagnostic>),
    Io(IoError),
}

impl fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(error) => write!(
                formatter,
                "invalid plugin manifest {}: {}",
                error.path.display(),
                manifest_kind_message(&error.kind)
            ),
            Self::MissingEntry(error) => {
                if let Some(legacy) = &error.legacy_entry {
                    write!(
                        formatter,
                        "plugin uses legacy entry {legacy}; expected index.client.ts[x] and/or index.server.ts[x]"
                    )
                } else {
                    write!(
                        formatter,
                        "plugin entry points are missing in {}; expected {} and/or {}",
                        error.directory.display(),
                        error.expected_client,
                        error.expected_server
                    )
                }
            }
            Self::InvalidEntry(error) => write!(
                formatter,
                "invalid plugin entry {}: {}",
                error.path.display(),
                error.reason
            ),
            Self::BoundaryViolation(error) => formatter.write_str(&error.message),
            Self::UnsupportedModule(error) => formatter.write_str(&error.message),
            Self::TransformDiagnostics(diagnostics) => write!(
                formatter,
                "plugin transform failed with {} diagnostic(s)",
                diagnostics.len()
            ),
            Self::Io(error) => write!(
                formatter,
                "{} failed for {}: {}",
                error.operation,
                error.path.display(),
                error.message
            ),
        }
    }
}

fn manifest_kind_message(kind: &ManifestErrorKind) -> String {
    match kind {
        ManifestErrorKind::Missing => "manifest is missing".to_owned(),
        ManifestErrorKind::NotRegularFile => "manifest is not a regular file".to_owned(),
        ManifestErrorKind::InvalidJson {
            message,
            line,
            column,
        } => format!("invalid JSON at {line}:{column}: {message}"),
        ManifestErrorKind::MissingField { field } => format!("missing required field {field}"),
        ManifestErrorKind::InvalidField { field, message } => {
            format!("invalid field {field}: {message}")
        }
        ManifestErrorKind::InvalidId { value } => {
            format!("invalid id {value:?}; expected ^[a-z][a-z0-9-]*$")
        }
        ManifestErrorKind::UnknownRequirement { field } => {
            format!("unknown requirements field {field}")
        }
        ManifestErrorKind::InvalidRequirement {
            field,
            value,
            message,
        } => format!("invalid requirements.{field} {value:?}: {message}"),
        ManifestErrorKind::LegacyRequirements => {
            "missing requirements.paseo; legacy pre-0.8 plugin".to_owned()
        }
        ManifestErrorKind::ExpectedIdMismatch { expected, actual } => {
            format!("manifest id {actual} does not match expected id {expected}")
        }
    }
}

impl std::error::Error for CompileError {}

#[cfg(test)]
mod tests {
    use semver::Version;

    use super::SemverRequirement;

    fn requirement(source: &str) -> SemverRequirement {
        SemverRequirement::parse_npm(source).unwrap()
    }

    fn matches(requirement: &SemverRequirement, version: &str) -> bool {
        let version = Version::parse(version).unwrap();
        requirement
            .alternatives()
            .iter()
            .any(|alternative| alternative.matches(&version))
    }

    #[test]
    fn app_version_compatibility() {
        let stable = Version::new(0, 21, 1);
        let beta = Version::parse("0.21.1-beta.1").unwrap();
        assert!(requirement(">=0.21.0").matches_app_version(&stable));
        assert!(!requirement("^0.22.0").matches_app_version(&stable));
        assert!(requirement("1.x || >=0.21").matches_app_version(&stable));
        assert!(requirement(">=0.21.1").matches_app_version(&beta));
        assert!(!requirement("<0.21.1").matches_app_version(&beta));
        assert!(requirement(">=0.21.1-beta.0 <0.21.1").matches_app_version(&beta));
        assert!(SemverRequirement::parse_npm("a,b").is_err());
    }

    #[test]
    fn wildcard_build_metadata_does_not_change_app_matching() {
        for source in ["1.2.x+build", "1.2.X+ci.42", "1.2.*+build"] {
            let range = requirement(source);
            assert!(range.matches_app_version(&Version::parse("1.2.3-beta.1").unwrap()));
            assert!(range.matches_app_version(&Version::new(1, 2, 0)));
            assert!(!range.matches_app_version(&Version::new(1, 3, 0)));
        }
        for source in ["1.x+build", "1+build", "1.2+build", "^1.2+meta"] {
            let range = requirement(source);
            let plain = requirement(source.split_once('+').unwrap().0);
            for version in ["1.0.0", "1.2.0", "1.3.0", "2.0.0"] {
                assert_eq!(
                    matches(&range, version),
                    matches(&plain, version),
                    "{source} at {version}"
                );
            }
        }
        for source in ["1.x+", "1+bad..build", "1.2.x+", "1.2.x+bad..build"] {
            assert!(SemverRequirement::parse_npm(source).is_err());
        }
    }

    #[test]
    fn bare_full_versions_are_exact() {
        let requirement = requirement("1.2.3");
        assert!(matches(&requirement, "1.2.3"));
        assert!(!matches(&requirement, "1.2.4"));
        assert!(!matches(&requirement, "1.3.0"));
    }

    #[test]
    fn partial_versions_are_bounded_ranges() {
        let minor = requirement("1.2");
        assert!(matches(&minor, "1.2.0"));
        assert!(matches(&minor, "1.2.99"));
        assert!(!matches(&minor, "1.3.0"));

        let major = requirement("1.x");
        assert!(matches(&major, "1.99.0"));
        assert!(!matches(&major, "2.0.0"));
    }

    #[test]
    fn caret_ranges_follow_npm_zero_rules() {
        let nonzero = requirement("^1.2.3");
        assert!(matches(&nonzero, "1.9.0"));
        assert!(!matches(&nonzero, "2.0.0"));

        let zero_minor = requirement("^0.2.3");
        assert!(matches(&zero_minor, "0.2.9"));
        assert!(!matches(&zero_minor, "0.3.0"));

        let zero_patch = requirement("^0.0.3");
        assert!(matches(&zero_patch, "0.0.3"));
        assert!(!matches(&zero_patch, "0.0.4"));
    }

    #[test]
    fn comparator_sets_use_npm_partial_version_bounds() {
        let range = requirement(">=1.2.0 <2.0.0");
        assert!(matches(&range, "1.5.0"));
        assert!(!matches(&range, "2.0.0"));

        let greater = requirement(">1.2");
        assert!(matches(&greater, "1.3.0"));
        assert!(!matches(&greater, "1.2.99"));

        let less_or_equal = requirement("<=1.2");
        assert!(matches(&less_or_equal, "1.2.99"));
        assert!(!matches(&less_or_equal, "1.3.0"));
    }

    #[test]
    fn alternatives_and_hyphen_ranges_are_supported() {
        let alternatives = requirement("1.2.3 || >=2.0.0 <3.0.0");
        assert!(matches(&alternatives, "1.2.3"));
        assert!(matches(&alternatives, "2.5.0"));
        assert!(!matches(&alternatives, "1.2.4"));
        assert!(!matches(&alternatives, "3.0.0"));

        let hyphen = requirement("1.2.3 - 2.3.4");
        assert!(matches(&hyphen, "1.2.3"));
        assert!(matches(&hyphen, "2.3.4"));
        assert!(!matches(&hyphen, "2.3.5"));

        let partial_upper = requirement("1.2 - 2.3");
        assert!(matches(&partial_upper, "2.3.99"));
        assert!(!matches(&partial_upper, "2.4.0"));
    }

    #[test]
    fn prerelease_bounds_do_not_broaden_to_other_prereleases() {
        let requirement = requirement("^1.2.3-alpha");
        assert!(matches(&requirement, "1.2.3-beta"));
        assert!(!matches(&requirement, "1.3.0-beta"));
    }

    #[test]
    fn partial_greater_does_not_admit_upper_boundary_prerelease() {
        let range = requirement(">1 <2.0.0");
        assert!(!matches(&range, "1.9.9"));
        assert!(!matches(&range, "2.0.0-beta.1"));
        assert!(!matches(&range, "2.0.0"));
    }

    #[test]
    fn tilde_arrow_is_npm_tilde_syntax() {
        let range = requirement("~>1.2.3");
        assert!(matches(&range, "1.2.3"));
        assert!(matches(&range, "1.2.9"));
        assert!(!matches(&range, "1.3.0"));
    }

    #[test]
    fn wildcard_hyphen_ranges_follow_npm_bounds() {
        let range = requirement("1.x - 2.x");
        assert!(matches(&range, "1.0.0"));
        assert!(matches(&range, "2.99.0"));
        assert!(!matches(&range, "0.99.0"));
        assert!(!matches(&range, "3.0.0"));

        let partial_upper = requirement("1.2 - 2.3");
        assert!(matches(&partial_upper, "1.2.0"));
        assert!(matches(&partial_upper, "2.3.99"));
        assert!(!matches(&partial_upper, "2.4.0"));
    }

    #[test]
    fn exact_and_partial_ranges_keep_npm_prerelease_gating() {
        let exact = requirement("1.2.3-alpha");
        assert!(matches(&exact, "1.2.3-alpha"));
        assert!(!matches(&exact, "1.2.3-beta"));
        assert!(!matches(&exact, "1.2.3"));

        let partial = requirement("1.2");
        assert!(matches(&partial, "1.2.4"));
        assert!(!matches(&partial, "1.2.4-beta"));
    }

    #[test]
    fn stable_caret_and_tilde_ranges_do_not_admit_unrelated_prereleases() {
        let caret = requirement("^1.2.3");
        assert!(matches(&caret, "1.3.0"));
        assert!(!matches(&caret, "1.3.0-beta"));
        assert!(!matches(&caret, "2.0.0-beta"));

        let tilde = requirement("~1.2.3");
        assert!(matches(&tilde, "1.2.9"));
        assert!(!matches(&tilde, "1.2.9-beta"));
        assert!(!matches(&tilde, "1.3.0-beta"));
    }

    #[test]
    fn prerelease_hyphen_endpoints_gate_only_matching_prerelease_tuples() {
        let range = requirement("1.2.3-alpha - 2.3.4-beta");
        assert!(matches(&range, "1.2.3-beta"));
        assert!(matches(&range, "2.3.4-alpha"));
        assert!(matches(&range, "2.0.0"));
        assert!(!matches(&range, "2.0.0-beta"));
    }

    #[test]
    fn alternatives_cover_stable_and_prerelease_ranges() {
        let range = requirement("1.2.3 || >=2.0.0-alpha <2.1.0");
        assert!(matches(&range, "1.2.3"));
        assert!(matches(&range, "2.0.0-beta"));
        assert!(matches(&range, "2.0.5"));
        assert!(!matches(&range, "2.0.5-beta"));
        assert!(!matches(&range, "2.1.0"));
    }

    #[test]
    fn rejects_non_npm_or_overbroad_syntax() {
        for source in ["1.2.3,1.2.4", "1.x.3", "1.2.3-"] {
            assert!(
                SemverRequirement::parse_npm(source).is_err(),
                "{source} must be rejected"
            );
        }
    }
}
