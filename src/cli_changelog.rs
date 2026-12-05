//! `changelog` CLI commands (`geectl changelog ...`).
//!
//! Pre-file validation/generation for `.changes` entries. The
//! commands work on a package directory on disk, optionally compared
//! against a target project/package on the instance (public reads,
//! no credentials). `validate` runs the sixteen rules; `--submission`
//! scopes the report to the entries the submission adds over the
//! target, so frozen history never refuses. `generate`
//! emits the diff-derived skeleton entry as a draft for a human to
//! complete. Neither command files anything. `commit` runs the
//! changelog gate on the staged `.changes` entries, before anything
//! is filed.
//!
//! Coordinate header (design rule 1): `validate` text opens with
//! `dir: <dir>` (plus `target: <project>/<package>` when given).
//! `generate` is a content command (design rule 4): the text IS the
//! entry, verbatim. On findings, `validate` exits 24
//! (`validation_failed`) and the error context lists one
//! `file:line: <rule>: message` line per finding, plus the skipped
//! rules — the same shape the skill's `changes-lint.sh` prints.

use crate::changelog::changes::normalize_changes_content;
use crate::changelog::generate::{generate, message_bullets, prepend_entry, version_is_new};
use crate::changelog::news::{extract_news_section, find_tarball, NewsSection};
use crate::changelog::spec::parse_spec;
use crate::changelog::upstream::{detect_source, list_releases, UpstreamReleases, UpstreamSource};
use crate::changelog::validate::{
    has_version_delta, scope_to_submission, validate, PackageSnapshot, ValidateOptions,
};
use crate::config::{Config, Identity, VC_MAILADDR_VAR, VC_REALNAME_VAR};
use crate::debug::Debug;
use crate::error::{ErrorKind, GeectlError};
use crate::git_runner::run_git;
use crate::http::{HttpClient, Timeout, UreqClient};
use crate::obs::{ObsClient, Person};
use clap::Subcommand;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The `changelog` command group: `.changes` validation and generation.
#[derive(Debug, Subcommand)]
pub enum ChangelogCommand {
    /// Validate the `.changes` entries in a package directory
    /// against the sixteen rules. Local-only by default; with
    /// `--target-project`/`--target-package` the target-relative
    /// rules (SubmissionCarriesEntry, PatchesMentionedInChangelog, EntrySequence newest-vs-target, ChangesFileFormat older entries, UpstreamReleases
    /// release coverage) run against the target's current files.
    /// `--target-git-ref` compares against a git ref instead, and
    /// `--target-dir` against a directory holding the target's
    /// files; exactly one target source.
    /// UpstreamReleases fetches the upstream release list for the local spec's
    /// forge or registry, only when a spec's Version moved up to a
    /// non-snapshot release; a failed fetch skips the rule with a
    /// reason instead of failing the validate. EntryAuthorMatchesSubmitter compares the
    /// newest entry's author with the resolved submitter identity
    /// (the `changelog identity` chain); with no identity resolved
    /// the rule is skipped with a reason. SpecChangeCoverage checks spec-only
    /// changes are covered by the new entries (target only); EntryClaimsMatchDiff
    /// checks the new entries' claims against the diff (target
    /// only). Exits non-zero naming the failing rule.
    Validate {
        /// The package directory (default: the current directory).
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// The target project to compare against.
        #[arg(long)]
        target_project: Option<String>,
        /// The target package to compare against.
        #[arg(long)]
        target_package: Option<String>,
        /// The git ref to compare against instead of an OBS target:
        /// the target snapshot is the package directory as it
        /// stands at this ref (the upstream branch of a fork PR,
        /// or the base revision of a working copy). Refused together
        /// with --target-project/--target-package and --target-dir.
        #[arg(long)]
        target_git_ref: Option<String>,
        /// A directory holding the target's files instead of an OBS
        /// target: the target snapshot is read from it (a baseline
        /// snapshot, or an osc checkout's committed copy in
        /// `.osc/sources`). Refused together with
        /// --target-project/--target-package and --target-git-ref.
        #[arg(long)]
        target_dir: Option<PathBuf>,
        /// Newest N entries to lint for format, and the number of
        /// new entries the submission may carry vs the target
        /// (default 1: one entry per SR).
        #[arg(long, default_value_t = 1)]
        entries: usize,
        /// Validate the package as it stands at this git ref (the
        /// head of a PR branch, or the state before a rebase)
        /// instead of the working tree. The NEWS lookup needs the
        /// tarball on disk, so it is skipped with a ref — EntryNeedsDetail still
        /// runs, without the news note.
        #[arg(long)]
        git_ref: Option<String>,
        /// Scope the report to the submission: only the `.changes`
        /// entries the local package adds over the target are
        /// judged, so frozen history never refuses. Old entries are
        /// left alone, except a foreign-style header (no timestamp
        /// shape), whose minimal repair is sanctioned. Needs a
        /// target (`--target-project`/`--target-package`, `--target-git-ref`, or `--target-dir`).
        #[arg(long)]
        submission: bool,
    },
    /// Generate a skeleton `.changes` entry from the diff against
    /// the target (version line, patch and dependency lists,
    /// license lines) plus the upstream NEWS section for the new
    /// version, extracted from the source tarball. The output is a
    /// draft: what the diff cannot supply arrives as explicit
    /// `TODO` slots for a human to fill. `--write` prepends the
    /// draft into the package's `.changes` file, and refuses an
    /// incomplete draft (EntryNeedsDetail needs-detail).
    Generate {
        /// The package directory (default: the current directory).
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// The target project to diff against.
        #[arg(long)]
        target_project: Option<String>,
        /// The target package to diff against.
        #[arg(long)]
        target_package: Option<String>,
        /// The author line for the entry header, in `Name <email>`
        /// form — exactly what a bare `changelog` invocation writes.
        #[arg(long)]
        author: Option<String>,
        /// Custom message bullets for the entry, one bullet per
        /// `-m`. Repeatable: `-m "Fix the crash" -m "Add the
        /// subcommand"`. A message may span lines — embedded
        /// newlines become indented continuation lines of that
        /// bullet, and a blank line inside a message is a paragraph
        /// break within it. A leading `- `, `* ` or `+ ` marker is
        /// stripped, never double-bulleted. The message is the
        /// human detail: it replaces the TODO summary slot, so
        /// `--write` no longer refuses the draft for the missing
        /// message; other TODO slots still refuse.
        #[arg(short, long)]
        message: Vec<String>,
        /// Prepend the draft into the package's `.changes` file
        /// instead of printing it. The global `--live` counts as
        /// `--write`, so a live `generate` rewrites the file too.
        /// The whole file is normalized on write: trailing ASCII
        /// whitespace stripped, CRLF→LF, legacy encodings
        /// transcoded to UTF-8, a BOM stripped.
        /// The write is atomic and refuses a symlink destination,
        /// an unreadable file, or bytes no known encoding decodes.
        /// A file decoded from a guessed single-byte encoding is
        /// transcoded on the guess instead — a wrong guess cannot
        /// be detected — and the write warns about it, naming the
        /// encoding.
        #[arg(long)]
        write: bool,
    },
    /// Print the resolved `.changes` entry author in `Name <email>`
    /// form — the same value a bare `changelog generate` would
    /// write. The author resolves through the identity chain
    /// (#405): config `[identity]`, then `VC_REALNAME` /
    /// `VC_MAILADDR`, then the OBS account, then git identity; the
    /// command refuses when none yields an identity.
    Identity {
        /// The package directory (default: the current directory).
        /// The git level reads identity from here.
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
}

pub fn run_changelog(
    command: ChangelogCommand,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    // `changelog` performs no OBS mutation. `--write` is the
    // explicit local-write flag for `generate`; `--live` counts as
    // `--write` there, so the global confirmation works too.
    match command {
        ChangelogCommand::Validate {
            dir,
            target_project,
            target_package,
            target_git_ref,
            target_dir,
            entries,
            git_ref,
            submission,
        } => run_validate(
            &dir,
            target_project,
            target_package,
            target_git_ref,
            target_dir,
            entries,
            git_ref,
            submission,
            debug,
            instance,
        ),
        ChangelogCommand::Generate {
            dir,
            target_project,
            target_package,
            author,
            message,
            write,
        } => {
            let write = write || live;
            // `--author` wins over the whole chain; without it the
            // author resolves through the identity chain (#405).
            let author = match author {
                Some(author) => Some(author),
                None => Some(resolve_changelog_identity(
                    &crate::config::load_config()?,
                    &crate::auth::snapshot_env(&[VC_REALNAME_VAR, VC_MAILADDR_VAR])?,
                    &dir,
                    || obs_identity(debug, instance),
                )?),
            };
            run_generate(
                &dir,
                target_project,
                target_package,
                author,
                message,
                write,
                debug,
                instance,
            )
        }
        ChangelogCommand::Identity { dir } => run_identity(&dir, debug, instance),
    }
}

/// Read a package snapshot from a git ref instead of the working
/// tree: the ref's top-level files in `dir` (or in the repository
/// root when `dir` is the root). The listing and the reads run from
/// the repository root: the pathspec and the `ref:path` form are
/// root-relative, so a pathspec given from a package subdirectory
/// would match nothing. The package subdirectory goes to `ls-tree`
/// as a `:(literal)` pathspec, so a directory name holding glob
/// characters or pathspec magic is matched literally. Only top-level
/// regular files; a symlink to one reads through to the blob it
/// names in the repository, and a symlink with no blob behind it is
/// absent — the working-tree reader follows symlinks the same way.
/// A `_service` file reads through a symlink too, through the same
/// resolved path as the `.spec` and `.changes` reads.
/// A `.changes` file is normalized at load like `from_dir`, a `.spec`
/// file is read lossily, every other file is present by name only.
/// Returns the snapshot and the ref's `_service` content, when the
/// ref carries one — the UpstreamReleases upstream lookup reads it instead of
/// the file on disk. A ref starting with `-` is refused: it would
/// parse as a git option. The ref is resolved once to its commit
/// SHA before anything is read, so a branch moving mid-run cannot
/// mix two commits: an `ls-tree` taken before a push and a `show`
/// taken after it would otherwise read different trees.
fn load_from_git_ref(
    dir: &Path,
    git_ref: &str,
) -> Result<(PackageSnapshot, Option<String>), GeectlError> {
    if git_ref.is_empty() || git_ref.starts_with('-') {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "a git ref must not be empty or start with '-'",
        ));
    }
    let out = run_git(dir, "rev-parse", &["--show-toplevel"], &[])?;
    if !out.success {
        return Err(git_ref_error("rev-parse", &out.stderr));
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let root = std::fs::canonicalize(&root).map_err(|err| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("cannot read repository root {root}: {err}"),
        )
    })?;
    let out = run_git(&root, "rev-parse", &[&format!("{git_ref}^{{commit}}")], &[])?;
    if !out.success {
        return Err(git_ref_error("rev-parse", &out.stderr));
    }
    let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let canonical = std::fs::canonicalize(dir).map_err(|err| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("cannot read package directory {}: {err}", dir.display()),
        )
    })?;
    let rel = canonical.strip_prefix(&root).map_err(|_| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "{} is not under the repository root {}",
                dir.display(),
                root.display()
            ),
        )
    })?;
    let rel = rel.to_string_lossy().replace('\\', "/");
    let literal = format!(":(literal){rel}");
    // `-z`: a name holding non-ASCII bytes arrives C-quoted without
    // it (`"pkg-\303\244/foo.spec"`), so the strip below misses and
    // the package reads empty. NUL-separated output carries the name
    // raw, the way the working-copy loader's `ls_tree_entries` reads.
    let ls_args: Vec<&str> = if rel.is_empty() {
        vec!["-r", "-z", &commit]
    } else {
        vec!["-r", "-z", &commit, "--", &literal]
    };
    let out = run_git(&root, "ls-tree", &ls_args, &[])?;
    if !out.success {
        return Err(git_ref_error("ls-tree", &out.stderr));
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    let mut names: Vec<(String, String, bool)> = Vec::new();
    let mut listed: BTreeMap<String, String> = BTreeMap::new();
    for line in listing.split('\0').filter(|field| !field.is_empty()) {
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let mut fields = meta.split_whitespace();
        let mode = fields.next().unwrap_or("");
        let kind = fields.next().unwrap_or("");
        if kind != "blob" {
            continue;
        }
        listed.insert(path.to_string(), mode.to_string());
        let name = if rel.is_empty() {
            if path.contains('/') {
                continue;
            }
            path.to_string()
        } else {
            let Some(rest) = path.strip_prefix(&format!("{rel}/")) else {
                continue;
            };
            if rest.contains('/') {
                continue;
            }
            rest.to_string()
        };
        if name.starts_with('.') {
            continue;
        }
        names.push((name, path.to_string(), mode == "120000"));
    }
    let mut files = BTreeMap::new();
    let mut service_text = None;
    for (name, full, is_link) in &names {
        let read_from = if *is_link {
            match resolve_git_ref_link(&root, &commit, &listed, full)? {
                Some(target) => target,
                None => continue,
            }
        } else {
            full.clone()
        };
        if name == "_service" {
            let out = run_git(&root, "show", &[&format!("{commit}:{read_from}")], &[])?;
            if !out.success {
                return Err(git_ref_error("show", &out.stderr));
            }
            service_text = Some(String::from_utf8_lossy(&out.stdout).into_owned());
            files.insert(name.clone(), String::new());
            continue;
        }
        let content = if name.ends_with(".changes") {
            let out = run_git(&root, "show", &[&format!("{commit}:{read_from}")], &[])?;
            if !out.success {
                return Err(git_ref_error("show", &out.stderr));
            }
            normalize_changes_content(&out.stdout)
        } else if name.ends_with(".spec") {
            let out = run_git(&root, "show", &[&format!("{commit}:{read_from}")], &[])?;
            if !out.success {
                return Err(git_ref_error("show", &out.stderr));
            }
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            String::new()
        };
        files.insert(name.clone(), content);
    }
    Ok((PackageSnapshot { files }, service_text))
}

/// Follow a symlink entry in the ref's tree to the blob it names:
/// the link's blob holds the target path, resolved against the
/// link's directory. The target may name a blob anywhere in the
/// repository — the listing only covers the package directory, so a
/// target outside it is probed with one `ls-tree`. A chain of links
/// is followed up to eight hops; a target that is missing, is not a
/// blob, escapes the repository, or chains too far reads as absent,
/// the way the working-tree reader skips a broken link.
fn resolve_git_ref_link(
    root: &Path,
    commit: &str,
    listed: &BTreeMap<String, String>,
    path: &str,
) -> Result<Option<String>, GeectlError> {
    let mut current = path.to_string();
    for _ in 0..8 {
        let out = run_git(root, "show", &[&format!("{commit}:{current}")], &[])?;
        if !out.success {
            return Err(git_ref_error("show", &out.stderr));
        }
        // The blob holds the target exactly: trimming the end would
        // strip a trailing space that is part of the name, so the raw
        // target is checked for empty/absolute instead.
        let target = String::from_utf8_lossy(&out.stdout);
        if target.is_empty() || target.starts_with('/') {
            return Ok(None);
        }
        let Some(resolved) = resolve_link_path(&current, &target) else {
            return Ok(None);
        };
        let mode = match listed.get(&resolved) {
            Some(mode) => Some(mode.clone()),
            None => git_ref_blob_mode(root, commit, &resolved)?,
        };
        match mode.as_deref() {
            None => return Ok(None),
            Some("120000") => current = resolved,
            Some(_) => return Ok(Some(resolved)),
        }
    }
    Ok(None)
}

/// The mode of one path at the ref, or `None` when the path names no
/// blob there: a single-entry `ls-tree` with the path passed
/// literally. The returned entry's path must be the probed path: a
/// probe of a directory lists its children, and the first child's
/// blob line must not stand in for the directory — a symlink to a
/// directory reads as absent. `-z` carries a magic name raw so the
/// comparison is exact.
fn git_ref_blob_mode(root: &Path, commit: &str, path: &str) -> Result<Option<String>, GeectlError> {
    let literal = format!(":(literal){path}");
    let out = run_git(root, "ls-tree", &["-z", commit, "--", &literal], &[])?;
    if !out.success {
        return Err(git_ref_error("ls-tree", &out.stderr));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for field in text.split('\0').filter(|field| !field.is_empty()) {
        let Some((meta, name)) = field.split_once('\t') else {
            continue;
        };
        if name != path {
            continue;
        }
        let mut fields = meta.split_whitespace();
        let mode = fields.next().unwrap_or("");
        let kind = fields.next().unwrap_or("");
        if kind == "blob" {
            return Ok(Some(mode.to_string()));
        }
        return Ok(None);
    }
    Ok(None)
}

/// Resolve a symlink target against the link's directory, lexically:
/// `.` and `..` collapse, and a target escaping the repository root
/// reads as absent.
fn resolve_link_path(link: &str, target: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if let Some((parent, _)) = link.rsplit_once('/') {
        parts.extend(parent.split('/').filter(|part| !part.is_empty()));
    }
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// A failed git read for `--git-ref`, as an input error: the ref
/// does not exist, or the directory is not in a repository.
fn git_ref_error(subcommand: &str, stderr: &[u8]) -> GeectlError {
    let text = String::from_utf8_lossy(stderr);
    let bounded: String = text.chars().take(500).collect();
    let detail = bounded.trim();
    let message = if detail.is_empty() {
        format!("git {subcommand} failed")
    } else {
        format!("git {subcommand} failed: {detail}")
    };
    GeectlError::new(ErrorKind::InvalidInput, message)
}

/// Where the target snapshot comes from: an OBS project/package,
/// a git ref in the checkout, or a directory holding the target's
/// files. Exactly one source; the three spell the same comparison
/// against three baselines the skill's `changes-patches.sh` knew
/// as `--target`, `--git-base` and `--base`.
#[derive(Debug, Clone)]
enum Target {
    Obs((String, String)),
    GitRef(String),
    Dir(PathBuf),
}

fn resolve_target(
    target_project: Option<String>,
    target_package: Option<String>,
    target_git_ref: Option<String>,
    target_dir: Option<PathBuf>,
) -> Result<Option<Target>, GeectlError> {
    match (target_project, target_package, target_git_ref, target_dir) {
        (Some(project), Some(package), None, None) => {
            Ok(Some(Target::Obs((project, package))))
        }
        (None, None, Some(git_ref), None) => Ok(Some(Target::GitRef(git_ref))),
        (None, None, None, Some(dir)) => Ok(Some(Target::Dir(dir))),
        (None, None, None, None) => Ok(None),
        (Some(_), None, _, _) | (None, Some(_), _, _) => Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "--target-project and --target-package go together: pass both or neither",
        )),
        _ => Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "--target-project/--target-package, --target-git-ref and --target-dir are three ways to name the target: pass exactly one",
        )),
    }
}

/// Read the target snapshot from a directory: the `.spec` and
/// `.changes` files by content, every other file by name — the same
/// shape `load_local` reads. A missing directory is an input error:
/// a mistyped baseline must never read as a new package.
fn load_target_dir(dir: &Path) -> Result<PackageSnapshot, GeectlError> {
    PackageSnapshot::from_dir(dir).map_err(|err| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("cannot read target directory {}: {err}", dir.display()),
        )
    })
}

fn load_local(dir: &Path) -> Result<PackageSnapshot, GeectlError> {
    let snapshot = PackageSnapshot::from_dir(dir).map_err(|err| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("cannot read package directory {}: {err}", dir.display()),
        )
    })?;
    if snapshot.spec_names().is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!("no .spec file in {}", dir.display()),
        ));
    }
    Ok(snapshot)
}

/// Fetch the target's current files: the file list, plus the text of
/// every `.spec` file and the normalized text of every `.changes`
/// file (fetched as bytes: a legacy-encoded target is not valid
/// UTF-8, and `cat` would error on it instead of reaching ChangesFileFormat). A
/// target that does not exist is `None` (a new package), never an
/// error; any other failure propagates — a failed lookup must never
/// read as good news.
fn fetch_target(
    debug: &Debug,
    project: &str,
    package: &str,
    instance: Option<&str>,
) -> Result<Option<PackageSnapshot>, GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let (base, _instances) = crate::cli_remote::obs_endpoint(instance)?;
    let client =
        ObsClient::with_base_and_credentials(&http, &base, crate::auth::Credentials::None)?
            .with_debug(debug.clone());
    fetch_target_with_client(&client, project, package)
}

/// The client-injected fetch_target: the file list is the
/// link-expanded one (`expand_link`, the skill's
/// `changes-patches.sh` merge: a plain link overlays the package's
/// own files on the target's, a branch link merges three ways
/// against its baserev), so a linked target compares against the
/// files the build sees, not the bare `_link` entry. The
/// `.changes`/`.spec` contents come from the final target the link
/// chain resolves to, like the script reads them from the resolved
/// target: a submission is judged against the ultimate target, not
/// the branch's stale copy of it. A dangling link — its target does
/// not exist — is a new package, like a missing target.
fn fetch_target_with_client(
    client: &ObsClient,
    project: &str,
    package: &str,
) -> Result<Option<PackageSnapshot>, GeectlError> {
    let expanded = match client.expand_link(project, package, None) {
        Ok(expanded) => expanded,
        Err(err) if err.kind == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut final_target = (project.to_string(), package.to_string());
    let mut next = expanded.target.clone();
    let mut depth = 0;
    while let Some((target_project, target_package)) = next {
        depth += 1;
        if depth > 5 {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "the link chain for {project}/{package} is deeper than 5 levels: the links likely form a cycle; check the _link files"
                ),
            ));
        }
        final_target = (target_project.clone(), target_package.clone());
        next = match client.expand_link(&target_project, &target_package, None) {
            Ok(expanded) => expanded.target,
            Err(err) if err.kind == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
    }
    let mut snapshot = PackageSnapshot::default();
    for file in expanded.files {
        if file.name.ends_with(".changes") {
            let bytes = client.cat_bytes(&final_target.0, &final_target.1, &file.name, None)?;
            snapshot
                .files
                .insert(file.name, normalize_changes_content(&bytes));
        } else if file.name.ends_with(".spec") {
            let content = client.cat(&final_target.0, &final_target.1, &file.name, None)?;
            snapshot.files.insert(file.name, content);
        } else {
            // The name alone is enough for the file-list rules (PatchesMentionedInChangelog);
            // a binary file must never be read as text.
            snapshot.files.insert(file.name, String::new());
        }
    }
    Ok(Some(snapshot))
}

/// The upstream NEWS section for the local version, when the
/// tarball is on disk and carries one. The second return value is
/// the lookup failure, when the lookup failed (as opposed to finding
/// no section) — the generate path reports it in its payload. EntryNeedsDetail no
/// longer distinguishes the no-news cases: the finding message only
/// says whether news was found.
fn lookup_news(dir: &Path, local: &PackageSnapshot) -> (Option<NewsSection>, Option<String>) {
    let spec_names = local.spec_names();
    let Some(spec_name) = spec_names.first() else {
        return (None, None);
    };
    let spec = parse_spec(&local.files[*spec_name]);
    let Some(version) = spec.version else {
        return (None, None);
    };
    let source0 = spec.sources.first().map(String::as_str);
    let Some(tarball) = find_tarball(dir, &version, source0) else {
        return (None, None);
    };
    match extract_news_section(&tarball, &version) {
        Ok(section) => (section, None),
        Err(err) => (None, Some(err.to_string())),
    }
}

/// What the first spec names for the UpstreamReleases fetch: the fetch runs
/// once, for the first spec's upstream, and every pair is ranged
/// against that list.
#[derive(Debug)]
enum FirstUpstream {
    /// No spec in the snapshot: no fetch, no list.
    NoSpec,
    /// A spec, but it names no forge or registry.
    NoUpstream,
    /// The upstream to fetch for the whole check.
    Source(UpstreamSource),
}

fn first_upstream(local: &PackageSnapshot, service_text: Option<&str>) -> FirstUpstream {
    let spec_names = local.spec_names();
    let Some(spec_name) = spec_names.first() else {
        return FirstUpstream::NoSpec;
    };
    let spec_text = &local.files[*spec_name];
    match detect_source(spec_text, service_text) {
        Some(source) => FirstUpstream::Source(source),
        None => FirstUpstream::NoUpstream,
    }
}

/// The upstream release list for the UpstreamReleases rule, when the local
/// spec names a forge or registry. Runs only when a target is
/// given and some pair needs a release list: a same-version,
/// downgrade, or snapshot validate resolves without one, so no
/// network call — none of them burns anonymous quota. A failed
/// fetch is not an error here — the rule reports it as a skip with
/// the reason, so an offline validate still exits clean when the
/// rest is clean.
fn lookup_releases(
    local: &PackageSnapshot,
    service_text: Option<&str>,
) -> Option<UpstreamReleases> {
    let source = match first_upstream(local, service_text) {
        FirstUpstream::NoSpec => return None,
        FirstUpstream::NoUpstream => return Some(UpstreamReleases::NoUpstream),
        FirstUpstream::Source(source) => source,
    };
    // The client is built only after the cheap exits: a package
    // with no spec or no upstream never constructs one.
    let client = match UreqClient::new(Timeout::default()) {
        Ok(client) => client,
        Err(err) => return Some(UpstreamReleases::LookupFailed(err.to_string())),
    };
    lookup_releases_with(&client, &source)
}

fn lookup_releases_with(
    client: &dyn HttpClient,
    source: &UpstreamSource,
) -> Option<UpstreamReleases> {
    match list_releases(client, source) {
        Ok(releases) => Some(UpstreamReleases::Fetched {
            releases,
            tag_prefix: source.tag_prefix.clone(),
        }),
        Err(reason) => Some(UpstreamReleases::LookupFailed(reason)),
    }
}

/// The resolved submitter identity for the EntryAuthorMatchesSubmitter author check, or
/// `None` when no level yields one. A lookup failure never fails
/// the validate: the rule is skipped with a reason instead, and the
/// failure is named on the debug channel.
fn resolve_validate_identity(debug: &Debug, instance: Option<&str>, dir: &Path) -> Option<String> {
    let resolved: Result<Option<String>, GeectlError> = (|| {
        let config = crate::config::load_config()?;
        let env = crate::auth::snapshot_env(&[VC_REALNAME_VAR, VC_MAILADDR_VAR])?;
        let (identity, _) = resolve_identity_with_source(
            &config,
            crate::config::identity_from_env_map(&env),
            dir,
            Some(|| obs_identity(debug, instance)),
        )?;
        Ok(identity)
    })();
    match resolved {
        Ok(identity) => identity,
        Err(err) => {
            debug.emit(&format!(
                "changelog: identity lookup failed ({err}); EntryAuthorMatchesSubmitter skipped"
            ));
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_validate(
    dir: &Path,
    target_project: Option<String>,
    target_package: Option<String>,
    target_git_ref: Option<String>,
    target_dir: Option<PathBuf>,
    entries: usize,
    git_ref: Option<String>,
    submission: bool,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let target = resolve_target(target_project, target_package, target_git_ref, target_dir)?;
    // `--submission` without a target is refused before any work:
    // validating first and refusing after would run the NEWS and
    // identity lookups for a report that is then thrown away.
    if submission && target.is_none() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "--submission needs a target; pass --target-project and --target-package, --target-git-ref, or --target-dir",
        ));
    }
    let (local, service_text) = match &git_ref {
        Some(git_ref) => {
            let (snapshot, service) = load_from_git_ref(dir, git_ref)?;
            if snapshot.spec_names().is_empty() {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!("no .spec file at ref {git_ref} in {}", dir.display()),
                ));
            }
            (snapshot, service)
        }
        None => (
            load_local(dir)?,
            std::fs::read_to_string(dir.join("_service")).ok(),
        ),
    };
    let target_snapshot = match &target {
        Some(Target::Obs((project, package))) => fetch_target(debug, project, package, instance)?,
        Some(Target::GitRef(git_ref)) => Some(load_from_git_ref(dir, git_ref)?.0),
        Some(Target::Dir(path)) => Some(load_target_dir(path)?),
        None => None,
    };
    let releases = match &target_snapshot {
        Some(target) if has_version_delta(&local, target) => {
            lookup_releases(&local, service_text.as_deref())
        }
        _ => None,
    };
    // The NEWS lookup needs the tarball on disk, so a ref
    // validates without it — EntryNeedsDetail still runs, without the news note.
    let (news, news_error) = match &git_ref {
        Some(_) => {
            debug.emit(
                "changelog: no NEWS lookup for --git-ref: the tarball is not on disk at the ref",
            );
            (None, None)
        }
        None => lookup_news(dir, &local),
    };
    // The lookup failure is not an EntryNeedsDetail skip: EntryNeedsDetail runs whether or not
    // news was found. Name it on the debug channel so a corrupt or
    // undecodable tarball is visible instead of silent.
    if let Some(reason) = news_error {
        debug.emit(&format!(
            "changelog: upstream NEWS lookup failed ({reason})"
        ));
    }
    let expected_author = resolve_validate_identity(debug, instance, dir);
    let options = ValidateOptions {
        entries,
        news_section: news.as_ref().map(|section| section.text.as_str()),
        releases,
        expected_author: expected_author.as_deref(),
        ..Default::default()
    };
    let report = validate(&local, target_snapshot.as_ref(), &options);
    let report = if submission {
        scope_to_submission(report, &local, target_snapshot.as_ref())
    } else {
        report
    };
    let skipped = report.skipped.clone();
    let target_text = match &target {
        Some(Target::Obs((project, package))) => format!(" target: {project}/{package}"),
        Some(Target::GitRef(git_ref)) => format!(" target ref: {git_ref}"),
        Some(Target::Dir(path)) => format!(" target dir: {}", path.display()),
        None => String::new(),
    };
    let ref_text = git_ref
        .as_ref()
        .map(|git_ref| format!(" ref: {git_ref}"))
        .unwrap_or_default();
    if report.passed() {
        let payload = json!({
            "dir": dir.display().to_string(),
            "git_ref": git_ref.as_ref(),
            "target_project": match &target {
                Some(Target::Obs((project, _))) => Some(project.as_str()),
                _ => None,
            },
            "target_package": match &target {
                Some(Target::Obs((_, package))) => Some(package.as_str()),
                _ => None,
            },
            "target_git_ref": match &target {
                Some(Target::GitRef(git_ref)) => Some(git_ref.as_str()),
                _ => None,
            },
            "target_dir": match &target {
                Some(Target::Dir(path)) => Some(path.display().to_string()),
                _ => None,
            },
            "findings": [],
            "skipped": skipped.iter().map(|s| json!({
                "rule": s.rule.id(),
                "reason": s.reason,
            })).collect::<Vec<_>>(),
            "verdict": "pass",
        });
        let mut text = format!("dir: {}{ref_text}{target_text}", dir.display());
        for skip in &skipped {
            text.push_str(&format!("\nskipped {}: {}", skip.rule.id(), skip.reason));
        }
        text.push_str("\nOK: clean");
        return Ok((payload, text));
    }
    let mut lines: Vec<String> = report
        .findings
        .iter()
        .map(|finding| {
            format!(
                "{}:{}: {}: {}",
                finding.file,
                finding.line,
                finding.rule.id(),
                finding.message
            )
        })
        .collect();
    for skip in &skipped {
        lines.push(format!("skipped {}: {}", skip.rule.id(), skip.reason));
    }
    Err(GeectlError::new(
        ErrorKind::ValidationFailed,
        format!(
            "{} finding(s):\n{}",
            report.findings.len(),
            lines.join("\n")
        ),
    ))
}

/// Resolve the identity with the level it came from: `"config"`,
/// `"env"`, `"obs"`, `"git"`, `"obs (unresolved)"`, or `"none"`.
/// The levels run in the order Tom decided (#405): the config
/// `[identity]` section, then the `VC_REALNAME` / `VC_MAILADDR`
/// environment, then the OBS account's real name and email, then
/// git identity (`user.name` / `user.email`). The OBS lookup runs
/// only when the config and env levels yield nothing, so a
/// half-configured OBS credential never breaks a generate the
/// config or env already identifies. A failed OBS lookup
/// propagates when it is a configuration, authentication, or
/// input error — a bad base or a bad login is a misconfiguration,
/// never a missing identity; any other lookup failure warns on
/// stderr and reads as no identity at that level, falling through
/// to git. When no
/// lookup is supplied and the config and env levels miss, the
/// level reports `"obs (unresolved)"` — OBS might still identify
/// the author, but resolving it needs the network, so the caller
/// reports it unresolved rather than falling through to git and
/// misattributing the level. `env_identity` is the env level
/// already resolved by the caller from an env snapshot (see
/// [`snapshot_env`]): a refused peek (a half-set
/// `VC_REALNAME`/`VC_MAILADDR` pair) propagates here — the strict
/// funnel fails on it — while the lenient caller
/// (`show_identity`) passes `Ok(None)` for it and reports the
/// level itself. It refuses when a lookup fails on a real
/// error — the OBS arm above, and the git arm below, whose
/// failure is always real (`git_identity` already reads every
/// benign absence as no identity). It returns `(None, "none")`
/// only when no level yields an identity and no lookup failed,
/// and the caller decides what that means.
pub(crate) fn resolve_identity_with_source(
    config: &Config,
    env_identity: Result<Option<Identity>, GeectlError>,
    dir: &Path,
    obs_lookup: Option<impl FnOnce() -> Result<Option<Identity>, GeectlError>>,
) -> Result<(Option<String>, &'static str), GeectlError> {
    if let Some(identity) = &config.identity {
        return Ok((Some(identity.format()), "config"));
    }
    if let Some(identity) = env_identity? {
        return Ok((Some(identity.format()), "env"));
    }
    match obs_lookup {
        Some(lookup) => match lookup() {
            Ok(Some(identity)) => return Ok((Some(identity.format()), "obs")),
            Ok(None) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConfigError | ErrorKind::AuthFailed | ErrorKind::InvalidInput
                ) =>
            {
                return Err(err);
            }
            Err(err) => {
                eprintln!(
                    "warning: the OBS identity lookup failed ({err}); falling back to git identity"
                );
            }
        },
        None => return Ok((None, "obs (unresolved)")),
    }
    match crate::working_copy::git_identity(dir) {
        Ok(Some(identity)) => return Ok((Some(identity.format()), "git")),
        Ok(None) => {}
        Err(err) => return Err(err),
    }
    Ok((None, "none"))
}

/// Resolve the author for a generated `.changes` entry, refusing
/// when no level yields an identity rather than writing an entry
/// with no author. See [`resolve_identity_with_source`] for the
/// level order.
pub(crate) fn resolve_changelog_identity(
    config: &Config,
    env: &HashMap<String, String>,
    dir: &Path,
    obs_lookup: impl FnOnce() -> Result<Option<Identity>, GeectlError>,
) -> Result<String, GeectlError> {
    match resolve_identity_with_source(
        config,
        crate::config::identity_from_env_map(env),
        dir,
        Some(obs_lookup),
    )? {
        (Some(identity), _) => Ok(identity),
        (None, _) => Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "no changelog identity found: set [identity] name and email in the config file, VC_REALNAME and VC_MAILADDR in the environment, or pass --author 'Name <email>'",
        )),
    }
}

/// The OBS-account level of the identity chain: the authenticated
/// user's real name and email from `whois`. No username in the
/// credentials (API-key auth carries none) yields nothing — the
/// chain falls through to git. With `--instance`, nothing
/// configured anywhere yields nothing the same way: the chain
/// falls through to git, like no `--instance` with nothing
/// configured. Anything configured anywhere means the flagged
/// alias's absence is a misconfiguration, and the strict resolve
/// below fails closed naming the alias variables. A half-set or
/// malformed credential is still a configuration error: it fails
/// in the resolver below, never silently papered over by the git
/// author.
fn obs_identity(debug: &Debug, instance: Option<&str>) -> Result<Option<Identity>, GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let (base, instances) = crate::cli_remote::obs_endpoint(instance)?;
    if !crate::auth::EnvObsAuth::obs_has_any_credential(&instances)? {
        return Ok(None);
    }
    let credentials = crate::auth::EnvObsAuth::credentials_for_call(&base, instance, &instances)?;
    let client =
        ObsClient::with_base_and_credentials(&http, &base, credentials)?.with_debug(debug.clone());
    identity_from_obs_client(&client)
}

/// The identity `config show` reports, with the level it came
/// from — the same funnel as `resolve_changelog_identity`, but
/// without taking the network by default: `resolve_obs` runs the
/// OBS lookup over the network (errors propagate, like a
/// generate); without it, a credential carrying a username means
/// OBS might still identify the author, so the level reports
/// `"obs (unresolved)"` instead of git's answer — and a
/// credential with no username (or none readable at all) yields
/// no OBS identity without a call, so the funnel falls through
/// to git. A misconfigured level never fails the show: a half-set
/// env identity reports `"env (unresolved)"`, a credential that
/// cannot even be read reports `"obs (error)"`, and `obs_auth`
/// already reports the misconfiguration.
pub fn show_identity(
    config: &Config,
    instance: Option<&str>,
    debug: &Debug,
    resolve_obs: bool,
) -> Result<(Option<String>, &'static str), GeectlError> {
    let env = crate::auth::snapshot_env(&[VC_REALNAME_VAR, VC_MAILADDR_VAR])?;
    let dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    // The env level is peeked leniently: a half-set identity never
    // fails the show — the level reports `env (unresolved)` instead.
    // The config level wins over env, so a broken env only matters
    // when no config identity is set.
    let env_peek = crate::config::identity_from_env_map(&env);
    if config.identity.is_none() && env_peek.is_err() {
        return Ok((None, "env (unresolved)"));
    }
    let env_identity = env_peek.ok().flatten();
    if resolve_obs {
        return resolve_identity_with_source(
            config,
            Ok(env_identity),
            &dir,
            Some(|| obs_identity(debug, instance)),
        );
    }
    if config.identity.is_none() && env_identity.is_none() {
        match obs_username_available(instance) {
            Ok(true) => return Ok((None, "obs (unresolved)")),
            Err(_) => return Ok((None, "obs (error)")),
            Ok(false) => {}
        }
    }
    resolve_identity_with_source(config, Ok(env_identity), &dir, Some(|| Ok(None)))
}

/// Whether the OBS credentials resolve to a username at all —
/// the no-network peek for [`show_identity`]: only a username
/// could identify the author over `whois`, so a credential
/// without one (API-key auth, or nothing configured) yields no
/// OBS identity without a call. A credential that cannot even be
/// read is an error, not an absence: the caller reports the OBS
/// level as `"obs (error)"` instead of falling through to git
/// and misattributing the level — `generate` would fail closed
/// on the same credential. An unresolvable endpoint is an error
/// too, reported the same way. An alias with no token is a
/// misconfiguration when anything is configured anywhere — the
/// anywhere gate above already established that — so the show
/// reports `obs (error)` like `generate` fails closed; only
/// when nothing is configured anywhere does the alias read as
/// not configured and fall through to git. A half-set alias
/// errors either way.
fn obs_username_available(instance: Option<&str>) -> Result<bool, GeectlError> {
    let (base, instances) = crate::cli_remote::obs_endpoint(instance)?;
    if !crate::auth::EnvObsAuth::obs_has_any_credential(&instances)? {
        return Ok(false);
    }
    let resolved = match instance {
        Some(alias) => {
            match crate::auth::EnvObsAuth::credentials_for_instance_optional(alias, &instances)? {
                Some(creds) => creds,
                // The anywhere gate above already ran, so
                // something is configured somewhere: an alias
                // with no token is a misconfiguration here, not
                // an absence. Resolve strictly so the error names
                // the alias variables, like `generate` does.
                None => crate::auth::EnvObsAuth::credentials_for_call(&base, instance, &instances)?,
            }
        }
        None => crate::auth::EnvObsAuth::credentials_for_call(&base, None, &instances)?,
    };
    Ok(resolved.username().is_some())
}

fn identity_from_obs_client(client: &ObsClient) -> Result<Option<Identity>, GeectlError> {
    let Some(login) = client.credentials().username() else {
        return Ok(None);
    };
    let person = client.whois(login)?;
    Ok(identity_from_person(&person))
}

/// The OBS `whois` person as a changelog identity: real name and
/// email, both present and well-shaped, or nothing. A person
/// carrying only one of the two does not identify an author.
fn identity_from_person(person: &Person) -> Option<Identity> {
    let name = person
        .realname
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let email = person
        .email
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    if !crate::config::identity_shape_ok(name, email) {
        return None;
    }
    Some(Identity {
        name: name.to_string(),
        email: email.to_string(),
    })
}

fn parse_author(author: &str) -> Result<String, GeectlError> {
    let Some((name, rest)) = author.split_once('<') else {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "--author takes 'Name <email>', got a value with no <email>",
        ));
    };
    // The same form `validate` ChangesFileFormat demands of a header author: a
    // non-empty name, and an email with no whitespace.
    let email = rest.strip_suffix('>').unwrap_or(rest);
    if name.trim().is_empty()
        || !rest.ends_with('>')
        || email.is_empty()
        || !email.contains('@')
        || email.contains(char::is_whitespace)
    {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "--author takes 'Name <email>' with a non-empty name and an email address",
        ));
    }
    Ok(author.trim().to_string())
}

/// Write a generated entry into a `.changes` file: the preserved
/// entries are normalized on write, then the entry is prepended.
/// The write is atomic (a temp file in the same directory, then a
/// rename), so a crash or a full disk never leaves a truncated
/// `.changes` behind.
/// Returns the single-byte-guess warning, when the old content
/// was transcoded from a guessed single-byte encoding: the caller
/// prints it visibly (stderr), so a wrong guess is noticed instead
/// of silently rewriting the file.
fn write_generated_entry(
    changes_path: &Path,
    entry: &str,
    debug: &Debug,
) -> Result<Option<String>, GeectlError> {
    refuse_symlink_destination(changes_path)?;
    // Only a missing file reads as empty: any other read error
    // (permission denied, EISDIR, I/O) propagates instead of
    // silently dropping the preserved entries.
    let old_bytes = match std::fs::read(changes_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            return Err(GeectlError::new(
                ErrorKind::InternalError,
                format!("cannot read {}: {err}", changes_path.display()),
            ));
        }
    };
    let prepended = prepend_entry(&old_bytes, entry).map_err(|err| {
        GeectlError::new(
            ErrorKind::InternalError,
            format!("cannot write {}: {err}", changes_path.display()),
        )
    })?;
    // Name the guessed encoding on the debug channel, so a wrong
    // guess is visible instead of silent: the normalized text is
    // only as good as the guess.
    if let Some(encoding) = prepended.source_encoding {
        debug.emit(&format!(
            "changelog: normalized {} from {encoding} to UTF-8",
            changes_path.display()
        ));
    }
    // A single-byte guess can never be wrong loudly: the write
    // keeps the transcode, but the guess is warned about visibly
    // (not only on the debug channel), naming the encoding.
    let warning = if prepended.guessed_single_byte {
        prepended.source_encoding.map(|encoding| {
            format!(
                "warning: {} was transcoded from {encoding} to UTF-8; a single-byte guess cannot be verified, so check the preserved entries",
                changes_path.display()
            )
        })
    } else {
        None
    };
    write_file_atomically(changes_path, prepended.content.as_bytes())?;
    Ok(warning)
}

/// Write `content` to `path` atomically: a temp file in the same
/// directory, then a rename over the destination. The rename
/// replaces the destination itself — even if the path became a
/// symlink after the refusal check, the link is replaced, never
/// followed. The temp file is hidden (dot-prefixed) so a leftover
/// is never picked up as a package file.
fn write_file_atomically(path: &Path, content: &[u8]) -> Result<(), GeectlError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    // Pid + counter, so two writes in one process never share a name.
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp_path = parent.join(format!(
        ".{file_name}.tmp.{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let write = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temp_path)?;
        // Keep the destination's permissions: a fresh temp file is
        // 0666 & ~umask, which would silently widen a 0600
        // `.changes` to 0644 on rename.
        if let Ok(metadata) = std::fs::metadata(path) {
            std::fs::set_permissions(&temp_path, metadata.permissions())?;
        }
        file.write_all(content)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write {
        let _ = std::fs::remove_file(&temp_path);
        return Err(GeectlError::new(
            ErrorKind::InternalError,
            format!("cannot write {}: {err}", path.display()),
        ));
    }
    if let Err(err) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(GeectlError::new(
            ErrorKind::InternalError,
            format!("cannot write {}: {err}", path.display()),
        ));
    }
    // Sync the directory so the rename itself is durable, not just
    // the file's contents.
    sync_dir_after_rename(parent);
    Ok(())
}

/// Sync `dir` after a rename so the rename itself is durable.
/// Unix-only: opening a directory is not portable. Best-effort:
/// the rename already happened, so a failure here must not report
/// the write as failed.
#[cfg(unix)]
fn sync_dir_after_rename(dir: &Path) {
    if let Ok(dir) = std::fs::File::open(dir) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir_after_rename(_dir: &Path) {}

/// Refuse a `--write` destination that is a symlink: the write
/// would follow it out of the checkout (`foo.changes` linked at
/// `~/.bashrc` turns `--write` into an arbitrary overwrite).
fn refuse_symlink_destination(path: &Path) -> Result<(), GeectlError> {
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(GeectlError::new(
            ErrorKind::ValidationFailed,
            format!(
                "refusing to write {}: the destination is a symlink",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Print the resolved `.changes` entry author: the same value a
/// bare `changelog generate` writes, from the same identity chain
/// (#405). The text is the author line itself, so a caller can
/// capture it directly; the payload carries the author and the
/// directory the git level read from.
fn run_identity(
    dir: &Path,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    identity_output(
        &crate::config::load_config()?,
        &crate::auth::snapshot_env(&[VC_REALNAME_VAR, VC_MAILADDR_VAR])?,
        dir,
        || obs_identity(debug, instance),
    )
}

/// The identity leaf with its inputs injected: the resolution order
/// is `resolve_changelog_identity`'s, the leaf only shapes the
/// output.
fn identity_output(
    config: &Config,
    env: &HashMap<String, String>,
    dir: &Path,
    obs_lookup: impl FnOnce() -> Result<Option<Identity>, GeectlError>,
) -> Result<(Value, String), GeectlError> {
    let author = resolve_changelog_identity(config, env, dir, obs_lookup)?;
    let payload = json!({
        "dir": dir.display().to_string(),
        "author": author,
    });
    Ok((payload, author))
}

#[allow(clippy::too_many_arguments)]
fn run_generate(
    dir: &Path,
    target_project: Option<String>,
    target_package: Option<String>,
    author: Option<String>,
    message: Vec<String>,
    write: bool,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let author = match author {
        Some(author) => parse_author(&author)?,
        None => {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                "generate needs --author 'Name <email>' for the entry header",
            ));
        }
    };
    // A message must carry text: blank lines or a bare bullet
    // marker alone render to no bullet at all. Leading and
    // trailing blank lines are trimmed first, so a message that
    // is only whitespace around its text still renders as one
    // bullet.
    let messages: Vec<String> = message
        .iter()
        .map(|message| message.trim().to_string())
        .collect();
    for message in &messages {
        if message_bullets(message)
            .iter()
            .all(|line| line.trim().is_empty())
        {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                "--message must carry text, not just blank lines or a bare bullet marker",
            ));
        }
    }
    let target = resolve_target(target_project, target_package, None, None)?;
    let local = load_local(dir)?;
    let target_snapshot = match &target {
        Some(Target::Obs((project, package))) => fetch_target(debug, project, package, instance)?,
        // Generate has no --target-git-ref/--target-dir flags, so
        // its target is always an OBS project/package or none.
        Some(_) => unreachable!("generate names its target only as an OBS project/package"),
        None => None,
    };
    // NEWS is only looked up for a new version: when the version
    // is unchanged, the upstream section for it was already
    // distilled when the version landed, so there is nothing to
    // extract.
    let (news, news_error) = if version_is_new(&local, target_snapshot.as_ref()) {
        lookup_news(dir, &local)
    } else {
        (None, None)
    };
    let generation = generate(
        &local,
        target_snapshot.as_ref(),
        &author,
        news.as_ref(),
        &messages,
    )?;
    let spec_name = local
        .spec_names()
        .first()
        .copied()
        .unwrap_or("")
        .to_string();
    let changes_name = format!(
        "{}.changes",
        spec_name.strip_suffix(".spec").unwrap_or(&spec_name)
    );
    let mut payload = json!({
        "dir": dir.display().to_string(),
        "target_project": match &target {
            Some(Target::Obs((project, _))) => Some(project.as_str()),
            _ => None,
        },
        "target_package": match &target {
            Some(Target::Obs((_, package))) => Some(package.as_str()),
            _ => None,
        },
        "entry": generation.entry,
        "needs_detail": generation.needs_detail,
        "news_found": generation.news_found,
        "slots": generation.slots,
        "news_error": news_error,
    });
    if !write {
        return Ok((payload, generation.entry));
    }
    // An incomplete draft is never written: a needs-detail flag, or
    // any unfilled TODO slot. The draft goes to stdout only, with
    // the refusal naming what is missing.
    let mut reasons: Vec<String> = Vec::new();
    if generation.needs_detail {
        reasons.push(
            "upstream news exists for the new version and the draft has no substantive line beyond the version line"
                .to_string(),
        );
    }
    if generation.slots > 0 {
        reasons.push(format!(
            "the draft still carries {} unfilled TODO slot(s)",
            generation.slots
        ));
    }
    if !reasons.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::ValidationFailed,
            format!(
                "refusing to write an incomplete entry (EntryNeedsDetail needs-detail): {} — fill in the TODO slots and distill the highlights first:\n{}",
                reasons.join("; "),
                generation.entry
            ),
        ));
    }
    let changes_path = dir.join(&changes_name);
    if let Some(warning) = write_generated_entry(&changes_path, &generation.entry, debug)? {
        eprintln!("{warning}");
    }
    payload["written"] = json!(changes_path.display().to_string());
    Ok((payload, generation.entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changelog::upstream::UpstreamKind;
    use crate::obs::test_support::FakeHttp;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    /// One generated entry, shared by the write tests.
    const ENTRY: &str = "-------------------------------------------------------------------\nMon Nov 23 00:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.1\n\n";

    fn identity_config() -> Config {
        Config {
            identity: Some(Identity {
                name: "Config Author".to_string(),
                email: "config@example.com".to_string(),
            }),
            ..Default::default()
        }
    }

    fn env_identity() -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert(VC_REALNAME_VAR.to_string(), "Env Author".to_string());
        env.insert(VC_MAILADDR_VAR.to_string(), "env@example.com".to_string());
        env
    }

    fn obs_identity() -> Identity {
        Identity {
            name: "Obs Author".to_string(),
            email: "obs@example.com".to_string(),
        }
    }

    #[test]
    fn resolve_identity_config_wins_and_obs_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let obs_called = std::cell::Cell::new(false);
        let author =
            resolve_changelog_identity(&identity_config(), &env_identity(), dir.path(), || {
                obs_called.set(true);
                Ok(Some(obs_identity()))
            })
            .unwrap();
        assert_eq!(author, "Config Author <config@example.com>");
        assert!(
            !obs_called.get(),
            "the OBS lookup must not run when the config identifies"
        );
    }

    #[test]
    fn resolve_identity_env_wins_over_obs() {
        let dir = tempfile::tempdir().unwrap();
        let obs_called = std::cell::Cell::new(false);
        let author =
            resolve_changelog_identity(&Config::default(), &env_identity(), dir.path(), || {
                obs_called.set(true);
                Ok(Some(obs_identity()))
            })
            .unwrap();
        assert_eq!(author, "Env Author <env@example.com>");
        assert!(
            !obs_called.get(),
            "the OBS lookup must not run when the env identifies"
        );
    }

    #[test]
    fn resolve_identity_env_partial_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = HashMap::new();
        env.insert(VC_REALNAME_VAR.to_string(), "Env Author".to_string());
        let err = resolve_changelog_identity(&Config::default(), &env, dir.path(), || {
            Ok(Some(obs_identity()))
        })
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::ConfigError);
        assert!(err.context.contains(VC_MAILADDR_VAR), "{}", err.context);
    }

    #[test]
    fn resolve_identity_obs_used_when_config_and_env_empty() {
        let dir = tempfile::tempdir().unwrap();
        let author =
            resolve_changelog_identity(&Config::default(), &HashMap::new(), dir.path(), || {
                Ok(Some(obs_identity()))
            })
            .unwrap();
        assert_eq!(author, "Obs Author <obs@example.com>");
    }

    #[test]
    fn resolve_identity_obs_error_falls_through_to_git() {
        // A genuine lookup failure reads as no identity at that
        // level: the chain falls through to git identity instead
        // of failing the whole generate. A misconfiguration does
        // not fall through (see the InvalidInput test below).
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        for (key, value) in [
            ("user.name", "Git Author"),
            ("user.email", "git@example.com"),
        ] {
            std::process::Command::new("git")
                .args(["config", "--local", key, value])
                .current_dir(dir.path())
                .output()
                .unwrap();
        }
        let author =
            resolve_changelog_identity(&Config::default(), &HashMap::new(), dir.path(), || {
                Err(GeectlError::new(
                    ErrorKind::ServerError,
                    "unexpected OBS person response for login \"jane\"",
                ))
            })
            .unwrap();
        assert_eq!(author, "Git Author <git@example.com>");
    }

    #[test]
    fn resolve_identity_obs_invalid_input_propagates() {
        // A bad base or a bad login in the OBS lookup is a
        // misconfiguration, not a missing identity: it is reported
        // instead of falling through to git, so a broken
        // credential is never silently papered over by the git
        // author.
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        for (key, value) in [
            ("user.name", "Git Author"),
            ("user.email", "git@example.com"),
        ] {
            std::process::Command::new("git")
                .args(["config", "--local", key, value])
                .current_dir(dir.path())
                .output()
                .unwrap();
        }
        let err =
            resolve_changelog_identity(&Config::default(), &HashMap::new(), dir.path(), || {
                Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    "invalid OBS login name: \"bad login\"",
                ))
            })
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(
            err.context.contains("invalid OBS login name"),
            "{}",
            err.context
        );
    }

    #[test]
    fn resolve_identity_git_failure_propagates() {
        // A broken git config is an error, not a missing identity:
        // the funnel reports the git failure instead of refusing
        // with "no changelog identity found".
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        std::fs::write(dir.path().join(".git").join("config"), "[user\n").unwrap();
        let err =
            resolve_changelog_identity(&Config::default(), &HashMap::new(), dir.path(), || {
                Ok(None)
            })
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InternalError);
        assert!(err.context.contains("bad config"), "{}", err.context);
    }

    #[test]
    fn resolve_identity_obs_config_error_propagates() {
        // A configuration error in the OBS lookup is not a
        // missing identity: it is reported instead of falling
        // through to git, so a broken credential is never
        // silently papered over by the git author.
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        for (key, value) in [
            ("user.name", "Git Author"),
            ("user.email", "git@example.com"),
        ] {
            std::process::Command::new("git")
                .args(["config", "--local", key, value])
                .current_dir(dir.path())
                .output()
                .unwrap();
        }
        let err = resolve_changelog_identity(&Config::default(), &HashMap::new(), dir.path(), || {
            Err(GeectlError::new(
                ErrorKind::ConfigError,
                "OBS accepts Basic credentials or a Bearer <redacted>; an SSH key cannot authenticate it",
            ))
        })
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::ConfigError);
        assert!(err.context.contains("SSH key"), "{}", err.context);
    }

    #[test]
    fn resolve_identity_obs_auth_failed_propagates() {
        // An authentication failure in the OBS lookup is not a
        // missing identity: it is reported instead of falling
        // through to git, so a broken credential is never
        // silently papered over by the git author.
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        for (key, value) in [
            ("user.name", "Git Author"),
            ("user.email", "git@example.com"),
        ] {
            std::process::Command::new("git")
                .args(["config", "--local", key, value])
                .current_dir(dir.path())
                .output()
                .unwrap();
        }
        let err =
            resolve_changelog_identity(&Config::default(), &HashMap::new(), dir.path(), || {
                Err(GeectlError::new(
                    ErrorKind::AuthFailed,
                    "OBS whois failed: 401 Unauthorized",
                ))
            })
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::AuthFailed);
        assert!(err.context.contains("401"), "{}", err.context);
    }

    #[test]
    fn resolve_identity_obs_empty_falls_through_to_git() {
        // A genuine empty result — no username in the
        // credentials, so no OBS identity — falls through to git.
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        for (key, value) in [
            ("user.name", "Git Author"),
            ("user.email", "git@example.com"),
        ] {
            std::process::Command::new("git")
                .args(["config", "--local", key, value])
                .current_dir(dir.path())
                .output()
                .unwrap();
        }
        let author =
            resolve_changelog_identity(&Config::default(), &HashMap::new(), dir.path(), || {
                Ok(None)
            })
            .unwrap();
        assert_eq!(author, "Git Author <git@example.com>");
    }

    #[test]
    fn resolve_identity_obs_error_still_refuses_when_nothing_found() {
        // The OBS failure is not the refusal: with no identity at
        // any level the error is the missing-identity one.
        let err = resolve_changelog_identity(
            &Config::default(),
            &HashMap::new(),
            Path::new("/definitely/not/a/real/dir"),
            || {
                Err(GeectlError::new(
                    ErrorKind::ServerError,
                    "unexpected OBS person response for login \"jane\"",
                ))
            },
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(
            err.context.contains("no changelog identity"),
            "{}",
            err.context
        );
        assert!(
            !err.context.contains("unexpected OBS person response"),
            "{}",
            err.context
        );
    }

    #[test]
    fn resolve_identity_refuses_when_nothing_found() {
        // A missing dir makes the git level read as no identity
        // without touching the developer's global git config, so
        // the refusal is deterministic in any checkout.
        let err = resolve_changelog_identity(
            &Config::default(),
            &HashMap::new(),
            Path::new("/definitely/not/a/real/dir"),
            || Ok(None),
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(
            err.context.contains("no changelog identity"),
            "{}",
            err.context
        );
        assert!(err.context.contains("[identity]"), "{}", err.context);
        assert!(err.context.contains("VC_REALNAME"), "{}", err.context);
        assert!(err.context.contains("--author"), "{}", err.context);
    }

    #[test]
    fn resolve_identity_with_source_reports_each_level() {
        // The source is the level the identity came from, and the
        // lookup runs only when the config and env levels miss —
        // the same funnel `config show` reports.
        let missing = Path::new("/definitely/not/a/real/dir");
        let (identity, source) = resolve_identity_with_source(
            &identity_config(),
            crate::config::identity_from_env_map(&env_identity()),
            missing,
            Some(|| Ok(Some(obs_identity()))),
        )
        .unwrap();
        assert_eq!(
            identity.as_deref(),
            Some("Config Author <config@example.com>")
        );
        assert_eq!(source, "config");
        let (identity, source) = resolve_identity_with_source(
            &Config::default(),
            crate::config::identity_from_env_map(&env_identity()),
            missing,
            Some(|| Ok(Some(obs_identity()))),
        )
        .unwrap();
        assert_eq!(identity.as_deref(), Some("Env Author <env@example.com>"));
        assert_eq!(source, "env");
        let (identity, source) = resolve_identity_with_source(
            &Config::default(),
            crate::config::identity_from_env_map(&HashMap::new()),
            missing,
            Some(|| Ok(Some(obs_identity()))),
        )
        .unwrap();
        assert_eq!(identity.as_deref(), Some("Obs Author <obs@example.com>"));
        assert_eq!(source, "obs");
        let (identity, source) = resolve_identity_with_source(
            &Config::default(),
            crate::config::identity_from_env_map(&HashMap::new()),
            missing,
            Some(|| Ok(None)),
        )
        .unwrap();
        assert_eq!(identity, None);
        assert_eq!(source, "none");
    }

    #[test]
    fn resolve_identity_with_source_without_lookup_reports_obs_unresolved() {
        // No lookup means OBS might still win: the level reports
        // `obs (unresolved)` without consulting git — a git answer
        // must never be misattributed to OBS.
        let (identity, source) = resolve_identity_with_source(
            &Config::default(),
            crate::config::identity_from_env_map(&HashMap::new()),
            Path::new("/definitely/not/a/real/dir"),
            None::<fn() -> Result<Option<Identity>, GeectlError>>,
        )
        .unwrap();
        assert_eq!(identity, None);
        assert_eq!(source, "obs (unresolved)");
    }

    #[test]
    fn resolve_identity_with_source_propagates_a_refused_env_peek() {
        // The strict funnel (generate) fails on a half-set env
        // identity instead of reading it as no identity: only
        // `show_identity` peeks leniently.
        let mut env = HashMap::new();
        env.insert(VC_REALNAME_VAR.to_string(), "Half Author".to_string());
        let err = resolve_identity_with_source(
            &Config::default(),
            crate::config::identity_from_env_map(&env),
            Path::new("/definitely/not/a/real/dir"),
            Some(|| Ok(Some(obs_identity()))),
        )
        .unwrap_err();
        assert!(err.context.contains(VC_MAILADDR_VAR), "{}", err.context);
    }

    fn test_person(realname: Option<&str>, email: Option<&str>) -> Person {
        Person {
            login: "jane".to_string(),
            email: email.map(str::to_string),
            realname: realname.map(str::to_string),
            state: "confirmed".to_string(),
        }
    }

    #[test]
    fn identity_from_person_needs_both() {
        assert_eq!(
            identity_from_person(&test_person(
                Some("Jane Packager"),
                Some("jane@example.com")
            )),
            Some(Identity {
                name: "Jane Packager".to_string(),
                email: "jane@example.com".to_string(),
            })
        );
        assert_eq!(
            identity_from_person(&test_person(Some("Jane Packager"), None)),
            None
        );
        assert_eq!(
            identity_from_person(&test_person(None, Some("jane@example.com"))),
            None
        );
        assert_eq!(identity_from_person(&test_person(None, None)), None);
    }

    #[test]
    fn identity_from_person_rejects_misshapen() {
        assert_eq!(
            identity_from_person(&test_person(Some("Jane Packager"), Some("not-an-email"))),
            None
        );
        assert_eq!(
            identity_from_person(&test_person(Some("  "), Some("jane@example.com"))),
            None
        );
    }

    #[test]
    #[cfg(unix)]
    fn write_destination_refuses_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.changes");
        std::fs::write(&target, "original\n").unwrap();
        let link = dir.path().join("foo.changes");
        symlink(&target, &link).unwrap();
        let err = refuse_symlink_destination(&link).expect_err("symlink is refused");
        assert_eq!(err.kind, ErrorKind::ValidationFailed);
        assert!(err.context.contains("is a symlink"));
        // A regular file and a missing file are both fine.
        assert!(refuse_symlink_destination(&target).is_ok());
        assert!(refuse_symlink_destination(&dir.path().join("missing.changes")).is_ok());
    }

    #[test]
    fn write_generated_entry_normalizes_preserved_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.changes");
        // A long-lived file: a UTF-8 entry above a Latin-1 entry
        // with trailing spaces.
        let mut old = "-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - Tomás Chvátal <tomas.chvatal@gmail.com>\n\n- Update to 2.0   \n\n-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - Andr".as_bytes().to_vec();
        old.extend_from_slice(b"\xe9 Martin <andre@example.com>\n\n- Fix the th\xe9\n");
        std::fs::write(&path, &old).unwrap();
        let entry = "-------------------------------------------------------------------\nMon Nov 23 00:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.1\n\n";
        let warning =
            write_generated_entry(&path, entry, &Debug::disabled()).expect("write succeeds");
        assert!(warning.is_some_and(|warning| warning.contains("windows-1252")));
        let written = std::fs::read(&path).unwrap();
        let mut expected = entry.as_bytes().to_vec();
        expected.extend_from_slice("-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - Tomás Chvátal <tomas.chvatal@gmail.com>\n\n- Update to 2.0\n\n-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - André Martin <andre@example.com>\n\n- Fix the thé\n".as_bytes());
        assert_eq!(written, expected);
    }

    #[test]
    #[cfg(unix)]
    fn write_generated_entry_refuses_a_symlink_and_leaves_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.changes");
        std::fs::write(&target, "original\n").unwrap();
        let link = dir.path().join("foo.changes");
        symlink(&target, &link).unwrap();
        let err = write_generated_entry(&link, ENTRY, &Debug::disabled())
            .expect_err("symlink is refused");
        assert_eq!(err.kind, ErrorKind::ValidationFailed);
        assert!(err.context.contains("is a symlink"));
        assert_eq!(std::fs::read(&target).unwrap(), b"original\n");
    }

    #[test]
    #[cfg(unix)]
    fn write_generated_entry_propagates_an_unreadable_file() {
        // Runs as the invoking user; root bypasses permissions.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.changes");
        std::fs::write(&path, "original\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = write_generated_entry(&path, ENTRY, &Debug::disabled())
            .expect_err("unreadable file errors");
        assert!(err.context.contains("cannot read"));
        // Restore permissions so cleanup can remove the file.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"original\n");
    }

    #[test]
    #[cfg(unix)]
    fn write_generated_entry_keeps_the_destination_permissions() {
        // A 0600 `.changes` must stay 0600: the temp file is
        // created 0666 & ~umask and the rename must not widen it.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.changes");
        std::fs::write(&path, "original\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let warning =
            write_generated_entry(&path, ENTRY, &Debug::disabled()).expect("write succeeds");
        assert!(warning.is_none());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn write_generated_entry_warns_on_a_single_byte_guess() {
        // PROBE1 shape end to end: a mixed file with one lone
        // corrupt byte still writes — the guess cannot be refused —
        // but the write warns, naming windows-1252, instead of
        // staying silent. The corrupt byte was transcoded (as
        // U+201A), not refused.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.changes");
        let mut old = "-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - Tom\u{e1}s Chv\u{e1}tal <tomas.chvatal@gmail.com>\n\n- Update to 2.0\n\n-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - Andr".as_bytes().to_vec();
        old.extend_from_slice(b"\xe9 Martin <andre@example.com>\n\n- Fix the th\xe9\n");
        old.extend_from_slice(b"\x82\n");
        std::fs::write(&path, &old).unwrap();
        let warning =
            write_generated_entry(&path, ENTRY, &Debug::disabled()).expect("write succeeds");
        let warning = warning.expect("a single-byte guess warns");
        assert!(warning.contains("windows-1252"), "{warning}");
        let written = std::fs::read(&path).unwrap();
        assert!(String::from_utf8_lossy(&written).contains('\u{201A}'));
    }

    #[test]
    fn write_generated_entry_refuses_undecodable_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.changes");
        // Truncated UTF-16: the whole-input decode hits the lone byte.
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend("ab\n".encode_utf16().flat_map(|unit| unit.to_le_bytes()));
        bytes.push(0x61);
        std::fs::write(&path, &bytes).unwrap();
        let err = write_generated_entry(&path, ENTRY, &Debug::disabled())
            .expect_err("undecodable bytes are refused");
        assert!(err.context.contains("no known encoding decodes"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn run_validate_logs_a_failed_news_lookup_on_the_debug_channel() {
        // A corrupt tarball reads as a plain EntryNeedsDetail finding; the lookup
        // failure itself is named on the debug channel, not silent.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n%changelog\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("foo.changes"),
            "-------------------------------------------------------------------\nMon Nov 23 00:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n-------------------------------------------------------------------\nMon Nov 16 00:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("foo-2.0.tar.gz"), b"not a tarball at all").unwrap();
        let (debug, lines) = Debug::captured(true, false);
        let err = run_validate(
            dir.path(),
            None,
            None,
            None,
            None,
            1,
            None,
            false,
            &debug,
            None,
        )
        .expect_err("a bare update is an EntryNeedsDetail finding");
        assert!(err.context.contains("finding(s)"), "{}", err.context);
        let lines = lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("upstream NEWS lookup failed")),
            "debug lines: {lines:?}"
        );
    }

    #[test]
    fn identity_prints_the_config_author() {
        let dir = tempfile::tempdir().unwrap();
        let (payload, text) =
            identity_output(&identity_config(), &env_identity(), dir.path(), || {
                Ok(Some(obs_identity()))
            })
            .unwrap();
        assert_eq!(text, "Config Author <config@example.com>");
        assert_eq!(payload["author"], "Config Author <config@example.com>");
        assert_eq!(payload["dir"], dir.path().display().to_string());
    }

    #[test]
    fn identity_env_wins_when_config_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (payload, text) =
            identity_output(&Config::default(), &env_identity(), dir.path(), || {
                Ok(Some(obs_identity()))
            })
            .unwrap();
        assert_eq!(text, "Env Author <env@example.com>");
        assert_eq!(payload["author"], "Env Author <env@example.com>");
    }

    #[test]
    fn identity_obs_used_when_config_and_env_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (_, text) = identity_output(&Config::default(), &HashMap::new(), dir.path(), || {
            Ok(Some(obs_identity()))
        })
        .unwrap();
        assert_eq!(text, "Obs Author <obs@example.com>");
    }

    #[test]
    fn identity_refuses_when_nothing_found() {
        // A missing dir makes the git level read as no identity
        // without touching the developer's global git config, so
        // the refusal is deterministic in any checkout.
        let err = identity_output(
            &Config::default(),
            &HashMap::new(),
            Path::new("/definitely/not/a/real/dir"),
            || Ok(None),
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(
            err.context.contains("no changelog identity"),
            "{}",
            err.context
        );
    }

    #[test]
    fn first_upstream_picks_the_first_specs_upstream() {
        // Two specs: the fetch goes to the first spec's upstream
        // (spec names sort, so `aaa` first) and never to the
        // second's — every pair is ranged against that one list.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("aaa.spec"),
            "Name:           aaa\nVersion:        2.0\nURL:            https://github.com/someone/thing\nSource0:        https://github.com/someone/thing/archive/v%{version}.tar.gz\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("zzz.spec"),
            "Name:           zzz\nVersion:        2.0\nURL:            https://github.com/other/other2\nSource0:        https://github.com/other/other2/archive/v%{version}.tar.gz\n",
        )
        .unwrap();
        let local = PackageSnapshot::from_dir(dir.path()).unwrap();
        match first_upstream(&local, None) {
            FirstUpstream::Source(source) => {
                assert!(matches!(source.kind, UpstreamKind::GitHub));
                assert_eq!(source.host.as_deref(), Some("someone"));
                assert_eq!(source.name, "thing");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn lookup_releases_with_fetches_the_upstream() {
        let source = UpstreamSource {
            kind: UpstreamKind::GitHub,
            host: Some("someone".to_string()),
            name: "thing".to_string(),
            tag_prefix: Some("v".to_string()),
        };
        let client = FakeHttp::new()
            .with_get(
                "https://api.github.com/repos/someone/thing/releases?per_page=100&page=1",
                r#"[{"tag_name": "v1.0", "published_at": "2026-01-01T00:00:00Z"}, {"tag_name": "v2.0", "published_at": "2026-05-20T00:00:00Z"}]"#,
            )
            .with_get(
                "https://api.github.com/repos/someone/thing/tags?per_page=100&page=1",
                "[]",
            );
        let releases = lookup_releases_with(&client, &source).expect("a release list");
        match releases {
            UpstreamReleases::Fetched { releases, .. } => {
                assert_eq!(releases.len(), 2, "releases: {releases:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        let calls = client.get_with_headers_calls();
        let urls: Vec<&str> = calls.iter().map(|(url, _)| url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://api.github.com/repos/someone/thing/releases?per_page=100&page=1",
                "https://api.github.com/repos/someone/thing/tags?per_page=100&page=1",
            ]
        );
    }

    #[test]
    fn first_upstream_reports_no_upstream_without_fetching() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nURL:            https://example.com/foo\nSource0:        foo-%{version}.tar.gz\n",
        )
        .unwrap();
        let local = PackageSnapshot::from_dir(dir.path()).unwrap();
        assert!(matches!(
            first_upstream(&local, None),
            FirstUpstream::NoUpstream
        ));
    }

    #[test]
    fn load_from_git_ref_resolves_a_branch_once_to_its_commit() {
        // #735: a branch name and its commit SHA load the same
        // snapshot — the ref is resolved once before any content is
        // read, so a branch moving mid-run cannot mix two commits.
        // The race itself is not deterministically testable.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        let sep = "-".repeat(67);
        let committed = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        std::fs::write(
            pkg.join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n\n%changelog\n",
        )
        .unwrap();
        std::fs::write(pkg.join("foo.changes"), &committed).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "core.autocrlf=false"])
                .args(args)
                .current_dir(root)
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {} failed", args.join(" "));
        };
        git(&["init", "--quiet"]);
        git(&["config", "--local", "user.name", "Git Author"]);
        git(&["config", "--local", "user.email", "git@example.com"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ]);
        let sha_out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(sha_out.status.success(), "git rev-parse failed");
        let sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_string();
        let (by_branch, _) = load_from_git_ref(&pkg, "HEAD").unwrap();
        let (by_sha, _) = load_from_git_ref(&pkg, &sha).unwrap();
        assert_eq!(by_branch.files, by_sha.files);
    }

    #[test]
    fn load_from_git_ref_reads_the_committed_tree_not_the_working_tree() {
        // #735: the ref loader reads the package at the ref — the
        // committed files, not the working tree — including from a
        // package subdirectory, plus the ref's _service content.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        let sep = "-".repeat(67);
        let committed = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash (boo#1234567)\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        std::fs::write(
            pkg.join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\nPatch0:         new.patch\nBuildRequires:  pkgconfig\n\n%changelog\n",
        )
        .unwrap();
        std::fs::write(pkg.join("foo.changes"), &committed).unwrap();
        std::fs::write(pkg.join("new.patch"), "new patch content\n").unwrap();
        std::fs::write(
            pkg.join("_service"),
            "<services><service name=\"obs_scm\"/></services>\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "core.autocrlf=false"])
                .args(args)
                .current_dir(root)
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {} failed", args.join(" "));
        };
        git(&["init", "--quiet"]);
        git(&["config", "--local", "user.name", "Git Author"]);
        git(&["config", "--local", "user.email", "git@example.com"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ]);
        // Break the working tree: the ref still reads the commit.
        std::fs::write(
            pkg.join("foo.changes"),
            committed.replace("  * Fix a crash (boo#1234567)\n", ""),
        )
        .unwrap();
        let (snapshot, service) = load_from_git_ref(&pkg, "HEAD").unwrap();
        assert_eq!(snapshot.files.get("foo.changes").unwrap(), &committed);
        assert!(snapshot
            .files
            .get("foo.spec")
            .unwrap()
            .contains("Version:        2.0"));
        assert_eq!(snapshot.files.get("new.patch").unwrap(), "");
        assert_eq!(
            service.as_deref(),
            Some("<services><service name=\"obs_scm\"/></services>\n")
        );
        // An unknown ref and a directory outside a repository fail
        // as input errors.
        assert_eq!(
            load_from_git_ref(&pkg, "refs/nope/nope")
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        let outside = tempfile::tempdir().unwrap();
        assert!(load_from_git_ref(outside.path(), "HEAD").is_err());
    }

    fn commit_all(root: &Path) {
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "core.autocrlf=false"])
                .args(args)
                .current_dir(root)
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {} failed", args.join(" "));
        };
        git(&["init", "--quiet"]);
        git(&["config", "--local", "user.name", "Git Author"]);
        git(&["config", "--local", "user.email", "git@example.com"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ]);
    }

    fn committed_changes() -> String {
        let sep = "-".repeat(67);
        format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        )
    }

    #[test]
    fn load_from_git_ref_reads_a_package_directory_with_glob_characters() {
        // A directory name holding glob characters is matched
        // literally: the `ls-tree` pathspec is `:(literal)`, so the
        // package loads instead of matching nothing — or a sibling
        // the glob would name.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg[1]");
        std::fs::create_dir_all(&pkg).unwrap();
        let committed = committed_changes();
        std::fs::write(
            pkg.join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n\n%changelog\n",
        )
        .unwrap();
        std::fs::write(pkg.join("foo.changes"), &committed).unwrap();
        commit_all(root);
        let (snapshot, _) = load_from_git_ref(&pkg, "HEAD").unwrap();
        assert_eq!(snapshot.files.get("foo.changes").unwrap(), &committed);
        assert!(snapshot
            .files
            .get("foo.spec")
            .unwrap()
            .contains("Version:        2.0"));
    }

    #[test]
    #[cfg(unix)]
    fn load_from_git_ref_reads_a_package_directory_named_like_pathspec_magic() {
        // A directory whose name looks like pathspec magic is still
        // just a directory: the literal pathspec reads it instead of
        // parsing the name as magic and matching nothing.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join(":(literal)pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        let committed = committed_changes();
        std::fs::write(
            pkg.join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n\n%changelog\n",
        )
        .unwrap();
        std::fs::write(pkg.join("foo.changes"), &committed).unwrap();
        commit_all(root);
        let (snapshot, _) = load_from_git_ref(&pkg, "HEAD").unwrap();
        assert_eq!(snapshot.files.get("foo.changes").unwrap(), &committed);
        assert!(snapshot
            .files
            .get("foo.spec")
            .unwrap()
            .contains("Version:        2.0"));
    }

    #[test]
    #[cfg(unix)]
    fn load_from_git_ref_follows_symlinks_to_the_target_blob() {
        // A symlinked .spec or .changes reads the target blob, not
        // the link text: the working-tree reader follows the link,
        // so the ref reader does too — including a target outside
        // the package directory, while a link with no blob behind
        // it is absent.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        let committed = committed_changes();
        let shared = committed.replace("- Update to 2.0", "- Shared update");
        std::fs::write(
            pkg.join("real.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n\n%changelog\n",
        )
        .unwrap();
        std::fs::write(pkg.join("real.changes"), &committed).unwrap();
        std::fs::write(root.join("shared.changes"), &shared).unwrap();
        std::os::unix::fs::symlink("real.changes", pkg.join("foo.changes")).unwrap();
        std::os::unix::fs::symlink("real.spec", pkg.join("foo.spec")).unwrap();
        std::os::unix::fs::symlink("../shared.changes", pkg.join("bar.changes")).unwrap();
        std::os::unix::fs::symlink("missing.changes", pkg.join("broken.changes")).unwrap();
        commit_all(root);
        let (snapshot, _) = load_from_git_ref(&pkg, "HEAD").unwrap();
        assert_eq!(snapshot.files.get("foo.changes").unwrap(), &committed);
        assert!(snapshot
            .files
            .get("foo.spec")
            .unwrap()
            .contains("Version:        2.0"));
        assert_eq!(snapshot.files.get("bar.changes").unwrap(), &shared);
        assert!(!snapshot.files.contains_key("broken.changes"));
    }

    #[test]
    fn load_from_git_ref_reads_a_package_directory_with_a_non_ascii_name() {
        // A directory name holding non-ASCII bytes arrives C-quoted
        // from `ls-tree` without `-z`, so the listing misses and the
        // package reads empty; `-z` carries the name raw.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg-\u{e4}");
        std::fs::create_dir_all(&pkg).unwrap();
        let committed = committed_changes();
        std::fs::write(
            pkg.join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n\n%changelog\n",
        )
        .unwrap();
        std::fs::write(pkg.join("foo.changes"), &committed).unwrap();
        commit_all(root);
        let (snapshot, _) = load_from_git_ref(&pkg, "HEAD").unwrap();
        assert_eq!(snapshot.files.get("foo.changes").unwrap(), &committed);
        assert!(snapshot
            .files
            .get("foo.spec")
            .unwrap()
            .contains("Version:        2.0"));
    }

    #[test]
    #[cfg(unix)]
    fn load_from_git_ref_treats_a_spec_symlink_to_a_directory_as_absent() {
        // A `.spec` that is a symlink to a non-empty directory is
        // absent, not the directory's first child and not a failed
        // read: the probe only accepts a blob entry for the probed
        // path, and a directory is no blob.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(pkg.join("dir")).unwrap();
        let committed = committed_changes();
        std::fs::write(pkg.join("foo.changes"), &committed).unwrap();
        std::fs::write(pkg.join("dir/file.txt"), "x\n").unwrap();
        std::os::unix::fs::symlink("dir", pkg.join("foo.spec")).unwrap();
        commit_all(root);
        let (snapshot, _) = load_from_git_ref(&pkg, "HEAD").unwrap();
        assert!(!snapshot.files.contains_key("foo.spec"));
        assert_eq!(snapshot.files.get("foo.changes").unwrap(), &committed);
    }

    #[test]
    #[cfg(unix)]
    fn load_from_git_ref_treats_a_name_only_symlink_to_a_directory_as_absent() {
        // A name-only file that is a symlink to a directory reads
        // absent too: the working-tree reader's `is_file` says no,
        // so the ref reader must not list the name as present.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(pkg.join("dir")).unwrap();
        std::fs::write(pkg.join("dir/file.txt"), "x\n").unwrap();
        std::os::unix::fs::symlink("dir", pkg.join("README")).unwrap();
        commit_all(root);
        let (snapshot, _) = load_from_git_ref(&pkg, "HEAD").unwrap();
        assert!(!snapshot.files.contains_key("README"));
    }

    #[test]
    #[cfg(unix)]
    fn load_from_git_ref_keeps_trailing_whitespace_in_a_symlink_target() {
        // The link blob holds the target exactly: a target ending
        // in a space names the file with the space, and trimming it
        // would read the wrong file — or none at all.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("real.spec "),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n\n%changelog\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("real.spec ", pkg.join("foo.spec")).unwrap();
        commit_all(root);
        let (snapshot, _) = load_from_git_ref(&pkg, "HEAD").unwrap();
        assert!(snapshot
            .files
            .get("foo.spec")
            .unwrap()
            .contains("Version:        2.0"));
    }

    #[test]
    fn git_ref_blob_mode_rejects_a_directory_listing_for_the_probed_path() {
        // A probe whose path ends in a slash lists the directory's
        // children; the first child's blob line is not the probed
        // path's mode, so the probe reads absent — while a real blob
        // and a real directory answer as themselves.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(pkg.join("dir")).unwrap();
        std::fs::write(pkg.join("dir/file.txt"), "x\n").unwrap();
        commit_all(root);
        assert_eq!(git_ref_blob_mode(root, "HEAD", "pkg/dir/").unwrap(), None);
        assert_eq!(git_ref_blob_mode(root, "HEAD", "pkg/dir").unwrap(), None);
        assert_eq!(
            git_ref_blob_mode(root, "HEAD", "pkg/dir/file.txt").unwrap(),
            Some("100644".to_string())
        );
        assert_eq!(git_ref_blob_mode(root, "HEAD", "pkg/nope").unwrap(), None);
    }

    #[test]
    fn run_validate_submission_needs_a_target() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n%changelog\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("foo.changes"),
            "-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n",
        )
        .unwrap();
        let (debug, _) = Debug::captured(true, false);
        let err = run_validate(
            dir.path(),
            None,
            None,
            None,
            None,
            1,
            None,
            true,
            &debug,
            None,
        )
        .expect_err("--submission without a target is refused");
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(
            err.context.contains("--submission needs a target"),
            "{}",
            err.context
        );
    }

    #[test]
    fn fetch_target_reads_a_plain_link_from_its_target() {
        // A plain link's file list is the overlay, and its
        // .changes/.spec contents come from the target, not the link
        // package: the link package carries only its own patch.
        const PLAIN_LINK: &str = "<link project=\"openSUSE:Factory\" package=\"foo\"><patches><apply name=\"foo.patch\"/></patches></link>";
        const LINK_LISTING: &str = "<directory name=\"foo\" rev=\"5\" vrev=\"1\" srcmd5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"><entry name=\"foo.spec\" md5=\"11111111111111111111111111111111\" size=\"100\" mtime=\"1700000000\"/><entry name=\"foo.patch\" md5=\"22222222222222222222222222222222\" size=\"200\" mtime=\"1700000001\"/><entry name=\"_link\"/><linkinfo project=\"openSUSE:Factory\" package=\"foo\"/></directory>";
        const TARGET_LISTING: &str = "<directory name=\"foo\" rev=\"9\" vrev=\"1\" srcmd5=\"cccccccccccccccccccccccccccccccc\"><entry name=\"foo.spec\" md5=\"44444444444444444444444444444444\" size=\"100\" mtime=\"1700000000\"/><entry name=\"foo.changes\" md5=\"33333333333333333333333333333333\" size=\"300\" mtime=\"1700000002\"/></directory>";
        const TARGET_CHANGES: &str = "-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n";
        const TARGET_SPEC: &str =
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\n";
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/public/source/home:alice/foo",
                LINK_LISTING,
            )
            .with_get(
                "https://api.opensuse.org/public/source/home:alice/foo/_link",
                PLAIN_LINK,
            )
            .with_get(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo",
                TARGET_LISTING,
            )
            .with_get_bytes(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo/foo.changes",
                TARGET_CHANGES.as_bytes(),
            )
            .with_get(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo/foo.spec",
                TARGET_SPEC,
            );
        let client = ObsClient::new(&http);
        let snapshot = fetch_target_with_client(&client, "home:alice", "foo")
            .unwrap()
            .expect("a linked target exists");
        let mut names: Vec<&str> = snapshot.files.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["foo.changes", "foo.patch", "foo.spec"]);
        assert_eq!(snapshot.files["foo.changes"], TARGET_CHANGES);
        assert_eq!(snapshot.files["foo.spec"], TARGET_SPEC);
        assert_eq!(snapshot.files["foo.patch"], "");
        // The target listing is read twice: once inside expand_link,
        // once to follow the chain to the final target.
        assert_eq!(
            http.get_calls(),
            vec![
                (
                    "https://api.opensuse.org/public/source/home:alice/foo".to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/home:alice/foo/_link".to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/openSUSE:Factory/foo".to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/openSUSE:Factory/foo".to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/openSUSE:Factory/foo/foo.spec"
                        .to_string(),
                    false
                ),
            ]
        );
        assert_eq!(
            http.get_bytes_calls(),
            vec![(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo/foo.changes"
                    .to_string(),
                false
            )]
        );
    }

    #[test]
    fn fetch_target_reads_a_branch_link_from_its_final_target() {
        // The branch renamed the tarball and changed the spec; the
        // target changed the changes file and added a file since
        // baserev. The merged list is the branch's, but the
        // .changes/.spec contents come from the final target — the
        // branch's stale copies are never read.
        const BRANCH_LINK: &str = "<link project=\"openSUSE:Factory\" package=\"foo\" baserev=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"><patches><branch/></patches></link>";
        const BRANCH_LISTING: &str = "<directory name=\"foo\" rev=\"5\" vrev=\"1\" srcmd5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"><entry name=\"foo.spec\" md5=\"11111111111111111111111111111111\" size=\"100\" mtime=\"1700000000\"/><entry name=\"foo-2.0.tar.gz\" md5=\"22222222222222222222222222222222\" size=\"200\" mtime=\"1700000001\"/><entry name=\"foo.changes\" md5=\"33333333333333333333333333333333\" size=\"300\" mtime=\"1700000002\"/><entry name=\"foo.conf\" md5=\"88888888888888888888888888888888\" size=\"150\" mtime=\"1700000003\"/><entry name=\"_link\"/><linkinfo project=\"openSUSE:Factory\" package=\"foo\"/></directory>";
        const TARGET_CURRENT: &str = "<directory name=\"foo\" rev=\"9\" vrev=\"1\" srcmd5=\"cccccccccccccccccccccccccccccccc\"><entry name=\"foo.spec\" md5=\"44444444444444444444444444444444\" size=\"100\" mtime=\"1700000000\"/><entry name=\"foo-1.0.tar.gz\" md5=\"55555555555555555555555555555555\" size=\"200\" mtime=\"1700000001\"/><entry name=\"foo.changes\" md5=\"66666666666666666666666666666666\" size=\"300\" mtime=\"1700000002\"/><entry name=\"foo.conf\" md5=\"99999999999999999999999999999999\" size=\"150\" mtime=\"1700000003\"/><entry name=\"newfile\" md5=\"77777777777777777777777777777777\" size=\"400\" mtime=\"1700000003\"/></directory>";
        const TARGET_AT_BASEREV: &str = "<directory name=\"foo\" rev=\"4\" vrev=\"1\" srcmd5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"><entry name=\"foo.spec\" md5=\"44444444444444444444444444444444\" size=\"100\" mtime=\"1700000000\"/><entry name=\"foo-1.0.tar.gz\" md5=\"55555555555555555555555555555555\" size=\"200\" mtime=\"1700000001\"/><entry name=\"foo.changes\" md5=\"33333333333333333333333333333333\" size=\"300\" mtime=\"1700000002\"/><entry name=\"foo.conf\" md5=\"00000000000000000000000000000000\" size=\"150\" mtime=\"1700000003\"/></directory>";
        const TARGET_CHANGES: &str = "-------------------------------------------------------------------\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n";
        const TARGET_SPEC: &str =
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\n";
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/public/source/home:alice/foo",
                BRANCH_LISTING,
            )
            .with_get(
                "https://api.opensuse.org/public/source/home:alice/foo/_link",
                BRANCH_LINK,
            )
            .with_get(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo",
                TARGET_CURRENT,
            )
            .with_get(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo?rev=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                TARGET_AT_BASEREV,
            )
            .with_get_bytes(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo/foo.changes",
                TARGET_CHANGES.as_bytes(),
            )
            .with_get(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo/foo.spec",
                TARGET_SPEC,
            );
        let client = ObsClient::new(&http);
        let snapshot = fetch_target_with_client(&client, "home:alice", "foo")
            .unwrap()
            .expect("a linked target exists");
        let mut names: Vec<&str> = snapshot.files.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "foo-2.0.tar.gz",
                "foo.changes",
                "foo.conf",
                "foo.spec",
                "newfile"
            ]
        );
        assert_eq!(snapshot.files["foo.changes"], TARGET_CHANGES);
        assert_eq!(snapshot.files["foo.spec"], TARGET_SPEC);
        assert_eq!(
            http.get_calls(),
            vec![
                (
                    "https://api.opensuse.org/public/source/home:alice/foo".to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/home:alice/foo/_link".to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/openSUSE:Factory/foo".to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/openSUSE:Factory/foo?rev=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/openSUSE:Factory/foo".to_string(),
                    false
                ),
                (
                    "https://api.opensuse.org/public/source/openSUSE:Factory/foo/foo.spec"
                        .to_string(),
                    false
                ),
            ]
        );
        assert_eq!(
            http.get_bytes_calls(),
            vec![(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo/foo.changes"
                    .to_string(),
                false
            )]
        );
    }

    #[test]
    fn fetch_target_returns_none_for_a_missing_target() {
        let http = FakeHttp::new().with_get_error(
            "https://api.opensuse.org/public/source/home:alice/foo",
            ErrorKind::NotFound,
        );
        let client = ObsClient::new(&http);
        assert!(fetch_target_with_client(&client, "home:alice", "foo")
            .unwrap()
            .is_none());
    }

    /// A package in a git repo: `pkg` under `root`, committed at
    /// HEAD with two entries, so --target-git-ref has a base to
    /// compare the working tree against.
    fn git_repo_with_package() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        let sep = "-".repeat(67);
        let committed = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash (boo#1234567)\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        std::fs::write(
            pkg.join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n\n%changelog\n",
        )
        .unwrap();
        std::fs::write(pkg.join("foo.changes"), &committed).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "core.autocrlf=false"])
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {} failed", args.join(" "));
        };
        git(&["init", "--quiet"]);
        git(&["config", "--local", "user.name", "Jane Packager"]);
        git(&["config", "--local", "user.email", "jane@example.com"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ]);
        (dir, pkg)
    }

    #[test]
    fn run_validate_target_git_ref_compares_against_the_ref() {
        // The working tree adds foo-fix.patch with a new entry; the
        // ref is the base, so the patch counts as new there — and
        // the entry must mention it.
        let (_dir, pkg) = git_repo_with_package();
        let sep = "-".repeat(67);
        std::fs::write(
            pkg.join("foo.spec"),
            "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\nPatch0:         foo-fix.patch\n\n%changelog\n",
        )
        .unwrap();
        let committed = std::fs::read_to_string(pkg.join("foo.changes")).unwrap();
        let unmentioned = format!(
            "{sep}\nTue Jun  2 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Fix a crash (boo#1234567)\n\n{committed}"
        );
        std::fs::write(pkg.join("foo.changes"), &unmentioned).unwrap();
        std::fs::write(pkg.join("foo-fix.patch"), "--- a/foo.c\n").unwrap();
        let (debug, _) = Debug::captured(true, false);
        let err = run_validate(
            &pkg,
            None,
            None,
            Some("HEAD".to_string()),
            None,
            1,
            None,
            false,
            &debug,
            None,
        )
        .expect_err("an unmentioned new patch is a finding");
        assert!(err.context.contains("finding(s)"), "{}", err.context);
        // Mentioned, the same tree passes — and the text names the ref.
        let mentioned = format!(
            "{sep}\nTue Jun  2 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Fix a crash (boo#1234567)\n- Add foo-fix.patch\n\n{committed}"
        );
        std::fs::write(pkg.join("foo.changes"), &mentioned).unwrap();
        let (_payload, text) = run_validate(
            &pkg,
            None,
            None,
            Some("HEAD".to_string()),
            None,
            1,
            None,
            false,
            &debug,
            None,
        )
        .expect("a mentioned patch passes");
        assert!(text.contains("target ref: HEAD"), "{text}");
    }

    #[test]
    fn run_validate_target_dir_compares_against_the_directory() {
        let sep = "-".repeat(67);
        let base = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash (boo#1234567)\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let target_spec = "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n\n%changelog\n";
        let local_spec = "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\nPatch0:         foo-fix.patch\n\n%changelog\n";
        let target = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("foo.spec"), target_spec).unwrap();
        std::fs::write(target.path().join("foo.changes"), &base).unwrap();
        let local = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join("foo.spec"), local_spec).unwrap();
        let unmentioned = format!(
            "{sep}\nTue Jun  2 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Fix a crash (boo#1234567)\n\n{base}"
        );
        std::fs::write(local.path().join("foo.changes"), &unmentioned).unwrap();
        std::fs::write(local.path().join("foo-fix.patch"), "--- a/foo.c\n").unwrap();
        let (debug, _) = Debug::captured(true, false);
        let err = run_validate(
            local.path(),
            None,
            None,
            None,
            Some(target.path().to_path_buf()),
            1,
            None,
            false,
            &debug,
            None,
        )
        .expect_err("an unmentioned new patch is a finding");
        assert!(err.context.contains("finding(s)"), "{}", err.context);
        let mentioned = format!(
            "{sep}\nTue Jun  2 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Fix a crash (boo#1234567)\n- Add foo-fix.patch\n\n{base}"
        );
        std::fs::write(local.path().join("foo.changes"), &mentioned).unwrap();
        let (_payload, text) = run_validate(
            local.path(),
            None,
            None,
            None,
            Some(target.path().to_path_buf()),
            1,
            None,
            false,
            &debug,
            None,
        )
        .expect("a mentioned patch passes");
        assert!(text.contains("target dir: "), "{text}");
    }

    #[test]
    fn run_validate_refuses_two_target_sources() {
        let dir = tempfile::tempdir().unwrap();
        let (debug, _) = Debug::captured(true, false);
        let err = run_validate(
            dir.path(),
            Some("home:alice".to_string()),
            Some("foo".to_string()),
            Some("HEAD".to_string()),
            None,
            1,
            None,
            false,
            &debug,
            None,
        )
        .expect_err("two target sources are refused");
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(
            err.context.contains("three ways to name the target"),
            "{}",
            err.context
        );
    }
}
