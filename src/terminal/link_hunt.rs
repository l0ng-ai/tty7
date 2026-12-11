//! Where a clicked relative path is looked for once none of the pane's roots
//! hold it.
//!
//! A pane's directory says where its shell is, not where the program printing
//! into it is working. A coding agent started in one repository routinely
//! works in a sibling one and names files from *that* repository's root, and a
//! build run from a member directory names them from wherever its tool sat.
//! Measured from the pane, those paths miss, and a modifier-click on a path
//! that plainly exists used to end in "nothing by that name".
//!
//! Hovering stays cheap: it only joins the path onto the pane's roots. The
//! hunt here runs off the UI thread and only for a click the roots could not
//! answer, so it can afford to walk. It tries, nearest first:
//!
//! 1. the directories above the pane's own, so `other-repo/src/x.rs` printed
//!    from a workspace one level up resolves;
//! 2. the pane's directory and its repository, searched by file name for a file
//!    whose path *ends* in what was printed;
//! 3. each sibling of the repository, for an agent working next door.
//!
//! Subtrees come before siblings on purpose: `src/main.rs` printed by a tool in
//! a member crate is that crate's, not whichever neighbouring repository
//! happens to have one too.

use std::path::{Path, PathBuf};

use super::search::{FileCandidate, LinkRoots, PathStyle};

/// How many directories above the pane's own are tried. Enough to reach a
/// workspace of repositories from inside one of them, and short of walking a
/// relative path onto the top of the disk.
const MAX_ANCESTORS: usize = 4;
/// How many siblings of the repository are tried. A folder of a few hundred
/// clones is ordinary; a cap keeps a click from stat-ing thousands of entries
/// in some enormous shared directory.
const MAX_SIBLINGS: usize = 512;
/// The walk budget for one subtree search, in directories.
pub(super) const SUBTREE_MAX_DIRS: usize = 6000;
/// How many same-named files one subtree search hands back. A common name
/// (`index.html`, `mod.rs`) has many; only those ending in the printed path
/// count, and they are filtered after.
pub(super) const SUBTREE_HIT_LIMIT: usize = 400;

/// What the hunt needs from the pane's host. Kept this small so the walk can
/// be tested against a fake without standing up a whole [`tty7_core::host::Host`].
pub(super) trait HuntFs {
    /// `Some(is_dir)` when something exists at `path`.
    fn kind(&mut self, path: &Path) -> Option<bool>;
    /// Names of the visible directories directly inside `dir`, in a stable order.
    fn child_dirs(&mut self, dir: &Path) -> Vec<String>;
    /// Every entry named `name` under `root`, nearest first, with whether it
    /// is a directory.
    fn find_named(&mut self, root: &Path, name: &str) -> Vec<(PathBuf, bool)>;
}

/// Where the hunt found the path, and the directory it turned out to be
/// measured from - worth keeping as a root, since the next path the same
/// program prints is measured from there too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub path: PathBuf,
    pub is_dir: bool,
    pub base: PathBuf,
}

/// One click's search for a relative path, prepared on the UI thread and run on
/// the host's side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkHunt {
    /// The printed path's components, `.` dropped.
    parts: Vec<String>,
    style: PathStyle,
    require_file: bool,
    cwd: PathBuf,
    repo_root: Option<PathBuf>,
}

impl LinkHunt {
    /// A hunt for `candidate`, or `None` for a token not worth one.
    ///
    /// Only a relative path with at least one directory in it qualifies. A
    /// rooted path was never measured from anywhere, a `..` climbs out of
    /// whatever base it is matched against, and a bare file name found by
    /// searching would be a guess among every file that shares it.
    pub fn new(
        candidate: &FileCandidate,
        roots: &LinkRoots,
        repo_root: Option<PathBuf>,
    ) -> Option<Self> {
        let style = roots.style;
        let cwd = roots.cwd()?.to_path_buf();
        if candidate.is_rooted(style) || !candidate.looks_like_a_path(style) {
            return None;
        }
        let parts: Vec<String> = split(style, &candidate.path)
            .filter(|part| *part != ".")
            .map(str::to_string)
            .collect();
        if parts.len() < 2 || parts.iter().any(|part| part == "..") {
            return None;
        }
        Some(Self {
            parts,
            style,
            require_file: candidate.require_file(),
            repo_root: repo_root.filter(|root| *root != cwd),
            cwd,
        })
    }

    /// The printed path with `/` between its parts, the way
    /// [`PathStyle::join`] takes one in either dialect.
    fn rel(&self) -> String {
        self.parts.join("/")
    }

    fn accepts(&self, is_dir: bool) -> bool {
        !(self.require_file && is_dir)
    }

    pub fn run(&self, fs: &mut dyn HuntFs) -> Option<Found> {
        self.in_ancestors(fs)
            .or_else(|| self.in_subtrees(fs))
            .or_else(|| self.in_siblings(fs))
    }

    fn in_ancestors(&self, fs: &mut dyn HuntFs) -> Option<Found> {
        let rel = self.rel();
        let mut dir = parent(self.style, &self.cwd);
        for _ in 0..MAX_ANCESTORS {
            let base = dir?;
            // The pane's roots already asked the repository.
            if self.repo_root.as_ref() != Some(&base) {
                let path = self.style.join(&base, &rel);
                if let Some(is_dir) = fs.kind(&path).filter(|d| self.accepts(*d)) {
                    return Some(Found { path, is_dir, base });
                }
            }
            dir = parent(self.style, &base);
        }
        None
    }

    fn in_subtrees(&self, fs: &mut dyn HuntFs) -> Option<Found> {
        let name = self.parts.last()?;
        let roots = std::iter::once(&self.cwd).chain(self.repo_root.as_ref());
        for root in roots {
            for (path, is_dir) in fs.find_named(root, name) {
                if !self.accepts(is_dir) {
                    continue;
                }
                if let Some(base) = self.base_of(&path) {
                    return Some(Found { path, is_dir, base });
                }
            }
        }
        None
    }

    fn in_siblings(&self, fs: &mut dyn HuntFs) -> Option<Found> {
        let home = self.repo_root.as_ref().unwrap_or(&self.cwd);
        let parent = parent(self.style, home)?;
        let rel = self.rel();
        for name in fs.child_dirs(&parent).into_iter().take(MAX_SIBLINGS) {
            let base = self.style.join(&parent, &name);
            if base == *home {
                continue;
            }
            let path = self.style.join(&base, &rel);
            if let Some(is_dir) = fs.kind(&path).filter(|d| self.accepts(*d)) {
                return Some(Found { path, is_dir, base });
            }
        }
        None
    }

    /// The directory `path` is the printed path measured from, when it ends in
    /// every one of the printed path's parts.
    fn base_of(&self, path: &Path) -> Option<PathBuf> {
        let text = path.to_string_lossy();
        let found: Vec<&str> = split(self.style, &text).collect();
        let keep = found.len().checked_sub(self.parts.len())?;
        let tail_matches = found[keep..]
            .iter()
            .zip(&self.parts)
            .all(|(a, b)| same_name(self.style, a, b));
        if !tail_matches || keep == 0 {
            return None;
        }
        // Cut the text itself rather than rebuilding it from parts, so the base
        // keeps the host's own spelling - a drive root, a leading `/`, a UNC
        // share - which a join of the parts would lose.
        let mut cut = text.as_ref();
        for _ in 0..self.parts.len() {
            let trimmed = cut.trim_end_matches(|c| is_sep(self.style, c));
            let at = trimmed.rfind(|c| is_sep(self.style, c))?;
            cut = &trimmed[..at];
        }
        match cut.is_empty() {
            true => Some(PathBuf::from(sep_str(self.style))),
            false => Some(PathBuf::from(cut)),
        }
    }
}

fn is_sep(style: PathStyle, c: char) -> bool {
    c == '/' || (style == PathStyle::Windows && c == '\\')
}

fn sep_str(style: PathStyle) -> &'static str {
    match style {
        PathStyle::Posix => "/",
        PathStyle::Windows => "\\",
    }
}

fn split(style: PathStyle, text: &str) -> impl Iterator<Item = &str> {
    text.split(move |c| is_sep(style, c))
        .filter(|part| !part.is_empty())
}

/// Windows names files without regard to case, so a path printed as
/// `Src/Main.rs` is the file Explorer shows as `src/main.rs`.
fn same_name(style: PathStyle, a: &str, b: &str) -> bool {
    match style {
        PathStyle::Posix => a == b,
        PathStyle::Windows => a.eq_ignore_ascii_case(b),
    }
}

/// The directory holding `dir`, in the host's own dialect - `None` once that
/// would be the top of a drive or of the filesystem, which no printed relative
/// path is ever measured from.
fn parent(style: PathStyle, dir: &Path) -> Option<PathBuf> {
    let text = dir.to_string_lossy();
    let trimmed = text.trim_end_matches(|c| is_sep(style, c));
    let at = trimmed.rfind(|c| is_sep(style, c))?;
    let up = &trimmed[..at];
    let is_top = match style {
        PathStyle::Posix => up.is_empty(),
        // `C:` (from `C:\Users`), or a UNC `\\server\share` with nothing below.
        PathStyle::Windows => {
            up.len() <= 2 || (up.starts_with("\\\\") && split(style, up).count() <= 2)
        }
    };
    (!is_top).then(|| PathBuf::from(up))
}

/// [`HuntFs`] answered by the pane's host.
pub(super) struct HostHuntFs<'a> {
    pub host: &'a dyn tty7_core::host::Host,
    pub style: PathStyle,
}

impl HuntFs for HostHuntFs<'_> {
    fn kind(&mut self, path: &Path) -> Option<bool> {
        self.host.stat(path).ok().map(|meta| meta.is_dir)
    }

    fn child_dirs(&mut self, dir: &Path) -> Vec<String> {
        self.host
            .read_dir(dir, None)
            .map(|entries| {
                entries
                    .into_iter()
                    .filter(|e| e.is_dir && !e.name.starts_with('.'))
                    .map(|e| e.name)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn find_named(&mut self, root: &Path, name: &str) -> Vec<(PathBuf, bool)> {
        let style = self.style;
        self.host
            .search(
                std::slice::from_ref(&root.to_path_buf()),
                name,
                SUBTREE_HIT_LIMIT,
                SUBTREE_MAX_DIRS,
                false,
            )
            .map(|hits| {
                hits.into_iter()
                    .filter(|hit| same_name(style, &hit.name, name))
                    .map(|hit| (hit.path, hit.is_dir))
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// A filesystem made of the paths it is given: every prefix of one is a
    /// directory.
    struct FakeFs {
        entries: BTreeMap<String, bool>,
    }

    impl FakeFs {
        fn new(files: &[&str]) -> Self {
            let mut entries = BTreeMap::new();
            for file in files {
                let mut at = 0;
                while let Some(i) = file[at + 1..].find('/') {
                    at += i + 1;
                    entries.insert(file[..at].to_string(), true);
                }
                entries.insert(file.to_string(), false);
            }
            Self { entries }
        }
    }

    impl HuntFs for FakeFs {
        fn kind(&mut self, path: &Path) -> Option<bool> {
            self.entries.get(path.to_str()?).copied()
        }

        fn child_dirs(&mut self, dir: &Path) -> Vec<String> {
            let prefix = format!("{}/", dir.display());
            self.entries
                .iter()
                .filter(|(path, is_dir)| **is_dir && path.starts_with(&prefix))
                .map(|(path, _)| &path[prefix.len()..])
                .filter(|rest| !rest.contains('/'))
                .map(str::to_string)
                .collect()
        }

        fn find_named(&mut self, root: &Path, name: &str) -> Vec<(PathBuf, bool)> {
            let prefix = format!("{}/", root.display());
            let mut hits: Vec<(PathBuf, bool)> = self
                .entries
                .iter()
                .filter(|(path, _)| path.starts_with(&prefix))
                .filter(|(path, _)| path.rsplit('/').next() == Some(name))
                .map(|(path, is_dir)| (PathBuf::from(path), *is_dir))
                .collect();
            // Nearest first, the way a breadth-first walk hands them back.
            hits.sort_by_key(|(p, _)| p.components().count());
            hits
        }
    }

    fn candidate(path: &str) -> FileCandidate {
        FileCandidate {
            start: 0,
            end: path.chars().count().saturating_sub(1),
            path: path.to_string(),
            line: None,
            column: None,
        }
    }

    fn roots(cwd: &str) -> LinkRoots {
        LinkRoots {
            dirs: vec![PathBuf::from(cwd)],
            local_home: false,
            style: PathStyle::Posix,
        }
    }

    fn hunt(cwd: &str, repo: Option<&str>, printed: &str, fs: &mut FakeFs) -> Option<Found> {
        LinkHunt::new(&candidate(printed), &roots(cwd), repo.map(PathBuf::from))?.run(fs)
    }

    #[test]
    fn finds_a_path_printed_from_a_sibling_repository() {
        // The reported case: an agent started in job-finder working in the
        // repository next to it, naming files from that repository's root.
        let mut fs = FakeFs::new(&[
            "/r/job-finder/README.md",
            "/r/better-stack/round-2/research/deep-dive.md",
        ]);
        let found = hunt(
            "/r/job-finder",
            None,
            "round-2/research/deep-dive.md",
            &mut fs,
        )
        .expect("found next door");
        assert_eq!(
            found.path,
            PathBuf::from("/r/better-stack/round-2/research/deep-dive.md")
        );
        assert_eq!(found.base, PathBuf::from("/r/better-stack"));
        assert!(!found.is_dir);
    }

    #[test]
    fn finds_a_path_printed_from_the_workspace_above() {
        let mut fs = FakeFs::new(&["/r/better-stack/round-2/test-page/index.html"]);
        let found = hunt(
            "/r/job-finder",
            None,
            "better-stack/round-2/test-page/index.html",
            &mut fs,
        )
        .expect("found above");
        assert_eq!(found.base, PathBuf::from("/r"));
    }

    #[test]
    fn a_subdirectory_of_the_repository_beats_a_neighbour() {
        // `src/main.rs` printed by a tool in a member crate is that crate's,
        // even though the repository next door has one at its root.
        let mut fs = FakeFs::new(&["/r/app/crates/cli/src/main.rs", "/r/other/src/main.rs"]);
        let found = hunt("/r/app", Some("/r/app"), "src/main.rs", &mut fs).expect("found");
        assert_eq!(found.path, PathBuf::from("/r/app/crates/cli/src/main.rs"));
        assert_eq!(found.base, PathBuf::from("/r/app/crates/cli"));
    }

    #[test]
    fn a_name_match_must_carry_the_whole_printed_path() {
        let mut fs = FakeFs::new(&["/r/app/docs/notes/deep-dive.md"]);
        assert_eq!(hunt("/r/app", None, "research/deep-dive.md", &mut fs), None);
    }

    #[test]
    fn siblings_are_measured_from_the_repository_not_a_subdirectory() {
        let mut fs = FakeFs::new(&["/r/app/src/lib.rs", "/r/notes/round-2/plan.md"]);
        let found = hunt("/r/app/src", Some("/r/app"), "round-2/plan.md", &mut fs).expect("found");
        assert_eq!(found.path, PathBuf::from("/r/notes/round-2/plan.md"));
    }

    #[test]
    fn a_line_number_will_not_land_on_a_directory() {
        let mut fs = FakeFs::new(&["/r/other/src/main.rs/keep"]);
        let mut printed = candidate("src/main.rs");
        printed.line = Some(3);
        let hunt = LinkHunt::new(&printed, &roots("/r/app"), None).expect("hunt");
        assert_eq!(hunt.run(&mut fs), None);
    }

    #[test]
    fn tokens_not_worth_a_hunt() {
        let r = roots("/r/app");
        for printed in [
            "/etc/hosts",
            "~/notes/a.md",
            "../x/y.md",
            "README.md",
            "./README.md",
        ] {
            assert_eq!(
                LinkHunt::new(&candidate(printed), &r, None),
                None,
                "{printed}"
            );
        }
        assert!(LinkHunt::new(&candidate("./docs/a.md"), &r, None).is_some());
        assert_eq!(
            LinkHunt::new(&candidate("docs/a.md"), &LinkRoots::default(), None),
            None,
            "no directory to measure from"
        );
    }

    #[test]
    fn never_climbs_to_the_top_of_the_disk() {
        assert_eq!(parent(PathStyle::Posix, Path::new("/r")), None);
        assert_eq!(
            parent(PathStyle::Posix, Path::new("/r/app/")),
            Some(PathBuf::from("/r"))
        );
        assert_eq!(parent(PathStyle::Windows, Path::new(r"C:\Users")), None);
        assert_eq!(
            parent(PathStyle::Windows, Path::new(r"C:\Users\Owner\repo")),
            Some(PathBuf::from(r"C:\Users\Owner"))
        );
        assert_eq!(
            parent(PathStyle::Windows, Path::new(r"\\srv\share\proj")),
            None
        );
    }

    #[test]
    fn windows_tails_match_without_regard_to_case_or_slash() {
        let hunt = LinkHunt {
            parts: vec!["Round-2".into(), "Notes.md".into()],
            style: PathStyle::Windows,
            require_file: false,
            cwd: PathBuf::from(r"C:\r\app"),
            repo_root: None,
        };
        assert_eq!(
            hunt.base_of(Path::new(r"C:\r\better-stack\round-2\notes.md")),
            Some(PathBuf::from(r"C:\r\better-stack"))
        );
        assert_eq!(hunt.base_of(Path::new(r"C:\r\x\round-3\notes.md")), None);
    }
}
