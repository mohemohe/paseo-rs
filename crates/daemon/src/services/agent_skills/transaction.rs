use super::*;
use std::collections::HashSet;
use uuid::Uuid;

const PREFIX: &str = ".paseo-skills-transaction-";
const OWNER: &str = "paseo-skills-transaction";
const JOURNAL: &str = "transaction.json";
const RECOVERED_V1_JOURNAL: &str = "transaction.v1-recovered.json";

fn is_transaction_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(PREFIX))
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Capturing,
    Converging,
    Committed,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Journal {
    owner: String,
    version: u8,
    config_home: Option<PathBuf>,
    phase: Phase,
    previous_selection: Selection,
    next_selection: Selection,
    entries: Vec<Entry>,
    // Older upstream journals use the persisted selection alone as commit marker.
    // Reconcile and uninstall leave it unchanged and need an explicit marker.
    #[serde(default)]
    explicit_commit: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    live_path: PathBuf,
    kind: Kind,
    backup_path: Option<PathBuf>,
    link: Option<DirectoryLink>,
}

#[derive(Serialize, Deserialize)]
struct DirectoryLink {
    original: PathBuf,
    target: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl DirectoryLink {
    fn capture(live: &Path) -> io::Result<Self> {
        let target = live.canonicalize()?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            let info = target.metadata()?;
            (info.dev(), info.ino())
        };
        Ok(Self {
            original: fs::read_link(live)?,
            target,
            #[cfg(unix)]
            identity,
        })
    }

    fn verified(&self) -> io::Result<&Path> {
        let info = self.target.symlink_metadata()?;
        if !info.is_dir() || self.target.canonicalize()? != self.target {
            return Err(io::Error::other("skill link target replaced"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (info.dev(), info.ino()) != self.identity {
                return Err(io::Error::other("skill link target identity changed"));
            }
        }
        Ok(&self.target)
    }
}

struct Transaction {
    dir: PathBuf,
    journal: Journal,
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(info) => Ok(Some(info)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn backup_name(index: usize, name: &str) -> PathBuf {
    Path::new("backup").join(index.to_string()).join(name)
}

// Anchor the name at its parent so creating the root doesn't change its lock.
fn root_lock_key(root: &Path) -> io::Result<String> {
    use std::fmt::Write;

    let root = match root.canonicalize() {
        Ok(real) => real,
        Err(err) if err.kind() == io::ErrorKind::NotFound => std::path::absolute(root)?,
        Err(err) => return Err(err),
    };
    for parent in root.ancestors().skip(1) {
        let anchor = match parent.canonicalize() {
            Ok(real) => real,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let relative = root.strip_prefix(parent).unwrap();
        #[cfg(unix)]
        let mut key = {
            use std::os::unix::fs::MetadataExt;
            let meta = anchor.metadata()?;
            format!("{:x}-{:x}-", meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let mut key = {
            let mut prefix = String::new();
            for byte in anchor.as_os_str().as_encoded_bytes() {
                write!(prefix, "{byte:02x}").unwrap();
            }
            prefix.push('-');
            prefix
        };
        for byte in relative.as_os_str().as_encoded_bytes() {
            write!(key, "{byte:02x}").unwrap();
        }
        return Ok(format!("{:x}", Sha256::digest(key.as_bytes())));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "missing skills root parent",
    ))
}

#[cfg(unix)]
fn prepare_lock_dir(dir: &Path, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    if let Err(err) = fs::DirBuilder::new().mode(0o700).create(dir)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(err);
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("untrusted skills lock directory {}", dir.display()),
        ));
    }
    Ok(())
}

fn root_lock_dir(home: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = fs::metadata(home)?.uid();
        let dir = PathBuf::from(format!("/tmp/paseo-skills-locks-{uid}"));
        prepare_lock_dir(&dir, uid)?;
        Ok(dir)
    }
    #[cfg(not(unix))]
    {
        let dir = home.join(".paseo-skills-locks");
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

fn open_lock_file(path: &Path) -> io::Result<fs::File> {
    fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

// Lock then verify: the path may be cleaned up or replaced while we wait for
// the lock. Re-check that the opened inode is still the one at the path, and
// refresh its timestamps so periodic /tmp cleanup leaves held locks alone.
fn lock_file(file: fs::File, path: &Path) -> io::Result<fs::File> {
    let mut file = file;
    loop {
        file.lock()?;
        #[cfg(unix)]
        let current = {
            use std::os::unix::fs::MetadataExt;
            let opened = file.metadata()?;
            match fs::metadata(path) {
                Ok(meta) => (meta.dev(), meta.ino()) == (opened.dev(), opened.ino()),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    false
                }
                Err(err) => return Err(err),
            }
        };
        #[cfg(not(unix))]
        let current = true;
        if current {
            let now = std::time::SystemTime::now();
            let _ = file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now));
            return Ok(file);
        }
        drop(file);
        file = open_lock_file(path)?;
    }
}

fn lock(path: &Path) -> io::Result<fs::File> {
    let file = open_lock_file(path)?;
    lock_file(file, path)
}

#[cfg(unix)]
fn move_noreplace(stage: &Path, live: &Path) -> io::Result<()> {
    let kind = fs::symlink_metadata(stage)?.file_type();
    if kind.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(stage)?, live)?;
        fs::remove_file(stage)
    } else if kind.is_dir() {
        fs::create_dir(live)?;
        if let Err(err) = fs::rename(stage, live) {
            let _ = fs::remove_dir(live);
            return Err(err);
        }
        Ok(())
    } else {
        fs::hard_link(stage, live)?;
        fs::remove_file(stage)
    }
}

#[cfg(not(unix))]
fn move_noreplace(stage: &Path, live: &Path) -> io::Result<()> {
    if metadata(live)?.is_some() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(stage, live)
}

// A crash between create_dir(live) and rename in move_noreplace leaves an
// empty directory at live. Only that leftover is cleared, and only when the
// staged source is itself a real directory (move_noreplace creates live only
// for directories; files and symlinks do not go through create_dir). A
// non-directory source or a non-empty live stays as an existing entry.
fn restore_staged_move(stage: &Path, live: &Path) -> io::Result<()> {
    match move_noreplace(stage, live) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let stage_is_dir = metadata(stage)?.is_some_and(|m| m.file_type().is_dir());
            let empty_dir = metadata(live)?.is_some_and(|m| m.file_type().is_dir())
                && fs::read_dir(live)?.next().is_none();
            if !stage_is_dir || !empty_dir {
                return Err(err);
            }
            fs::remove_dir(live)?;
            move_noreplace(stage, live)
        }
        result => result,
    }
}

impl Targets {
    // Keep the pre-Gemini journal index for Codex.
    pub(super) fn roots(&self) -> [&Path; 4] {
        [
            &self.active[0],
            &self.active[1],
            &self.legacy,
            &self.active[2],
        ]
    }

    pub(super) fn lock_roots(&self, home: &Path) -> io::Result<Vec<fs::File>> {
        // Serialize creation of missing roots without creating skill directories
        // during status/import. Existing roots may be shared via symlinks.
        let mut locks = vec![lock(&home.join(".paseo-skills-home.lock"))?];
        let dir = root_lock_dir(home)?;
        let mut keys = std::collections::BTreeSet::new();
        for root in self.roots() {
            match root_lock_key(root) {
                Ok(key) => keys.insert(key),
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(err),
                // Unusable roots should only fail when written to.
                Err(_) => continue,
            };
        }
        for key in keys {
            locks.push(lock(&dir.join(format!("{key}.lock")))?);
        }
        Ok(locks)
    }

    pub(super) fn recover(&self, committed: &Selection) -> io::Result<()> {
        self.visit_transactions(|tx| {
            let j = &tx.journal;
            if j.version == 1 {
                return tx.recover_v1();
            }
            if !tx.belongs_to(self)? {
                return Ok(());
            }
            if matches!(j.phase, Phase::Converging)
                && (j.explicit_commit || committed != &j.next_selection)
            {
                if committed != &j.previous_selection {
                    return Err(io::Error::other(format!(
                        "cannot safely recover {}",
                        tx.dir.display()
                    )));
                }
                tx.restore(self)?;
            }
            tx.discard()
        })
    }

    // Enumeration errors in the legacy root's parent are ignored: it is not a
    // write target, and our own transactions live under active[0]'s parent.
    fn visit_transactions(
        &self,
        visit: impl FnMut(Transaction) -> io::Result<()>,
    ) -> io::Result<()> {
        self.visit_transaction_journals(JOURNAL, false, visit)
    }

    // A recovered v1 journal keeps its staged delete copies without
    // transaction.json; look them up so they are not taken for a foreign
    // daemon's unfinished change.
    fn visit_recovered_v1_transactions(
        &self,
        visit: impl FnMut(Transaction) -> io::Result<()>,
    ) -> io::Result<()> {
        // Unreadable recovered journals are skipped: their stage then falls
        // through to the unknown-stage check instead of failing the save.
        self.visit_transaction_journals(RECOVERED_V1_JOURNAL, true, visit)
    }

    fn visit_transaction_journals(
        &self,
        journal_name: &str,
        skip_journal_errors: bool,
        mut visit: impl FnMut(Transaction) -> io::Result<()>,
    ) -> io::Result<()> {
        for root in self.roots() {
            let ignore = root == self.legacy;
            let parent = root.parent().unwrap();
            if !parent.is_dir() {
                continue;
            }
            let items = match fs::read_dir(parent) {
                Ok(items) => items,
                Err(_) if ignore => continue,
                Err(err) => return Err(err),
            };
            for item in items {
                let item = match item {
                    Ok(item) => item,
                    Err(_) if ignore => break,
                    Err(err) => return Err(err),
                };
                let name = item.file_name();
                if !is_transaction_name(&name) {
                    continue;
                }
                let is_dir = match item.file_type() {
                    Ok(kind) => kind.is_dir(),
                    Err(_) if ignore => continue,
                    Err(err) => return Err(err),
                };
                if !is_dir {
                    continue;
                }
                let dir = item.path();
                let path = dir.join(journal_name);
                let skip = ignore || skip_journal_errors;
                let bytes = match metadata(&path) {
                    Ok(Some(meta)) if meta.is_file() => match fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(_) if skip => continue,
                        Err(err) => return Err(err),
                    },
                    Ok(_) => continue,
                    Err(_) if skip => continue,
                    Err(err) => return Err(err),
                };
                let Ok(journal) = serde_json::from_slice::<Journal>(&bytes) else {
                    continue;
                };
                let tx = Transaction { dir, journal };
                if tx.valid(self) {
                    visit(tx)?;
                }
            }
        }
        Ok(())
    }

    fn check_foreign_transactions(&self, names: &HashSet<&str>) -> io::Result<()> {
        self.visit_transactions(|tx| {
            let journal = &tx.journal;
            if journal.version == 2
                && matches!(journal.phase, Phase::Converging)
                && !tx.belongs_to(self)?
                && journal.entries.iter().any(|entry| {
                    names.iter().any(|name| {
                        self.roots()
                            .iter()
                            .any(|root| root.join(name) == entry.live_path)
                    })
                })
            {
                return Err(io::Error::other(format!(
                    "another Paseo daemon has an unfinished skills change in {}",
                    tx.dir.display()
                )));
            }
            Ok(())
        })?;
        // Another home's daemon keeps its journal in its own home, so only the
        // staged delete directory is visible through a shared root. Only
        // transactions whose journal is valid and owned by this home count as
        // our own; a shared root's parent can show another home's transaction.
        // A valid Committed journal is already finished, so its leftover stage
        // is not an unfinished change either.
        let mut known = HashSet::new();
        self.visit_transactions(|tx| {
            if tx.journal.version != 2
                || matches!(tx.journal.phase, Phase::Committed)
                || tx.belongs_to(self)?
            {
                known.insert(tx.dir.file_name().unwrap().to_os_string());
            }
            Ok(())
        })?;
        self.visit_recovered_v1_transactions(|tx| {
            if tx.journal.version == 1 {
                known.insert(tx.dir.file_name().unwrap().to_os_string());
            }
            Ok(())
        })?;
        for root in self.roots() {
            let ignore = root == self.legacy;
            if !root.is_dir() {
                continue;
            }
            let items = match fs::read_dir(root) {
                Ok(items) => items,
                Err(err)
                    if ignore
                        || matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            for item in items {
                let item = match item {
                    Ok(item) => item,
                    Err(_) if ignore => break,
                    Err(err) => return Err(err),
                };
                let name = item.file_name();
                if !is_transaction_name(&name) {
                    continue;
                }
                let is_dir = match item.file_type() {
                    Ok(kind) => kind.is_dir(),
                    Err(_) if ignore => continue,
                    Err(err) => return Err(err),
                };
                if !is_dir || known.contains(&name) {
                    continue;
                }
                let stage = root.join(&name);
                for skill in names {
                    let present = match metadata(&stage.join(skill)) {
                        Ok(meta) => meta.is_some(),
                        Err(_) if ignore => false,
                        Err(err) => return Err(err),
                    };
                    if present {
                        return Err(io::Error::other(format!(
                            "another Paseo daemon has an unfinished skills change in {}",
                            stage.display()
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    // None means the frozen plan no longer converges. Roll back before replanning.
    pub(super) fn transact(
        &self,
        previous: &Selection,
        frozen: &Plan,
        finish: impl FnOnce() -> io::Result<Option<Status>>,
    ) -> io::Result<Option<Status>> {
        let plan = &frozen.status;
        if !plan.ops.is_empty() || previous != &plan.selection {
            fn selected(selection: &Selection) -> HashSet<&str> {
                match selection {
                    Selection::All => catalog().into_keys().collect(),
                    Selection::Custom { skills } => skills.iter().map(String::as_str).collect(),
                }
            }
            let mut names: HashSet<_> = plan.ops.iter().map(|op| op.name.as_str()).collect();
            if previous != &plan.selection {
                let current: HashSet<_> = catalog()
                    .into_iter()
                    .filter_map(|(name, data)| data.is_some().then_some(name))
                    .collect();
                names.extend(
                    selected(previous)
                        .symmetric_difference(&selected(&plan.selection))
                        .copied()
                        .filter(|name| current.contains(name)),
                );
            }
            self.check_foreign_transactions(&names)?;
        }
        if plan.ops.is_empty() && frozen.revision == self.revision()? {
            return finish();
        }
        let mut tx = Transaction::capture(self, previous, plan)?;
        let result = (|| {
            if frozen.revision != self.revision()? {
                return Ok(None);
            }
            tx.write(Phase::Converging)?;
            tx.stage_deletes()?;
            let names = catalog();
            for op in plan.ops.iter().filter(|op| op.kind != Kind::Delete) {
                for root in &self.active {
                    let live = root.join(&op.name);
                    let data = names[op.name.as_str()];
                    let link = tx
                        .journal
                        .entries
                        .iter()
                        .find(|entry| entry.live_path == live)
                        .and_then(|entry| entry.link.as_ref());
                    if let (Some(link), Some(_)) = (link, data) {
                        if fs::read_link(&live)? != link.original
                            || live.canonicalize()? != link.target
                        {
                            return Err(io::Error::other("skill link changed during update"));
                        }
                        sync(link.verified()?, data)?;
                    } else {
                        sync(&live, data)?;
                    }
                }
                if self.distinct_legacy(&op.name) {
                    sync(&self.legacy.join(&op.name), None)?;
                }
            }
            let result = finish()?;
            if result.is_some() && tx.journal.explicit_commit {
                tx.write(Phase::Committed)?;
            }
            Ok(result)
        })();
        if matches!(result, Ok(Some(_))) {
            // Once committed, cleanup failure is retried on the next operation.
            if let Err(error) = tx.discard() {
                tracing::warn!(%error, "skills transaction cleanup deferred");
            }
        } else {
            if !matches!(tx.journal.phase, Phase::Capturing) {
                tx.restore(self)?;
            }
            tx.discard()?;
        }
        result
    }
}

impl Transaction {
    fn write(&mut self, phase: Phase) -> io::Result<()> {
        self.journal.phase = phase;
        let tmp = self.dir.join("transaction.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.journal)?)?;
        fs::rename(tmp, self.dir.join(JOURNAL))
    }

    fn belongs_to(&self, targets: &Targets) -> io::Result<bool> {
        match &self.journal.config_home {
            Some(home) => Ok(normalize_config_home(home)? == targets.config_home),
            None => Ok(false),
        }
    }

    fn recover_v1(&self) -> io::Result<()> {
        // No owner is recorded. Only undo staged deletions into vacant paths.
        for entry in &self.journal.entries {
            if entry.kind == Kind::Delete
                && let Some(stage) = &entry.backup_path
                && stage.is_absolute()
                && metadata(stage)?.is_some()
                && let Err(err) = restore_staged_move(stage, &entry.live_path)
                && err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(err);
            }
        }
        fs::rename(self.dir.join(JOURNAL), self.dir.join(RECOVERED_V1_JOURNAL))
    }

    fn valid(&self, targets: &Targets) -> bool {
        if self.journal.owner != OWNER
            || !matches!(
                (self.journal.version, &self.journal.config_home),
                (1, None) | (2, Some(_))
            )
        {
            return false;
        }
        let names = catalog();
        for entry in &self.journal.entries {
            let live = &entry.live_path;
            let Some(index) = targets
                .roots()
                .iter()
                .position(|root| live.parent() == Some(*root))
            else {
                return false;
            };
            let Some(name) = live.file_name().and_then(|s| s.to_str()) else {
                return false;
            };
            if !names.contains_key(name) {
                return false;
            }
            if let Some(backup) = &entry.backup_path {
                let root = targets.roots()[index];
                let stage = root.join(self.dir.file_name().unwrap());
                if entry.kind == Kind::Delete && *backup == stage.join(name) {
                    if stage.is_symlink() {
                        return false;
                    }
                } else if *backup != backup_name(index, name)
                    || self.dir.join("backup").is_symlink()
                    || self.dir.join(backup).parent().unwrap().is_symlink()
                {
                    return false;
                }
            }
        }
        true
    }

    fn capture(targets: &Targets, previous: &Selection, plan: &Status) -> io::Result<Self> {
        let parent = targets.active[0].parent().unwrap();
        let dir = parent.join(format!("{PREFIX}{}", Uuid::new_v4()));
        fs::create_dir_all(parent)?;
        fs::create_dir(&dir)?;
        let mut tx = Self {
            dir,
            journal: Journal {
                owner: OWNER.into(),
                version: 2,
                config_home: Some(targets.config_home.clone()),
                phase: Phase::Capturing,
                previous_selection: previous.clone(),
                next_selection: plan.selection.clone(),
                entries: vec![],
                explicit_commit: previous == &plan.selection,
            },
        };
        let result = (|| {
            tx.write(Phase::Capturing)?;
            let mut seen = HashSet::new();
            // A shared root must be journaled under its active writer. Keep
            // the original backup indices, visiting legacy Codex last.
            let roots = targets.roots();
            for index in [0, 1, 3, 2] {
                let root = roots[index];
                if !seen.insert(root.canonicalize().unwrap_or_else(|_| root.to_owned())) {
                    continue;
                }
                for op in &plan.ops {
                    let live = root.join(&op.name);
                    let mut link = None;
                    let backup_path = match metadata(&live)? {
                        None => None,
                        Some(_) if op.kind == Kind::Delete => {
                            Some(root.join(tx.dir.file_name().unwrap()).join(&op.name))
                        }
                        Some(info) => {
                            let backup = backup_name(index, &op.name);
                            let source = if info.is_symlink() && live.is_dir() {
                                let captured = DirectoryLink::capture(&live)?;
                                let source = captured.target.clone();
                                link = Some(captured);
                                source
                            } else {
                                live.clone()
                            };
                            let dest = tx.dir.join(&backup);
                            fs::create_dir_all(dest.parent().unwrap())?;
                            copy_entry(&source, &dest)?;
                            Some(backup)
                        }
                    };
                    tx.journal.entries.push(Entry {
                        live_path: live,
                        kind: op.kind,
                        backup_path,
                        link,
                    });
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            fs::remove_dir_all(&tx.dir)?;
            return Err(error);
        }
        Ok(tx)
    }

    fn stage_deletes(&self) -> io::Result<()> {
        for entry in &self.journal.entries {
            if entry.kind == Kind::Delete
                && let Some(path) = &entry.backup_path
            {
                fs::create_dir_all(path.parent().unwrap())?;
                fs::rename(&entry.live_path, path)?;
            }
        }
        Ok(())
    }

    fn discard(&self) -> io::Result<()> {
        for entry in &self.journal.entries {
            if let Some(path) = &entry.backup_path
                && path.is_absolute()
            {
                let stage = path.parent().unwrap();
                if metadata(stage)?.is_some() {
                    fs::remove_dir_all(stage)?;
                }
            }
        }
        fs::remove_dir_all(&self.dir)
    }

    fn restore(&self, targets: &Targets) -> io::Result<()> {
        let names = catalog();
        let mut restored = HashSet::new();
        for entry in &self.journal.entries {
            let live = &entry.live_path;
            let name = live.file_name().unwrap().to_str().unwrap();
            let live = if let Some(link) = &entry.link {
                // Legacy pruning never follows a directory symlink.
                if live.parent() == Some(&targets.legacy) || names[name].is_none() {
                    continue;
                }
                match link.verified() {
                    Ok(target) => target,
                    Err(error) => {
                        if let Some(path) = &entry.backup_path {
                            let backup = self.dir.join(path);
                            if metadata(&backup)?.is_some() {
                                let saved = self.quarantine(entry, &backup)?;
                                tracing::warn!(
                                    %error,
                                    path = %live.display(),
                                    backup = %saved.display(),
                                    "cannot verify skill link target during rollback"
                                );
                            }
                        }
                        continue;
                    }
                }
            } else {
                live.as_path()
            };
            let backup = entry.backup_path.as_ref().map(|p| self.dir.join(p));
            let info = metadata(live)?;
            // Distinct active roots can also link to the same skill directory.
            if entry.kind != Kind::Delete
                && entry.live_path.parent() != Some(&targets.legacy)
                && names[name].is_some()
                && info.as_ref().is_some_and(|m| m.is_dir())
                && !restored.insert(live.canonicalize()?)
            {
                continue;
            }
            let mut original_dir = false;
            if let Some(path) = &backup {
                let Some(original) = metadata(path)? else {
                    if entry.kind == Kind::Delete || self.quarantine_path(entry).exists() {
                        continue;
                    }
                    return Err(io::Error::other(format!(
                        "missing skills backup {}",
                        path.display()
                    )));
                };
                if info.is_none() {
                    fs::create_dir_all(live.parent().unwrap())?;
                    if entry.kind == Kind::Delete
                        && entry.backup_path.as_ref().unwrap().is_absolute()
                    {
                        fs::rename(path, live)?;
                    } else {
                        copy_entry(path, live)?;
                    }
                    continue;
                }
                original_dir = original.is_dir();
            } else if entry.kind == Kind::Delete || info.is_none() {
                continue;
            }

            // Only undo our own output. A recreated path or edited file belongs
            // to the concurrent writer, even if a staged original also exists.
            let directory = info.is_some_and(|m| m.is_dir());
            if directory
                && entry.kind != Kind::Delete
                && entry.live_path.parent() != Some(&targets.legacy)
                && let Some(bytes) = names[name]
            {
                for (rel, expected) in [
                    (SKILL, bytes),
                    (MANIFEST, manifest_bytes(bytes)?.as_slice()),
                ] {
                    let file = live.join(rel);
                    if metadata(&file)?.is_some_and(|m| m.is_file()) && fs::read(&file)? == expected
                    {
                        fs::remove_file(file)?;
                    }
                }
            }
            if let Some(path) = backup {
                let conflict = if original_dir && directory {
                    merge_missing(&path, live)?
                } else {
                    !same_entry(&path, live)?
                };
                if conflict {
                    self.quarantine(entry, &path)?;
                }
            } else if directory && !live.is_symlink() && fs::read_dir(live)?.next().is_none() {
                fs::remove_dir(live)?;
            }
        }
        Ok(())
    }

    fn quarantine(&self, entry: &Entry, path: &Path) -> io::Result<PathBuf> {
        let mut dest = self.quarantine_path(entry);
        while metadata(&dest)?.is_some() {
            dest = dest.with_extension(Uuid::new_v4().to_string());
        }
        fs::rename(path, &dest)?;
        Ok(dest)
    }

    fn quarantine_path(&self, entry: &Entry) -> PathBuf {
        let backup = entry.backup_path.as_ref().unwrap();
        let parent = if backup.is_absolute() {
            entry.live_path.parent().unwrap()
        } else {
            self.dir.parent().unwrap()
        };
        let id = self.dir.file_name().unwrap().to_string_lossy();
        let name = entry.live_path.file_name().unwrap().to_string_lossy();
        parent.join(format!(
            ".paseo-skills-recovered-{name}-{}",
            id.trim_start_matches(PREFIX)
        ))
    }
}

fn copy_entry(src: &Path, dst: &Path) -> io::Result<()> {
    let info = src.symlink_metadata()?;
    if info.is_symlink() {
        let target = fs::read_link(src)?;
        #[cfg(unix)]
        return std::os::unix::fs::symlink(target, dst);
        #[cfg(windows)]
        return if src.is_dir() {
            std::os::windows::fs::symlink_dir(target, dst)
        } else {
            std::os::windows::fs::symlink_file(target, dst)
        };
    }
    if info.is_dir() {
        fs::create_dir(dst)?;
        for child in fs::read_dir(src)? {
            let child = child?;
            copy_entry(&child.path(), &dst.join(child.file_name()))?;
        }
        fs::set_permissions(dst, info.permissions())?;
    } else if info.is_file() {
        fs::copy(src, dst)?;
        fs::File::open(dst)?.set_modified(info.modified()?)?;
    } else {
        return Err(io::Error::other("unsupported skill file type"));
    }
    Ok(())
}

fn same_entry(src: &Path, dst: &Path) -> io::Result<bool> {
    let a = src.symlink_metadata()?;
    let b = dst.symlink_metadata()?;
    if a.is_symlink() && b.is_symlink() {
        return Ok(fs::read_link(src)? == fs::read_link(dst)?);
    }
    Ok(a.is_file()
        && b.is_file()
        && a.permissions() == b.permissions()
        && fs::read(src)? == fs::read(dst)?)
}

fn merge_missing(src: &Path, dst: &Path) -> io::Result<bool> {
    let mut conflict = false;
    for child in fs::read_dir(src)? {
        let child = child?;
        let source = child.path();
        let target = dst.join(child.file_name());
        match metadata(&target)? {
            None => copy_entry(&source, &target)?,
            Some(info) if info.is_dir() && child.file_type()?.is_dir() => {
                conflict |= info.permissions() != child.metadata()?.permissions();
                conflict |= merge_missing(&source, &target)?;
            }
            Some(_) => conflict |= !same_entry(&source, &target)?,
        }
    }
    Ok(conflict)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Targets, Selection) {
        let home = tempfile::tempdir().unwrap();
        let targets = Targets::new(home.path(), &home.path().join("config")).unwrap();
        let selection = Selection::Custom {
            skills: vec!["paseo".into()],
        };
        (home, targets, selection)
    }

    fn seed(dir: &Path, contents: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(SKILL), contents).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn missing_link_target_preserves_backup_and_restores_other_root() {
        let (home, targets, next) = fixture();
        let original = home.path().join("original");
        seed(&original, "old");
        fs::create_dir_all(&targets.active[0]).unwrap();
        std::os::unix::fs::symlink(&original, targets.active[0].join("paseo")).unwrap();
        let removed = targets.active[1].join("paseo-help");
        seed(&removed, "help");
        let plan = targets.scan(String::new(), next).unwrap();
        let mut tx = Transaction::capture(&targets, &Selection::All, &plan).unwrap();
        tx.write(Phase::Converging).unwrap();
        tx.stage_deletes().unwrap();
        assert!(!removed.exists());
        let linked = tx
            .journal
            .entries
            .iter()
            .find(|e| e.link.is_some())
            .unwrap();
        let saved = tx.quarantine_path(linked);
        fs::remove_dir_all(&original).unwrap();

        targets.recover(&Selection::All).unwrap();
        assert!(!tx.dir.exists());
        assert_eq!(fs::read(saved.join(SKILL)).unwrap(), b"old");
        assert_eq!(fs::read(removed.join(SKILL)).unwrap(), b"help");
        targets.recover(&Selection::All).unwrap();
    }

    #[test]
    fn v1_recovery_only_restores_vacant_staged_deletes_once() {
        let (_home, targets, next) = fixture();
        let id = format!("{PREFIX}{}", Uuid::new_v4());
        let dir = targets.active[0].parent().unwrap().join(&id);
        fs::create_dir_all(&dir).unwrap();
        let mut entries = vec![];
        for root in &targets.active[..2] {
            let stage = root.join(&id).join("paseo-help");
            seed(&stage, "old");
            entries.push(serde_json::json!({
                "kind": Kind::Delete, "livePath": root.join("paseo-help"), "backupPath": stage
            }));
        }
        let live = targets.active[0].join("paseo-help");
        let occupied = targets.active[1].join("paseo-help");
        seed(&occupied, "new");
        let journal = serde_json::json!({
            "owner": OWNER, "version": 1, "phase": "converging",
            "previousSelection": Selection::All, "nextSelection": next, "entries": entries
        });
        fs::write(dir.join(JOURNAL), journal.to_string()).unwrap();
        targets.recover(&next).unwrap();
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
        assert_eq!(fs::read(occupied.join(SKILL)).unwrap(), b"new");
        assert!(dir.join("transaction.v1-recovered.json").is_file());
        fs::remove_dir_all(&occupied).unwrap();
        targets.recover(&next).unwrap();
        assert!(!occupied.exists());
        let staged = targets.active[1].join(id).join("paseo-help");
        assert_eq!(fs::read(staged.join(SKILL)).unwrap(), b"old");
    }

    #[test]
    fn v1_recovery_restores_staged_delete_over_empty_leftover_directory() {
        let (_home, targets, next) = fixture();
        let id = format!("{PREFIX}{}", Uuid::new_v4());
        let dir = targets.active[0].parent().unwrap().join(&id);
        fs::create_dir_all(&dir).unwrap();
        let live = targets.active[0].join("paseo-help");
        // Simulates a crash after create_dir(live) and before rename.
        fs::create_dir_all(&live).unwrap();
        let stage = targets.active[0].join(&id).join("paseo-help");
        seed(&stage, "old");
        let journal = serde_json::json!({
            "owner": OWNER, "version": 1, "phase": "converging",
            "previousSelection": Selection::All, "nextSelection": next,
            "entries": [{
                "kind": Kind::Delete, "livePath": live, "backupPath": stage
            }]
        });
        fs::write(dir.join(JOURNAL), journal.to_string()).unwrap();
        targets.recover(&next).unwrap();
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
        assert!(!stage.exists());
        assert!(dir.join("transaction.v1-recovered.json").is_file());
    }

    #[test]
    fn v1_recovered_stage_does_not_block_later_save() {
        let (_home, targets, next) = fixture();
        let id = format!("{PREFIX}{}", Uuid::new_v4());
        let dir = targets.active[0].parent().unwrap().join(&id);
        fs::create_dir_all(&dir).unwrap();
        let live = targets.active[0].join("paseo-help");
        seed(&live, "new");
        let stage = targets.active[0].join(&id).join("paseo-help");
        seed(&stage, "old");
        let journal = serde_json::json!({
            "owner": OWNER, "version": 1, "phase": "converging",
            "previousSelection": Selection::All, "nextSelection": next, "entries": [{
                "kind": Kind::Delete, "livePath": live, "backupPath": stage
            }]
        });
        fs::write(dir.join(JOURNAL), journal.to_string()).unwrap();
        targets.recover(&next).unwrap();
        assert!(dir.join(RECOVERED_V1_JOURNAL).is_file());
        assert_eq!(fs::read(stage.join(SKILL)).unwrap(), b"old");

        let plan = targets.plan(String::new(), next).unwrap();
        targets
            .save(Selection::All, plan, &["paseo-help".into()], |_| Ok(()))
            .unwrap();
        assert_eq!(fs::read(stage.join(SKILL)).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_recovered_v1_journal_does_not_block_unrelated_save() {
        use std::os::unix::fs::PermissionsExt;
        let (_home, targets, next) = fixture();
        let id = format!("{PREFIX}{}", Uuid::new_v4());
        let dir = targets.active[0].parent().unwrap().join(&id);
        fs::create_dir_all(&dir).unwrap();
        let bundle = BUNDLE
            .iter()
            .find(|(name, _)| *name == "paseo-help")
            .unwrap()
            .1;
        let live = targets.active[0].join("paseo-help");
        for root in &targets.active {
            sync(&root.join("paseo-help"), Some(bundle)).unwrap();
        }
        let stage = targets.active[0].join(&id).join("paseo-help");
        seed(&stage, "old");
        let journal = serde_json::json!({
            "owner": OWNER, "version": 1, "phase": "converging",
            "previousSelection": Selection::All, "nextSelection": next, "entries": [{
                "kind": Kind::Delete, "livePath": live, "backupPath": stage
            }]
        });
        fs::write(dir.join(JOURNAL), journal.to_string()).unwrap();
        targets.recover(&next).unwrap();
        let recovered = dir.join(RECOVERED_V1_JOURNAL);
        assert!(recovered.is_file());
        assert_eq!(fs::read(stage.join(SKILL)).unwrap(), b"old");
        fs::set_permissions(&recovered, fs::Permissions::from_mode(0o000)).unwrap();
        // Running as root bypasses file permissions; skip the assertion.
        if fs::read(&recovered).is_ok() {
            fs::set_permissions(&recovered, fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }
        let selection = Selection::Custom {
            skills: vec!["paseo".into(), "paseo-help".into()],
        };
        let result = targets
            .plan(String::new(), selection.clone())
            .and_then(|plan| targets.save(selection, plan, &[], |_| Ok(())));
        fs::set_permissions(&recovered, fs::Permissions::from_mode(0o644)).unwrap();
        result.unwrap();
        assert!(targets.active[0].join("paseo").join(SKILL).is_file());
        assert_eq!(fs::read(stage.join(SKILL)).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_recovered_v1_journal_still_blocks_overlapping_save() {
        use std::os::unix::fs::PermissionsExt;
        let (_home, targets, next) = fixture();
        let id = format!("{PREFIX}{}", Uuid::new_v4());
        let dir = targets.active[0].parent().unwrap().join(&id);
        fs::create_dir_all(&dir).unwrap();
        let live = targets.active[0].join("paseo-help");
        seed(&live, "new");
        let stage = targets.active[0].join(&id).join("paseo-help");
        seed(&stage, "old");
        let journal = serde_json::json!({
            "owner": OWNER, "version": 1, "phase": "converging",
            "previousSelection": Selection::All, "nextSelection": next, "entries": [{
                "kind": Kind::Delete, "livePath": live, "backupPath": stage
            }]
        });
        fs::write(dir.join(JOURNAL), journal.to_string()).unwrap();
        targets.recover(&next).unwrap();
        let recovered = dir.join(RECOVERED_V1_JOURNAL);
        assert!(recovered.is_file());
        fs::set_permissions(&recovered, fs::Permissions::from_mode(0o000)).unwrap();
        // Running as root bypasses file permissions; skip the assertion.
        if fs::read(&recovered).is_ok() {
            fs::set_permissions(&recovered, fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }
        let selection = Selection::Custom {
            skills: vec!["paseo".into(), "paseo-help".into()],
        };
        let result = targets
            .plan(String::new(), selection.clone())
            .and_then(|plan| targets.save(selection, plan, &[], |_| Ok(())));
        fs::set_permissions(&recovered, fs::Permissions::from_mode(0o644)).unwrap();
        let err = result.unwrap_err();
        assert!(err.to_string().contains("another Paseo daemon"));
        assert_eq!(fs::read(stage.join(SKILL)).unwrap(), b"old");
    }

    #[test]
    fn foreign_committed_stage_in_shared_root_does_not_block_save() {
        let (home, targets, _) = fixture();
        let other = Targets::new(home.path(), &home.path().join("other")).unwrap();
        let live = targets.active[0].join("paseo");
        seed(&live, "old");
        let empty = Selection::Custom { skills: vec![] };
        let plan = targets.scan(String::new(), empty.clone()).unwrap();
        let mut tx = Transaction::capture(&targets, &Selection::All, &plan).unwrap();
        tx.write(Phase::Committed).unwrap();
        tx.stage_deletes().unwrap();
        assert!(!live.exists());
        let stage = targets.active[0]
            .join(tx.dir.file_name().unwrap())
            .join("paseo");
        assert!(stage.is_dir());

        let idle = other.plan(String::new(), empty).unwrap();
        assert!(idle.status.ops.is_empty());
        other.save(Selection::All, idle, &[], |_| Ok(())).unwrap();
        assert!(stage.is_dir());
    }

    #[test]
    fn foreign_staged_delete_blocks_overlapping_save_only() {
        let (home, targets, _) = fixture();
        let other = Targets::new(home.path(), &home.path().join("other")).unwrap();
        let live = targets.active[0].join("paseo");
        seed(&live, "old");
        let empty = Selection::Custom { skills: vec![] };
        let plan = targets.scan(String::new(), empty.clone()).unwrap();
        let mut tx = Transaction::capture(&targets, &Selection::All, &plan).unwrap();
        tx.write(Phase::Converging).unwrap();
        tx.stage_deletes().unwrap();
        assert!(!live.exists());

        other.recover(&empty).unwrap();
        let idle = other.plan(String::new(), empty.clone()).unwrap();
        assert!(idle.status.ops.is_empty());
        other.save(empty.clone(), idle, &[], |_| Ok(())).unwrap();
        // A newly installed copy makes the same deletion appear in the plan.
        let second = other.active[1].join("paseo");
        seed(&second, "new");
        let delete = other.plan(String::new(), empty).unwrap();
        let err = other
            .save(Selection::All, delete, &["paseo".into()], |_| Ok(()))
            .unwrap_err();
        assert_eq!(fs::read(second.join(SKILL)).unwrap(), b"new");
        assert!(err.to_string().contains("another Paseo daemon"));
        assert!(!live.exists());
        targets.recover(&Selection::All).unwrap();
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
    }

    #[test]
    fn persistence_failure_restores_updates_deletes_and_preserves_external_edits() {
        let (_home, targets, next) = fixture();
        let live = targets.active[0].join("paseo");
        let removed = targets.active[1].join("paseo-help");
        seed(&live, "old");
        seed(&removed, "old help");
        fs::write(removed.join("notes"), "personal").unwrap();
        let plan = targets.plan(String::new(), next).unwrap();
        let result = targets.save(Selection::All, plan, &["paseo-help".into()], |_| {
            assert!(!removed.exists());
            assert_eq!(fs::read(live.join(SKILL))?, BUNDLE[0].1);
            seed(&removed, "concurrent");
            fs::write(live.join("extra"), "keep")?;
            Err(io::Error::other("read-only config"))
        });
        assert_eq!(result.unwrap_err().to_string(), "read-only config");
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
        assert_eq!(fs::read(live.join("extra")).unwrap(), b"keep");
        assert!(!live.join(MANIFEST).exists());
        assert!(!targets.active[2].join("paseo").exists());
        assert_eq!(fs::read(removed.join(SKILL)).unwrap(), b"concurrent");
        assert_eq!(fs::read(removed.join("notes")).unwrap(), b"personal");
        let saved = fs::read_dir(&targets.active[1])
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".paseo-skills-recovered-")
            })
            .unwrap();
        assert_eq!(fs::read(saved.path().join(SKILL)).unwrap(), b"old help");
    }

    #[test]
    fn interrupted_save_uses_persisted_selection_and_ignores_unowned_directories() {
        for committed in [false, true] {
            let (_home, targets, next) = fixture();
            let removed = targets.legacy.join("paseo-help");
            seed(&removed, "original");
            let live = targets.active[0].join("paseo");
            seed(&live, "old");
            let plan = targets.scan(String::new(), next.clone()).unwrap();
            let mut tx = Transaction::capture(&targets, &Selection::All, &plan).unwrap();
            tx.write(Phase::Converging).unwrap();
            tx.stage_deletes().unwrap();
            sync(&live, Some(BUNDLE[0].1)).unwrap();
            let unrelated = tx.dir.with_file_name(format!("{PREFIX}unrelated"));
            fs::create_dir(&unrelated).unwrap();
            fs::write(unrelated.join(JOURNAL), "{}").unwrap();
            let selection = if committed { next } else { Selection::All };
            targets.recover(&selection).unwrap();
            targets.recover(&selection).unwrap();
            assert!(!tx.dir.exists());
            assert!(unrelated.is_dir());
            assert_eq!(removed.exists(), !committed);
            let expected = if committed { BUNDLE[0].1 } else { b"old" };
            assert_eq!(fs::read(live.join(SKILL)).unwrap(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn long_symlink_target_has_fixed_length_lock_key() {
        let (home, targets, _) = fixture();
        let shared = home.path().join("a".repeat(200));
        let root = &targets.active[0];
        fs::create_dir(&shared).unwrap();
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&shared, root).unwrap();
        let key = root_lock_key(root).unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(key, root_lock_key(&shared).unwrap());
        let _locks = targets.lock_roots(home.path()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shared_root_locks_across_homes() {
        let (home, targets, _) = fixture();
        let (other_home, other, _) = fixture();
        let root = &targets.active[0];
        fs::create_dir_all(root).unwrap();
        fs::create_dir_all(other.active[0].parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root, &other.active[0]).unwrap();
        let _locks = targets.lock_roots(home.path()).unwrap();
        let probe = probe_lock(other_home.path(), &other.active[0]);
        assert!(matches!(
            probe.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_group_writable_lock_dir() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let home = tempfile::tempdir().unwrap();
        let uid = fs::metadata(home.path()).unwrap().uid();
        let dir = home.path().join("locks");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(
            prepare_lock_dir(&dir, uid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[cfg(unix)]
    #[test]
    fn move_noreplace_preserves_existing_directory() {
        let home = tempfile::tempdir().unwrap();
        let live = home.path().join("live");
        let stage = home.path().join("stage");
        fs::create_dir(&live).unwrap();
        seed(&stage, "old");
        assert_eq!(
            move_noreplace(&stage, &live).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(fs::read_dir(&live).unwrap().next().is_none());
        assert_eq!(fs::read(stage.join(SKILL)).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn move_noreplace_preserves_staged_symlink() {
        let home = tempfile::tempdir().unwrap();
        let live = home.path().join("live");
        let stage = home.path().join("stage");
        fs::create_dir(&live).unwrap();
        std::os::unix::fs::symlink("target", &stage).unwrap();
        assert_eq!(
            move_noreplace(&stage, &live).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(fs::read_dir(&live).unwrap().next().is_none());
        assert_eq!(fs::read_link(stage).unwrap(), Path::new("target"));
    }

    #[test]
    fn move_noreplace_restores_directory() {
        let home = tempfile::tempdir().unwrap();
        let live = home.path().join("live");
        let stage = home.path().join("stage");
        seed(&stage, "old");
        move_noreplace(&stage, &live).unwrap();
        assert!(!stage.exists());
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn restore_preserves_empty_live_for_staged_file() {
        let home = tempfile::tempdir().unwrap();
        let live = home.path().join("live");
        let stage = home.path().join("stage");
        fs::create_dir(&live).unwrap();
        fs::write(&stage, "old file").unwrap();
        assert_eq!(
            restore_staged_move(&stage, &live).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(fs::read_dir(&live).unwrap().next().is_none());
        assert_eq!(fs::read(&stage).unwrap(), b"old file");
    }

    #[cfg(unix)]
    #[test]
    fn restore_preserves_empty_live_for_staged_symlink() {
        let home = tempfile::tempdir().unwrap();
        let live = home.path().join("live");
        let stage = home.path().join("stage");
        let target = home.path().join("target");
        fs::create_dir(&live).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), "kept").unwrap();
        std::os::unix::fs::symlink("target", &stage).unwrap();
        assert_eq!(
            restore_staged_move(&stage, &live).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(fs::read_dir(&live).unwrap().next().is_none());
        assert_eq!(fs::read_link(&stage).unwrap(), Path::new("target"));
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"kept");
    }

    #[test]
    fn foreign_staged_delete_blocks_selection_only_save() {
        let (home, targets, _) = fixture();
        let other = Targets::new(home.path(), &home.path().join("other")).unwrap();
        let live = targets.active[0].join("paseo");
        seed(&live, "old");
        let empty = Selection::Custom { skills: vec![] };
        let plan = targets.scan(String::new(), empty.clone()).unwrap();
        let mut tx = Transaction::capture(&targets, &Selection::All, &plan).unwrap();
        tx.write(Phase::Converging).unwrap();
        tx.stage_deletes().unwrap();
        assert!(!live.exists());

        let idle = other.plan(String::new(), empty).unwrap();
        assert!(idle.status.ops.is_empty());
        let err = other
            .save(Selection::All, idle, &[], |_| panic!("unexpected persist"))
            .unwrap_err();
        assert!(err.to_string().contains("unfinished skills change"));
    }

    #[cfg(unix)]
    #[test]
    fn foreign_staged_delete_in_shared_root_blocks_selection_only_save() {
        use std::os::unix::fs::symlink;
        let (_home, targets, _) = fixture();
        let other_home = tempfile::tempdir().unwrap();
        let other = Targets::new(other_home.path(), &other_home.path().join("config")).unwrap();
        // Share every skill root through a symlink into the first home.
        for (root, shared) in other.roots().into_iter().zip(targets.roots()) {
            fs::create_dir_all(root.parent().unwrap()).unwrap();
            symlink(shared, root).unwrap();
        }
        let live = targets.active[0].join("paseo");
        seed(&live, "old");
        let empty = Selection::Custom { skills: vec![] };
        let plan = targets.scan(String::new(), empty.clone()).unwrap();
        let mut tx = Transaction::capture(&targets, &Selection::All, &plan).unwrap();
        tx.write(Phase::Converging).unwrap();
        tx.stage_deletes().unwrap();
        assert!(!live.exists());

        let idle = other.plan(String::new(), empty.clone()).unwrap();
        assert!(idle.status.ops.is_empty());
        let err = other
            .save(Selection::All, idle, &[], |_| panic!("unexpected persist"))
            .unwrap_err();
        assert!(err.to_string().contains("unfinished skills change"));

        // Touching only unrelated skill names is still allowed.
        let idle = other.plan(String::new(), empty.clone()).unwrap();
        let (_, confirmation) = other
            .save(
                Selection::Custom {
                    skills: vec!["paseo-help".into()],
                },
                idle,
                &[],
                |_| Ok(()),
            )
            .unwrap();
        assert!(confirmation.is_none());

        // The owner treats its own transaction as known and can recover it.
        targets.recover(&Selection::All).unwrap();
        assert!(!tx.dir.exists());
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
    }

    fn probe_lock(home: &Path, root: &Path) -> fs::File {
        let key = root_lock_key(root).unwrap();
        fs::File::open(root_lock_dir(home).unwrap().join(format!("{key}.lock"))).unwrap()
    }

    #[test]
    fn retired_skill_selection_change_ignores_staged_retired_delete() {
        let (home, targets, _) = fixture();
        let other = Targets::new(home.path(), &home.path().join("other")).unwrap();
        for root in &targets.active {
            for (name, bytes) in BUNDLE {
                sync(&root.join(name), Some(bytes)).unwrap();
            }
        }
        let retired = &RETIRED[0];
        let live = targets.active[0].join(retired);
        seed(&live, "old");
        let current = Selection::Custom {
            skills: BUNDLE.iter().map(|(name, _)| (*name).to_owned()).collect(),
        };
        let plan = targets.scan(String::new(), current.clone()).unwrap();
        assert_eq!(plan.ops.len(), 1);
        assert_eq!(plan.ops[0].name, *retired);
        assert_eq!(plan.ops[0].kind, Kind::Delete);
        let mut tx = Transaction::capture(&targets, &current, &plan).unwrap();
        tx.write(Phase::Converging).unwrap();
        tx.stage_deletes().unwrap();
        assert!(!live.exists());

        let plan = other.plan(String::new(), current.clone()).unwrap();
        assert!(plan.status.ops.is_empty());
        let mut persisted = false;
        let result = other.save(Selection::All, plan, &[], |_| {
            persisted = true;
            Ok(())
        });
        let (_, confirmation) = result.unwrap();
        assert!(persisted);
        assert!(confirmation.is_none());
        targets.recover(&current).unwrap();
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn replaced_lock_path_reacquires_instead_of_holding_stale_inode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("root.lock");
        let held = lock(&path).unwrap();
        let stale = open_lock_file(&path).unwrap();
        let contender = {
            let path = path.clone();
            std::thread::spawn(move || lock_file(stale, &path).unwrap())
        };
        // Replace the path with a new inode while the contender is locked out
        // of the old one, then release the old lock.
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"").unwrap();
        drop(held);
        let locked = contender.join().unwrap();

        let probe = open_lock_file(&path).unwrap();
        assert!(matches!(
            probe.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(locked);
        assert!(probe.try_lock().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn read_only_root_needs_no_local_lock() {
        use std::os::unix::fs::PermissionsExt;

        let (home, targets, _) = fixture();
        let root = &targets.active[0];
        fs::create_dir_all(root).unwrap();
        let original = root.metadata().unwrap().permissions();
        fs::set_permissions(root, fs::Permissions::from_mode(0o555)).unwrap();
        let locks = targets.lock_roots(home.path());
        fs::set_permissions(root, original).unwrap();
        let _locks = locks.unwrap();
        assert!(fs::read_dir(root).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_roots_lock_once() {
        let (home, targets, _) = fixture();
        let shared = home.path().join("shared");
        fs::create_dir(&shared).unwrap();
        for root in &targets.active[..2] {
            fs::create_dir_all(root.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&shared, root).unwrap();
        }
        let locks = targets.lock_roots(home.path()).unwrap();
        assert_eq!(locks.len(), 4); // Home and three distinct roots.
    }

    #[test]
    fn missing_root_keeps_lock_after_creation() {
        let (home, targets, _) = fixture();
        let root = &targets.active[0];
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        let _locks = targets.lock_roots(home.path()).unwrap();
        assert!(!root.exists());
        fs::create_dir(root).unwrap();
        let probe = probe_lock(home.path(), root);
        assert!(matches!(
            probe.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn config_aliases_accept_each_others_journals() {
        let (home, _, next) = fixture();
        let config = home.path().join("config");
        let alias = home.path().join("alias");
        fs::create_dir(&config).unwrap();
        std::os::unix::fs::symlink(&config, &alias).unwrap();
        let real = Targets::new(home.path(), &config).unwrap();
        let linked = Targets::new(home.path(), &alias).unwrap();
        assert_eq!(linked.config_home, real.config_home);
        for (writer, reader) in [(&real, &linked), (&linked, &real)] {
            let plan = writer.scan(String::new(), next.clone()).unwrap();
            let mut tx = Transaction::capture(writer, &Selection::All, &plan).unwrap();
            assert!(tx.valid(reader) && tx.belongs_to(reader).unwrap());
            tx.journal.config_home = Some(alias.clone()); // Older journal.
            assert!(tx.valid(reader) && tx.belongs_to(reader).unwrap());
        }
    }

    #[test]
    fn shared_roots_serialize_and_ignore_another_configs_journal() {
        let (home, targets, next) = fixture();
        let other = Targets::new(home.path(), &home.path().join("other")).unwrap();
        let live = targets.active[0].join("paseo");
        seed(&live, "old");
        let locks = targets.lock_roots(home.path()).unwrap();
        let probe = probe_lock(home.path(), &other.active[0]);
        assert!(matches!(
            probe.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        let plan = targets.scan(String::new(), next.clone()).unwrap();
        let mut tx = Transaction::capture(&targets, &Selection::All, &plan).unwrap();
        tx.write(Phase::Converging).unwrap();
        sync(&live, Some(BUNDLE[0].1)).unwrap();
        drop(locks);
        let _locks = other.lock_roots(home.path()).unwrap();
        other.recover(&Selection::All).unwrap();
        other.recover(&next).unwrap();
        assert!(tx.dir.exists());
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), BUNDLE[0].1);
        targets.recover(&Selection::All).unwrap();
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn failed_save_restores_linked_skill_in_shared_codex_gemini_root() {
        use std::os::unix::fs::symlink;
        let (home, targets, next) = fixture();
        let original = home.path().join("original");
        seed(&original, "old");
        fs::create_dir_all(&targets.legacy).unwrap();
        let gemini = &targets.active[2];
        fs::create_dir_all(gemini.parent().unwrap()).unwrap();
        symlink(&targets.legacy, gemini).unwrap();
        symlink(&original, targets.legacy.join("paseo")).unwrap();

        let plan = targets.plan(String::new(), next).unwrap();
        let result = targets.save(Selection::All, plan, &[], |_| {
            assert_eq!(fs::read(original.join(SKILL))?, BUNDLE[0].1);
            Err(io::Error::other("save failed"))
        });
        assert_eq!(result.unwrap_err().to_string(), "save failed");
        assert_eq!(fs::read_link(gemini.join("paseo")).unwrap(), original);
        assert_eq!(fs::read(original.join(SKILL)).unwrap(), b"old");
        assert!(!original.join(MANIFEST).exists());
    }

    #[cfg(unix)]
    #[test]
    fn rollback_after_link_swap_only_restores_original_target() {
        use std::os::unix::fs::symlink;
        let (home, targets, next) = fixture();
        let original = home.path().join("original");
        let replacement = home.path().join("replacement");
        seed(&original, "old");
        sync(&replacement, Some(BUNDLE[0].1)).unwrap();
        fs::create_dir_all(&targets.active[0]).unwrap();
        let live = targets.active[0].join("paseo");
        symlink("../../original", &live).unwrap();
        let plan = targets.plan(String::new(), next).unwrap();
        let result = targets.save(Selection::All, plan, &[], |_| {
            assert_eq!(fs::read(original.join(SKILL))?, BUNDLE[0].1);
            fs::remove_file(&live)?;
            symlink(&replacement, &live)?;
            Err(io::Error::other("save failed"))
        });
        assert_eq!(result.unwrap_err().to_string(), "save failed");
        assert_eq!(fs::read_link(live).unwrap(), replacement);
        assert_eq!(fs::read(original.join(SKILL)).unwrap(), b"old");
        assert!(!original.join(MANIFEST).exists());
        assert_eq!(fs::read(replacement.join(SKILL)).unwrap(), BUNDLE[0].1);
        assert!(replacement.join(MANIFEST).exists());
    }

    #[test]
    fn stale_plan_rechecks_confirmation_before_writing() {
        let (_home, targets, next) = fixture();
        let plan = targets.plan(String::new(), next).unwrap();
        let new = targets.active[1].join("paseo-help");
        seed(&new, "other writer");
        let (_, confirmation) = targets
            .save(Selection::All, plan, &[], |_| panic!("unexpected save"))
            .unwrap();
        assert_eq!(confirmation.unwrap().removals, ["paseo-help"]);
        assert_eq!(fs::read(new.join(SKILL)).unwrap(), b"other writer");
        assert!(!targets.active[0].join("paseo").exists());
    }

    #[test]
    fn blocked_gemini_parent_allows_locking_and_status() {
        let (home, targets, _) = fixture();
        fs::create_dir(home.path().join(".gemini")).unwrap();
        fs::write(home.path().join(".gemini/config"), "blocked").unwrap();

        let locks = targets.lock_roots(home.path()).unwrap();
        assert_eq!(locks.len(), 4); // Home and the three remaining roots.
        targets.recover(&Selection::All).unwrap();
        let status = targets.scan(String::new(), Selection::All).unwrap();
        assert!(matches!(status.state, super::super::State::NotInstalled));
    }

    #[test]
    fn blocked_last_root_rolls_back_earlier_writes() {
        let (home, targets, next) = fixture();
        fs::create_dir(home.path().join(".gemini")).unwrap();
        fs::write(home.path().join(".gemini/config"), "blocked").unwrap();
        let plan = targets.plan(String::new(), next).unwrap();
        assert!(targets.converge(plan, false).is_err());
        targets.recover(&Selection::All).unwrap();
        assert!(!targets.active[0].join("paseo").exists());
        assert!(!targets.active[1].join("paseo").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rollback_follows_relative_directory_link_but_refuses_managed_file_link() {
        use std::os::unix::fs::symlink;
        let (home, targets, next) = fixture();
        let shared = home.path().join("shared");
        seed(&shared, "old");
        fs::create_dir_all(&targets.active[0]).unwrap();
        let link = targets.active[0].join("paseo");
        symlink("../../shared", &link).unwrap();
        let blocked = targets.active[2].join("paseo");
        fs::create_dir_all(&blocked).unwrap();
        let outside = home.path().join("private");
        fs::write(&outside, "private").unwrap();
        symlink(&outside, blocked.join(SKILL)).unwrap();
        let plan = targets.plan(String::new(), next).unwrap();
        assert!(targets.converge(plan, false).is_err());
        assert_eq!(fs::read_link(link).unwrap(), Path::new("../../shared"));
        assert_eq!(fs::read(shared.join(SKILL)).unwrap(), b"old");
        assert_eq!(fs::read(outside).unwrap(), b"private");
        assert!(blocked.join(SKILL).is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_legacy_root_does_not_block_active_save() {
        use std::os::unix::fs::PermissionsExt;
        let (_home, targets, next) = fixture();
        fs::create_dir_all(&targets.legacy).unwrap();
        fs::set_permissions(&targets.legacy, fs::Permissions::from_mode(0o300)).unwrap();
        // Running as root bypasses directory permissions; skip the assertion.
        if fs::read_dir(&targets.legacy).is_ok() {
            fs::set_permissions(&targets.legacy, fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let plan = targets.plan(String::new(), next).unwrap();
        let result = targets.save(Selection::All, plan, &[], |_| Ok(()));
        fs::set_permissions(&targets.legacy, fs::Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
        assert!(targets.active[0].join("paseo").join(SKILL).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_legacy_parent_does_not_block_recover_or_save() {
        use std::os::unix::fs::PermissionsExt;
        let (_home, targets, next) = fixture();
        let parent = targets.legacy.parent().unwrap().to_path_buf();
        fs::create_dir_all(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();
        // Running as root bypasses directory permissions; skip the assertion.
        if fs::read_dir(&parent).is_ok() {
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let result = targets.recover(&Selection::All).and_then(|_| {
            let plan = targets.plan(String::new(), next)?;
            targets.save(Selection::All, plan, &[], |_| Ok(()))
        });
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
        assert!(targets.active[0].join("paseo").join(SKILL).is_file());
    }

    #[test]
    fn manual_backup_directory_with_transaction_prefix_is_ignored() {
        let (_home, targets, _) = fixture();
        let backup = targets.active[0].join(format!("{PREFIX}backup"));
        seed(&backup.join("paseo"), "backup");
        let empty = Selection::Custom { skills: vec![] };
        let idle = targets.plan(String::new(), empty).unwrap();
        assert!(idle.status.ops.is_empty());
        targets.save(Selection::All, idle, &[], |_| Ok(())).unwrap();
        assert_eq!(
            fs::read(backup.join("paseo").join(SKILL)).unwrap(),
            b"backup"
        );
    }

    #[cfg(unix)]
    #[test]
    fn foreign_staged_delete_through_shared_agents_directory_blocks_save() {
        use std::os::unix::fs::symlink;
        let (_home, targets, _) = fixture();
        let other_home = tempfile::tempdir().unwrap();
        let other = Targets::new(other_home.path(), &other_home.path().join("config")).unwrap();
        // Share the whole .agents directory so the other home sees this home's
        // transaction directory as if it were its own root parent entry.
        let agents = targets.active[0].parent().unwrap().to_path_buf();
        fs::create_dir_all(&agents).unwrap();
        symlink(&agents, other.active[0].parent().unwrap()).unwrap();
        let live = targets.active[0].join("paseo");
        seed(&live, "old");
        let empty = Selection::Custom { skills: vec![] };
        let plan = targets.scan(String::new(), empty.clone()).unwrap();
        let mut tx = Transaction::capture(&targets, &Selection::All, &plan).unwrap();
        tx.write(Phase::Converging).unwrap();
        tx.stage_deletes().unwrap();
        assert!(!live.exists());

        let idle = other.plan(String::new(), empty).unwrap();
        assert!(idle.status.ops.is_empty());
        let err = other
            .save(Selection::All, idle, &[], |_| panic!("unexpected persist"))
            .unwrap_err();
        assert!(err.to_string().contains("unfinished skills change"));

        targets.recover(&Selection::All).unwrap();
        assert!(!tx.dir.exists());
        assert_eq!(fs::read(live.join(SKILL)).unwrap(), b"old");
    }
}
