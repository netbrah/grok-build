//! Records startup AGENTS.md paths for a session.
//!
//! `seed` stores the cwd-to-git-root files discovered at agent build.
//! `check_path` can walk from a later file toward the git root and return
//! nested instruction files that were not in that set. No production
//! caller invokes `check_path`. Nested files below cwd reach the model
//! only through `read_file`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ignore::gitignore::Gitignore;

use crate::types::compat::CompatConfig;
use crate::util::fs::{FS_SYSCALL_TIMEOUT, try_canonicalize};
use crate::util::markdown::{MarkdownFile, markdown_paths};

/// Filenames (and relative paths) recognized as project instruction files. The runtime list is produced by
/// `CompatConfig::agent_filenames()`; this constant is retained only as the all-on reference that the pinning test
/// `compat_default_matches_legacy_constants` asserts parity against.
#[cfg(test)]
pub(crate) const AGENT_FILENAMES: &[&str] = &[
    "Agents.md",
    "Claude.md",
    "CLAUDE.md",
    "CLAUDE.local.md",
    "AGENT.md",
    "AGENTS.md",
    ".claude/CLAUDE.md",
    ".claude/CLAUDE.local.md",
];

/// Subdirectories to scan for `*.md` rules files. The runtime list is produced by
/// `CompatConfig::rules_dirs()`; this constant is retained only as the all-on reference for the
/// pinning test.
#[cfg(test)]
pub(crate) const RULES_DIRS: &[&str] = &[".grok/rules", ".claude/rules", ".cursor/rules"];

/// Maximum number of parent directories to walk upward per call. In very deep repos, this prevents doing many stat calls on a single tool
/// invocation. Directories beyond this depth are silently skipped — they'll be checked on future accesses closer to them. 10 levels covers deep
/// nested project paths like `packages/app/src/lib/types/file.rs` (6 levels from `packages/`).
const MAX_WALK_DEPTH: usize = 10;

async fn normalize(path: &Path) -> Option<PathBuf> {
    tokio::time::timeout(FS_SYSCALL_TIMEOUT, try_canonicalize(path))
        .await
        .ok()?
        .ok()
}

fn instruction_paths(dir: &Path, root: &Path, compat: CompatConfig) -> Vec<PathBuf> {
    let mut paths: Vec<_> = compat
        .agent_filenames()
        .into_iter()
        .map(|name| dir.join(name))
        .collect();
    for subdir in compat.rules_dirs() {
        paths.extend(markdown_paths(root, &dir.join(subdir)));
    }
    paths
        .into_iter()
        .filter_map(|path| MarkdownFile::open(root, &path).map(|file| file.canonical_path))
        .collect()
}

/// Tracks which AGENTS.md files have been discovered and reported to the agent during the session. This is a plain struct on ToolState — no
/// Arc, no Mutex. **Path normalization**: All paths stored in `checked_dirs`, `initial_discovery`, `reminded`, and `git_root` are canonicalized
/// via [`normalize()`] on insertion. All paths passed to `check_path()` are canonicalized before lookup.
#[derive(Debug, Default)]
pub struct AgentsMdTracker {
    /// Directories we've already scanned for AGENTS.md.
    /// Prevents redundant stat() calls on repeated accesses to the same subtree.
    /// All entries are canonicalized via `normalize()`.
    checked_dirs: HashSet<PathBuf>,

    /// AGENTS.md file paths that were part of the initial system prompt injection (seeded by
    /// AgentBuilder at session start from agents_md.rs discovery). We never remind about these —
    /// the agent already has them. All entries are canonicalized via `normalize()`.
    initial_discovery: HashSet<PathBuf>,

    /// AGENTS.md file paths we've already reminded the agent about.
    /// Each file gets at most one reminder per session (or compaction cycle).
    /// All entries are canonicalized via `normalize()`.
    reminded: HashSet<PathBuf>,

    /// Upper bound for walking. We never walk above the git root.
    /// If None, walking is disabled (no git repo found).
    /// Canonicalized via `normalize()` on insertion.
    git_root: Option<PathBuf>,

    /// Gitignore rules for the repo. Discovered AGENTS.md files that match
    /// .gitignore are silently skipped, matching the behavior of the initial
    /// discovery in agents_md.rs.
    gitignore: Option<Gitignore>,

    /// Resolved vendor-compat config governing which rules dirs and agent
    /// filenames are scanned. Defaults to all-on (historical behavior).
    /// Set by the bridge at seed time.
    compat: CompatConfig,
}

impl AgentsMdTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the resolved vendor-compat config used by runtime AGENTS.md / rules
    /// discovery. Must be called at session start (alongside `seed`) so
    /// `check_path` gates vendor surfaces correctly.
    pub fn set_compat(&mut self, compat: CompatConfig) {
        self.compat = compat;
    }

    /// Seed the tracker with paths from the initial AGENTS.md discovery. Called once at session start by AgentBuilder/ToolBridge. `initial_paths`
    /// are the full paths to AGENTS.md files already injected into the system prompt. Their parent directories are marked as checked.
    /// `initial_chain` is the CWD→root directory chain that was already scanned during initial discovery (even dirs with no AGENTS.md).
    pub async fn seed(
        &mut self,
        initial_paths: Vec<PathBuf>,
        git_root: Option<PathBuf>,
        initial_chain: Vec<PathBuf>,
        gitignore: Option<Gitignore>,
    ) {
        for path in &initial_paths {
            let Some(canonical) = normalize(path).await else {
                continue;
            };
            self.initial_discovery.insert(canonical.clone());
            if let Some(parent) = canonical.parent() {
                self.checked_dirs.insert(parent.to_path_buf());
            }
        }
        for dir in initial_chain {
            if let Some(canonical) = normalize(&dir).await {
                self.checked_dirs.insert(canonical);
            }
        }
        self.git_root = match git_root {
            Some(r) => normalize(&r).await,
            None => None,
        };
        self.gitignore = gitignore;
    }

    /// Return each new, non-ignored instruction file at most once per compaction cycle.
    pub async fn check_path(&mut self, target_path: &Path) -> Vec<PathBuf> {
        let Some(git_root) = self.git_root.as_deref() else {
            return vec![];
        };

        let is_dir = match tokio::time::timeout(
            FS_SYSCALL_TIMEOUT,
            tokio::fs::metadata(target_path),
        )
        .await
        {
            Ok(Ok(m)) => m.is_dir(),
            Ok(Err(_)) => false, // stat error (e.g. not found) — treat as file
            Err(_elapsed) => {
                tracing::warn!(
                    path = %target_path.display(),
                    "check_path: initial metadata timed out, aborting walk \
                     (slow/overlayfs filesystem?)"
                );
                return vec![];
            }
        };

        let raw_start_dir = if is_dir {
            target_path.to_path_buf()
        } else {
            match target_path.parent() {
                Some(p) => p.to_path_buf(),
                None => return vec![],
            }
        };

        let Some(start_dir) = normalize(&raw_start_dir).await else {
            return vec![];
        };
        let mut discoveries = Vec::new();
        for dir in start_dir.ancestors().take(MAX_WALK_DEPTH) {
            if !dir.starts_with(git_root) {
                break;
            }
            if self.checked_dirs.contains(dir) {
                continue;
            }
            let root = git_root.to_path_buf();
            let directory = dir.to_path_buf();
            let compat = self.compat;
            let scan =
                tokio::task::spawn_blocking(move || instruction_paths(&directory, &root, compat));
            let Ok(Ok(paths)) = tokio::time::timeout(FS_SYSCALL_TIMEOUT, scan).await else {
                tracing::warn!(path = %dir.display(), "instruction scan failed or timed out");
                break;
            };
            self.checked_dirs.insert(dir.to_path_buf());
            for path in paths {
                if !self.is_ignored(&path)
                    && !self.initial_discovery.contains(&path)
                    && self.reminded.insert(path.clone())
                {
                    discoveries.push(path);
                }
            }
        }
        discoveries
    }

    /// Reset discovery state so that reminders re-fire after compaction. Called by the compaction flow to ensure the agent is re-notified about
    /// AGENTS.md files it may have lost context on. Without clearing `checked_dirs`, `check_path()` would skip directories it already visited and
    /// never re-discover the AGENTS.md files in them — making the `reminded.clear()` useless.
    pub fn on_compaction(&mut self) {
        self.reminded.clear();
        self.checked_dirs.clear();
    }

    /// Get the set of AGENTS.md paths that were discovered at runtime
    /// and reminded about. Used by compaction to surface them in the
    /// compaction context.
    pub fn reminded_paths(&self) -> &HashSet<PathBuf> {
        &self.reminded
    }

    /// Check if a path is gitignored.
    fn is_ignored(&self, path: &Path) -> bool {
        let Some(ref gi) = self.gitignore else {
            return false;
        };
        crate::gitignore::is_ignored(gi, path, self.git_root.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ignore::gitignore::GitignoreBuilder;
    use std::fs;

    /// Create a Gitignore from patterns for testing.
    fn build_test_gitignore(root: &Path, patterns: &[&str]) -> Gitignore {
        let mut builder = GitignoreBuilder::new(root);
        for pattern in patterns {
            builder.add_line(None, pattern).unwrap();
        }
        builder.build().unwrap()
    }

    #[tokio::test]
    async fn tracker_seed_marks_initial_as_known() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), "initial").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(
                vec![root.join("AGENTS.md")],
                Some(root.to_path_buf()),
                vec![],
                None,
            )
            .await;

        let results = tracker.check_path(&root.join("foo.rs")).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn check_path_finds_new_agents_md() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "sub instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert_eq!(results.len(), 1);
        assert!(results.first().is_some_and(|r| r.ends_with("AGENTS.md")));
    }

    #[tokio::test]
    async fn check_path_finds_all_filename_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("Claude.md"), "claude instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert_eq!(results.len(), 1);
        assert!(results.first().is_some_and(|r| r.ends_with("Claude.md")));
    }

    #[tokio::test]
    async fn check_path_skips_already_reminded() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let first = tracker.check_path(&sub.join("foo.rs")).await;
        assert_eq!(first.len(), 1);

        let second = tracker.check_path(&sub.join("bar.rs")).await;
        assert!(second.is_empty());
    }

    #[tokio::test]
    async fn check_path_skips_initial_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), "root instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(
                vec![root.join("AGENTS.md")],
                Some(root.to_path_buf()),
                vec![root.to_path_buf()],
                None,
            )
            .await;

        let results = tracker.check_path(&root.join("foo.rs")).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn check_path_stops_at_git_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        let repo = outer.join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(outer.join("AGENTS.md"), "above root").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], Some(repo.clone()), vec![], None).await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            results.is_empty(),
            "Should not find AGENTS.md above git root"
        );
    }

    #[tokio::test]
    async fn check_path_returns_empty_when_no_git_root() {
        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], None, vec![], None).await;

        let results = tracker.check_path(Path::new("/any/path/file.rs")).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn check_path_marks_dirs_as_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let deep = root.join("a").join("b").join("c");
        fs::create_dir_all(&deep).unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&deep.join("file.rs")).await;
        assert!(results.is_empty());

        fs::write(root.join("a").join("b").join("AGENTS.md"), "late").unwrap();

        let results = tracker.check_path(&deep.join("other.rs")).await;
        assert!(
            results.is_empty(),
            "Dirs already checked should not be re-scanned"
        );
    }

    #[tokio::test]
    async fn check_path_idempotent_on_second_call() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "content").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let first = tracker.check_path(&sub.join("file.rs")).await;
        assert_eq!(first.len(), 1);
        let reminded_count_after_first = tracker.reminded.len();

        let second = tracker.check_path(&sub.join("file2.rs")).await;
        assert!(second.is_empty());
        assert_eq!(tracker.reminded.len(), reminded_count_after_first);
    }

    #[tokio::test]
    async fn check_path_stops_at_max_walk_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        fs::write(root.join("AGENTS.md"), "root").unwrap();

        let mut deep = root.to_path_buf();
        for i in 0..12 {
            deep = deep.join(format!("d{}", i));
        }
        fs::create_dir_all(&deep).unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&deep.join("file.rs")).await;
        assert!(results.len() <= 1);
    }

    #[tokio::test]
    async fn check_path_skips_gitignored_agents_md() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let root = dunce::canonicalize(root).unwrap();
        let build_dir = root.join("build");
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(build_dir.join("AGENTS.md"), "build instructions").unwrap();

        let gi = build_test_gitignore(&root, &["build/"]);
        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], Some(gi))
            .await;

        let results = tracker.check_path(&build_dir.join("output.o")).await;
        assert!(results.is_empty(), "Gitignored AGENTS.md should be skipped");
    }

    #[tokio::test]
    async fn check_path_does_not_skip_non_gitignored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let root = dunce::canonicalize(root).unwrap();
        let src_dir = root.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("AGENTS.md"), "src instructions").unwrap();

        let gi = build_test_gitignore(&root, &["build/"]);
        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], Some(gi))
            .await;

        let results = tracker.check_path(&src_dir.join("main.rs")).await;
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn on_compaction_clears_reminded_and_checked_dirs_for_refire() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "content").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let first = tracker.check_path(&sub.join("file.rs")).await;
        assert_eq!(first.len(), 1);
        assert_eq!(tracker.reminded.len(), 1);

        let second = tracker.check_path(&sub.join("file2.rs")).await;
        assert!(second.is_empty());

        tracker.on_compaction();
        assert!(tracker.reminded.is_empty());
        assert!(tracker.checked_dirs.is_empty());

        let refire = tracker.check_path(&sub.join("file3.rs")).await;
        assert_eq!(
            refire.len(),
            1,
            "AGENTS.md reminder must re-fire after compaction"
        );
        assert_eq!(tracker.reminded.len(), 1);
    }

    #[tokio::test]
    async fn on_compaction_does_not_clear_initial_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), "root").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(
                vec![root.join("AGENTS.md")],
                Some(root.to_path_buf()),
                vec![root.to_path_buf()],
                None,
            )
            .await;

        tracker.on_compaction();

        let results = tracker.check_path(&root.join("foo.rs")).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn reminded_paths_returns_current_set() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub1 = root.join("sub1");
        let sub2 = root.join("sub2");
        fs::create_dir_all(&sub1).unwrap();
        fs::create_dir_all(&sub2).unwrap();
        fs::write(sub1.join("AGENTS.md"), "sub1").unwrap();
        fs::write(sub2.join("AGENTS.md"), "sub2").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        tracker.check_path(&sub1.join("file.rs")).await;
        tracker.check_path(&sub2.join("file.rs")).await;
        assert_eq!(tracker.reminded_paths().len(), 2);

        tracker.on_compaction();
        assert!(tracker.reminded_paths().is_empty());
    }

    #[tokio::test]
    async fn check_path_handles_dot_dot_segments() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let a = root.join("a");
        let b = a.join("b");
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("AGENTS.md"), "a instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let dotdot_path = b.join("..").join("b").join("file.rs");
        let results = tracker.check_path(&dotdot_path).await;
        assert_eq!(results.len(), 1);
        assert!(
            results
                .first()
                .and_then(|p| p.to_str())
                .is_some_and(|s| !s.contains(".."))
        );
    }

    #[tokio::test]
    async fn unresolved_roots_and_directories_do_not_enable_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap().join("missing");
        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], Some(root.clone()), vec![], None).await;
        fs::create_dir(&root).unwrap();
        fs::write(root.join("AGENTS.md"), "instructions").unwrap();
        assert!(tracker.check_path(&root).await.is_empty());
        tracker.seed(vec![], Some(root.clone()), vec![], None).await;
        assert!(
            tracker
                .check_path(&root.join("absent/file"))
                .await
                .is_empty()
        );
        assert_eq!(tracker.check_path(&root).await.len(), 1);
    }

    #[tokio::test]
    async fn check_path_with_directory_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "content").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub).await;
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn check_path_discovers_parent_agents_md() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let frontend = root.join("frontend");
        let apps = frontend.join("apps");
        fs::create_dir_all(&apps).unwrap();
        fs::write(frontend.join("AGENTS.md"), "frontend rules").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&apps.join("foo.ts")).await;
        assert_eq!(results.len(), 1);
        assert!(
            results
                .first()
                .and_then(|p| p.to_str())
                .is_some_and(|s| s.contains("frontend"))
        );
    }

    // ── Rules directory discovery tests ─────────────────────────────

    #[tokio::test]
    async fn check_path_discovers_claude_rules_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let rules_dir = sub.join(".claude").join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::write(rules_dir.join("style.md"), "# Style rules").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            results
                .iter()
                .any(|p| p.to_str().unwrap().contains("style.md")),
            "Should discover .claude/rules/style.md, got: {:?}",
            results
        );
    }

    #[tokio::test]
    async fn check_path_rules_not_reminded_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let rules_dir = sub.join(".claude").join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::write(rules_dir.join("style.md"), "# Style").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let first = tracker.check_path(&sub.join("foo.rs")).await;
        assert_eq!(first.len(), 1);

        let second = tracker.check_path(&sub.join("bar.rs")).await;
        assert!(second.is_empty(), "Rules should not be reminded twice");
    }

    // ── AGENT_SUBDIRS discovery tests ───────────────────────────────

    #[tokio::test]
    async fn check_path_discovers_claude_subdir_claude_md() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let claude_dir = sub.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join("CLAUDE.md"), "# Project instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            results
                .iter()
                .any(|p| p.to_str().unwrap().contains("CLAUDE.md")),
            "Should discover .claude/CLAUDE.md, got: {:?}",
            results
        );
    }

    // ── compat gating + byte-for-byte parity ───────────────

    /// Pin that the all-on compat helpers reproduce the legacy constants
    /// exactly (same entries, same order). If either drifts, the
    /// byte-for-byte default-behavior invariant is broken.
    #[test]
    fn compat_default_matches_legacy_constants() {
        use crate::types::compat::CompatConfig;
        let c = CompatConfig::default();
        assert_eq!(c.agent_filenames(), AGENT_FILENAMES.to_vec());
        assert_eq!(c.rules_dirs(), RULES_DIRS.to_vec());
    }

    #[tokio::test]
    async fn check_path_gates_cursor_rules_when_off() {
        use crate::types::compat::CompatConfig;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let rules_dir = sub.join(".cursor").join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::write(rules_dir.join("r.md"), "# Cursor rule").unwrap();

        let mut compat = CompatConfig::default();
        compat.cursor.rules = false;

        let mut tracker = AgentsMdTracker::new();
        tracker.set_compat(compat);
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            !results.iter().any(|p| p.to_str().unwrap().contains("r.md")),
            "cursor rules must be gated off: {results:?}"
        );
    }

    #[tokio::test]
    async fn check_path_gates_claude_agents_when_off() {
        use crate::types::compat::CompatConfig;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let claude_dir = sub.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join("CLAUDE.md"), "# Project instructions").unwrap();

        let mut compat = CompatConfig::default();
        compat.claude.agents = false;

        let mut tracker = AgentsMdTracker::new();
        tracker.set_compat(compat);
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            !results
                .iter()
                .any(|p| p.to_str().unwrap().contains(".claude/CLAUDE.md")
                    || p.to_str().unwrap().contains(".claude\\CLAUDE.md")),
            "claude .claude/CLAUDE.md must be gated off: {results:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn check_path_rejects_escaping_markdown_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        let root = tmp.path().join("repo");
        let sub = root.join("sub");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(sub.join(".grok/rules")).unwrap();
        let secret = outside.join("secret.md");
        fs::write(&secret, "SECRET").unwrap();

        std::os::unix::fs::symlink(&secret, sub.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink(&secret, sub.join(".grok/rules/escape.md")).unwrap();
        fs::write(sub.join(".grok/rules/local.md"), "LOCAL").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.clone()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            results.iter().all(|p| !p.ends_with("secret.md")),
            "escaping symlinks must never be returned by check_path: {results:?}"
        );
        assert!(
            results.iter().any(|p| p.ends_with("local.md")),
            "contained local rule must still be discovered: {results:?}"
        );
    }
}
