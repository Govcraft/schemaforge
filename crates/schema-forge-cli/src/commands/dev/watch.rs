//! Notice saved project files by polling.
//!
//! Projects have a few dozen small files, and polling also works where change
//! notifications do not: container bind mounts and network filesystems.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const INTERVAL: Duration = Duration::from_millis(250);

type Snapshot = BTreeMap<PathBuf, (Option<SystemTime>, u64)>;

/// The files whose content decides what `serve` runs.
#[derive(Debug, Clone)]
pub struct WatchedPaths {
    pub schemas: PathBuf,
    pub policies: PathBuf,
    pub files: Vec<PathBuf>,
}

pub struct Watcher {
    paths: WatchedPaths,
    seen: Snapshot,
}

impl Watcher {
    pub fn new(paths: WatchedPaths) -> Self {
        let seen = snapshot(&paths);
        Self { paths, seen }
    }

    /// Wait for a change, then until the files stop changing, and return the
    /// paths that were added, edited, or removed.
    ///
    /// Safe to cancel: a change is only consumed when this returns.
    pub async fn changed(&mut self) -> Vec<PathBuf> {
        let mut previous = snapshot(&self.paths);
        loop {
            tokio::time::sleep(INTERVAL).await;
            let current = snapshot(&self.paths);
            // An editor may write a file in several steps; wait for it to settle.
            if current == previous && current != self.seen {
                let changed = difference(&self.seen, &current);
                self.seen = current;
                return changed;
            }
            previous = current;
        }
    }
}

fn snapshot(paths: &WatchedPaths) -> Snapshot {
    let mut snapshot = Snapshot::new();
    let mut record = |path: PathBuf| {
        if let Ok(metadata) = std::fs::metadata(&path) {
            snapshot.insert(path, (metadata.modified().ok(), metadata.len()));
        }
    };
    for path in matching(&paths.schemas, "schema") {
        record(path);
    }
    for path in matching(&paths.policies, "cedar") {
        record(path);
    }
    paths.files.iter().cloned().for_each(record);
    snapshot
}

fn matching(root: &Path, extension: &str) -> Vec<PathBuf> {
    let root = glob::Pattern::escape(&root.to_string_lossy());
    glob::glob(&format!("{root}/**/*.{extension}"))
        .map(|paths| paths.flatten().collect())
        .unwrap_or_default()
}

fn difference(before: &Snapshot, after: &Snapshot) -> Vec<PathBuf> {
    before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_edits_additions_and_removals_but_not_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let schemas = dir.path().join("schemas");
        std::fs::create_dir(&schemas).unwrap();
        let edited = schemas.join("a.schema");
        let removed = schemas.join("b.schema");
        let added = schemas.join("c.schema");
        std::fs::write(&edited, "one").unwrap();
        std::fs::write(&removed, "two").unwrap();
        let mut watcher = Watcher::new(WatchedPaths {
            schemas: schemas.clone(),
            policies: dir.path().join("missing"),
            files: vec![],
        });

        std::fs::write(schemas.join("notes.txt"), "ignored").unwrap();
        let quiet = tokio::time::timeout(INTERVAL * 3, watcher.changed()).await;
        assert!(quiet.is_err());

        std::fs::write(&edited, "longer").unwrap();
        std::fs::remove_file(&removed).unwrap();
        std::fs::write(&added, "three").unwrap();
        let changed = tokio::time::timeout(Duration::from_secs(10), watcher.changed())
            .await
            .unwrap();
        assert_eq!(changed, vec![edited, removed, added]);
    }
}
