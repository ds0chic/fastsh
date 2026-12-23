//! Which ignore rules a cached file list was built with. A directory watcher reports changes below
//! its root, but the rules of a walk also come from the parent directories, from `.git/info/exclude`
//! of a repository somewhere else (worktrees) and from the user's global excludes file.
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Size and time of a file, always the same for a directory. `None` if there is nothing.
type Stamp = Option<(u64, SystemTime)>;

/// The files that `ignore::WalkBuilder` and `root_has_gitignore` look at outside a walk's
/// root, and in the root itself. Has to be taken before the walk.
#[derive(Clone, Default)]
pub(crate) struct IgnoreStamps(Vec<(Stamp, PathBuf)>);

impl IgnoreStamps {
    pub(crate) fn take(root: &Path) -> Self {
        let mut files: Vec<PathBuf> = ignore::gitignore::gitconfig_excludes_path().into_iter().collect();
        for dir in root.ancestors() {
            files.extend([".gitignore", ".ignore", ".git"].map(|name| dir.join(name)));
            files.extend(exclude_file(dir));
        }
        Self(files.into_iter().map(|file| (stamp(&file), file)).collect())
    }

    /// Costs one `stat` per file.
    pub(crate) fn are_current(&self) -> bool {
        self.0.iter().all(|(taken, file)| stamp(file) == *taken)
    }
}

fn stamp(file: &Path) -> Stamp {
    let meta = fs::metadata(file).ok()?;
    // Git writes to `.git` all the time. Only that it exists matters.
    let is_file = !meta.is_dir();
    let time = meta.modified().ok().filter(|_| is_file);
    Some((if is_file { meta.len() } else { 0 }, time.unwrap_or(UNIX_EPOCH)))
}

/// `info/exclude` of a repository at `dir`, also if `.git` is the file of a linked worktree.
fn exclude_file(dir: &Path) -> Option<PathBuf> {
    let git = dir.join(".git");
    let git_dir = if fs::metadata(&git).ok()?.is_dir() {
        git
    } else {
        let first_line = |file: &Path| Some(fs::read_to_string(file).ok()?.lines().next()?.to_owned());
        let worktree = dir.join(first_line(&git)?.strip_prefix("gitdir: ")?);
        let common = first_line(&worktree.join("commondir"))?;
        worktree.join(common)
    };
    Some(git_dir.join("info/exclude"))
}

/// Whether a write to `path` can change which files a walk of a directory above it lists.
pub(crate) fn is_ignore_file(path: &Path) -> bool {
    let is = |name: Option<&OsStr>, wanted: &str| name.is_some_and(|name| name.eq_ignore_ascii_case(wanted));
    let name = path.file_name();
    is(name, ".gitignore")
        || is(name, ".ignore")
        || (is(name, "exclude") && is(path.parent().and_then(Path::file_name), "info"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fastsh_stamps_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(crate::shell::canonicalize_clean(&dir).unwrap())
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(file: &Path, text: &str) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    /// The walk of the search built-ins decides what counts as a change.
    fn lists_note(root: &Path) -> bool {
        ignore::WalkBuilder::new(root)
            .require_git(false)
            .build()
            .any(|entry| entry.unwrap().file_name() == "note.txt")
    }

    #[test]
    fn stamps_notice_every_rule_file_outside_the_root() {
        for (name, rules) in [
            ("ignore", "outer/.ignore"),
            ("gitignore", "outer/.gitignore"),
            ("far", ".gitignore"),
            ("exclude", "outer/.git/info/exclude"),
            ("root_exclude", "outer/root/.git/info/exclude"),
        ] {
            let base = TempDir::new(name);
            let (root, rules) = (base.0.join("outer/root"), base.0.join(rules));
            write(&root.join("note.txt"), "text\n");
            fs::create_dir_all(rules.parent().unwrap()).unwrap();

            // Created, edited to the same size, deleted.
            for (text, listed) in [(Some("note.txt\n"), false), (Some("nota.txt\n"), true), (None, true)] {
                let before = IgnoreStamps::take(&root);
                assert!(before.are_current(), "{name}");
                // Times on Linux are as coarse as the timer interrupt.
                std::thread::sleep(std::time::Duration::from_millis(20));
                match text {
                    Some(text) => write(&rules, text),
                    None => fs::remove_file(&rules).unwrap(),
                }
                assert_eq!(lists_note(&root), listed, "{name} {text:?}");
                assert!(!before.are_current(), "{name} {text:?}");
            }
        }
    }

    #[test]
    fn stamps_follow_a_linked_worktree_to_its_repository() {
        let base = TempDir::new("worktree");
        let root = base.0.join("linked/src");
        let git_dir = base.0.join("main/.git");
        let private = git_dir.join("worktrees/linked");
        write(&root.join("note.txt"), "text\n");
        write(&private.join("commondir"), "../..\n");
        write(&base.0.join("linked/.git"), &format!("gitdir: {}\n", private.display()));

        let before = IgnoreStamps::take(&root);
        assert!(lists_note(&root) && before.are_current());
        write(&git_dir.join("info/exclude"), "note.txt\n");
        assert!(!lists_note(&root) && !before.are_current());
    }

    #[test]
    fn work_in_the_repository_keeps_the_stamps() {
        let base = TempDir::new("work");
        let root = base.0.join("src");
        write(&base.0.join(".git/info/exclude"), "# none\n");
        write(&root.join("note.txt"), "text\n");
        let before = IgnoreStamps::take(&root);
        write(&base.0.join(".git/index"), "index\n");
        write(&base.0.join("other.txt"), "text\n");
        write(&root.join("note.txt"), "more text\n");
        assert!(before.are_current());

        // A first repository or ignore file also ends the default exclusions.
        fs::remove_dir_all(base.0.join(".git")).unwrap();
        assert!(!before.are_current());
    }

    #[test]
    fn ignore_files_are_known_by_name() {
        for (path, expected) in [
            ("a/.gitignore", true),
            ("a/.GITIGNORE", true),
            (".ignore", true),
            ("a/.git/info/exclude", true),
            ("a/exclude", false),
            ("a/my.gitignore", false),
            ("a/.git/index", false),
        ] {
            assert_eq!(is_ignore_file(Path::new(path)), expected, "{path}");
        }
    }
}
